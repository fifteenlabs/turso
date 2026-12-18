//! Tests of [`turso_fifteen::FifteenDialect`] through the Rust SDK, which
//! selects it when the custom types flag is on.

use tempfile::TempDir;
use turso::{Builder, Connection, Value};

/// A database that the commit d2eda7d8cc wrote, before the SQLite frontend
/// lost custom types. It has STRUCT and UNION types, a STRICT table with
/// columns of them and of BIGINT, BOOLEAN, DATE and SMALLINT, indexes on
/// `union_tag`, `union_extract` and `struct_extract`, 300 rows, and a table
/// with an FTS index.
const OLD_DATABASE: &[u8] = include_bytes!("fixtures/custom_types_d2eda7d8cc.db");

async fn open(path: &str) -> turso::Result<Connection> {
    Builder::new_local(path)
        .experimental_custom_types(true)
        .experimental_index_method(true)
        .build()
        .await?
        .connect()
}

fn show(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Integer(integer) => integer.to_string(),
        Value::Real(real) => real.to_string(),
        Value::Text(text) => text.clone(),
        Value::Blob(blob) => format!(
            "x'{}'",
            blob.iter().map(|b| format!("{b:02X}")).collect::<String>()
        ),
    }
}

/// The rows of `sql`, each as its values joined with `|`.
async fn rows(conn: &Connection, sql: &str) -> Vec<String> {
    let mut rows = conn
        .query(sql, ())
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut out = Vec::new();
    while let Some(row) = rows.next().await.unwrap_or_else(|e| panic!("{sql}: {e}")) {
        let values: Vec<String> = (0..row.column_count())
            .map(|i| show(&row.get_value(i).unwrap()))
            .collect();
        out.push(values.join("|"));
    }
    out
}

async fn error(conn: &Connection, sql: &str) -> String {
    match conn.execute(sql, ()).await {
        Ok(_) => panic!("{sql}: expected an error"),
        Err(e) => e.to_string(),
    }
}

fn old_database() -> (TempDir, String) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("old.db");
    std::fs::write(&path, OLD_DATABASE).unwrap();
    let path = path.to_str().unwrap().to_string();
    (dir, path)
}

#[tokio::test]
async fn new_database_has_struct_union_and_builtin_types() {
    let conn = open(":memory:").await.unwrap();
    conn.execute_batch(
        "CREATE TYPE tg AS STRUCT(chat_id BIGINT, name TEXT);
         CREATE TYPE social AS UNION(telegram tg, slack TEXT);
         CREATE TABLE t(id INTEGER PRIMARY KEY, s social, big BIGINT, flag BOOLEAN,
                        small SMALLINT, born DATE, at TIMESTAMP, tm TIME, tz TIMESTAMPTZ,
                        v VARCHAR(3)) STRICT;
         CREATE INDEX t_tag ON t(union_tag(s));
         INSERT INTO t VALUES (1, union_value('telegram', struct_pack(7, 'a')), 9007199254740993,
                               true, 5, '2024-02-29', '2024-02-29 10:00:00', '10:00:00',
                               '2024-02-29 10:00:00+02', 'abc');
         INSERT INTO t VALUES (2, union_value('slack', 'U1'), -1, false, -5, 'Feb 3 2021',
                               NULL, NULL, NULL, NULL);",
    )
    .await
    .unwrap();
    assert_eq!(
        rows(&conn, "SELECT id, union_tag(s), s.telegram.chat_id, s.slack, big, flag, small, born, at, tm, tz, v FROM t ORDER BY id").await,
        [
            "1|telegram|7|NULL|9007199254740993|1|5|2024-02-29|2024-02-29 10:00:00|10:00:00|2024-02-29 08:00:00|abc",
            "2|slack|NULL|U1|-1|0|-5|2021-02-03|NULL|NULL|NULL|NULL",
        ]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT big + 1, typeof(big), small * 2 FROM t WHERE id = 1"
        )
        .await,
        ["9007199254740994|integer|10"]
    );
    assert_eq!(rows(&conn, "SELECT id FROM t WHERE flag").await, ["1"]);
    let plan = rows(
        &conn,
        "EXPLAIN QUERY PLAN SELECT id FROM t WHERE union_tag(s) = 'slack'",
    )
    .await
    .join("\n");
    assert!(plan.contains("t_tag"), "{plan}");
    for (sql, message) in [
        (
            "INSERT INTO t(id, small) VALUES (3, 40000)",
            "out of range for smallint",
        ),
        (
            "INSERT INTO t(id, v) VALUES (3, 'abcd')",
            "too long for varchar",
        ),
        ("INSERT INTO t(id, born) VALUES (3, 'not a date')", "date"),
        (
            "INSERT INTO t(id, s) VALUES (3, union_value('nope', 1))",
            "nope",
        ),
    ] {
        let e = error(&conn, sql).await;
        assert!(e.contains(message), "{sql}: {e}");
    }
    conn.execute_batch("CREATE DOMAIN positive AS integer CHECK (value > 0); CREATE TABLE d(x positive, a INTEGER[]) STRICT; INSERT INTO d VALUES (1, ARRAY[1, 2]);")
        .await
        .unwrap();
    assert!(error(&conn, "INSERT INTO d VALUES (-1, NULL)")
        .await
        .contains("positive"));
    assert_eq!(
        rows(&conn, "SELECT x, array_length(a) FROM d").await,
        ["1|2"]
    );
    conn.execute_batch(
        "CREATE TABLE b(id INTEGER PRIMARY KEY, u UUID, j JSON, jb JSONB, ip INET) STRICT;
         INSERT INTO b VALUES (1, '550e8400-e29b-41d4-a716-446655440000', '{ \"a\" : 1 }', '{\"a\":1}', '::1');",
    )
    .await
    .unwrap();
    // A uuid and a jsonb read as they are stored: the engine has no DECODE.
    assert_eq!(
        rows(
            &conn,
            "SELECT hex(u), j, json(jb), ip, typeof(u), typeof(jb) FROM b"
        )
        .await,
        ["550E8400E29B41D4A716446655440000|{\"a\":1}|{\"a\":1}|::1|blob|blob"]
    );
    for (sql, message) in [
        ("INSERT INTO b(id, u) VALUES (2, 'no')", "invalid UUID"),
        ("INSERT INTO b(id, j) VALUES (2, '{')", "JSON"),
        ("INSERT INTO b(id, ip) VALUES (2, '1.2.3')", "inet"),
    ] {
        let e = error(&conn, sql).await;
        assert!(e.contains(message), "{sql}: {e}");
    }
    assert_eq!(rows(&conn, "PRAGMA integrity_check").await, ["ok"]);
}

#[tokio::test]
async fn database_of_the_old_base_opens_and_reads_the_same() {
    let (_dir, path) = old_database();
    let conn = open(&path).await.unwrap();
    assert_eq!(
        rows(&conn, "SELECT id, name, union_tag(social), union_extract(social,'slack'), social.telegram.chat_id, pos.x, big, flag, born, small, union_tag(p), hex(social) FROM contacts WHERE id <= 4 ORDER BY id").await,
        [
            "1|alice|telegram|NULL|100|10|9007199254740993|1|2024-02-29|7|n|00022403011D64616C6963655F7467",
            "2|bob|slack|U0BOB|NULL|30|-5|0|1999-12-31|-32768|s|0102175530424F42",
            "3|carol|phone|NULL|NULL|50|0|1|NULL|NULL|NULL|02020500039EED0207",
            "4|dave|NULL|NULL|NULL|NULL|42|0|2026-12-18|32767|n|",
        ]
    );
    assert_eq!(
        rows(&conn, "SELECT count(*), sum(big), sum(flag) FROM contacts").await,
        ["300|9007199299881030|150"]
    );
    assert_eq!(rows(&conn, "PRAGMA integrity_check").await, ["ok"]);
    assert_eq!(
        rows(&conn, "SELECT name, sql FROM __turso_internal_types ORDER BY name").await,
        [
            "payload|CREATE TYPE payload AS UNION(n INT, s TEXT)",
            "point|CREATE TYPE point AS STRUCT(x INT, y INT)",
            "social_id|CREATE TYPE social_id AS UNION(telegram telegram_id, slack TEXT, phone BIGINT)",
            "telegram_id|CREATE TYPE telegram_id AS STRUCT(chat_id BIGINT, username TEXT)",
        ]
    );
}

#[tokio::test]
async fn database_of_the_old_base_uses_its_indexes() {
    let (_dir, path) = old_database();
    let conn = open(&path).await.unwrap();
    for (filter, index, expected) in [
        ("union_tag(social) = 'telegram'", "contacts_tag", vec!["1"]),
        ("union_tag(social) = 'phone'", "contacts_tag", vec!["3"]),
        (
            "union_extract(social, 'slack') = 'U250'",
            "contacts_slack",
            vec!["250"],
        ),
        (
            "struct_extract(pos, 'x') = 30",
            "contacts_x",
            vec!["2", "30"],
        ),
        ("big = 42000", "contacts_big", vec!["42"]),
        ("born = '1999-12-31'", "contacts_born", vec!["2"]),
    ] {
        let plan = rows(
            &conn,
            &format!("EXPLAIN QUERY PLAN SELECT id FROM contacts WHERE {filter}"),
        )
        .await
        .join("\n");
        assert!(plan.contains(index), "{filter}: {plan}");
        let with_index = rows(
            &conn,
            &format!("SELECT id FROM contacts WHERE {filter} ORDER BY id"),
        )
        .await;
        assert_eq!(with_index, expected, "{filter}");
        // The same rows without the index: `+id` and a filter the index
        // cannot serve.
        let scan = rows(
            &conn,
            &format!("SELECT id FROM contacts NOT INDEXED WHERE {filter} ORDER BY id"),
        )
        .await;
        assert_eq!(scan, expected, "{filter} without the index");
    }
    assert_eq!(
        rows(
            &conn,
            "SELECT count(*) FROM contacts WHERE union_tag(social) = 'slack'"
        )
        .await,
        ["297"]
    );
}

#[tokio::test]
async fn database_of_the_old_base_takes_writes() {
    let (_dir, path) = old_database();
    {
        let conn = open(&path).await.unwrap();
        conn.execute_batch(
            "INSERT INTO contacts VALUES (1000, 'new', union_value('phone', 5), struct_pack(1, 2), 77, true, '2026-12-18', 3, union_value('s', 'x'));
             UPDATE contacts SET social = union_value('telegram', struct_pack(9, 'bob_tg')), flag = true WHERE id = 2;
             DELETE FROM contacts WHERE id = 3;
             CREATE TYPE extra AS UNION(a INT, b social_id);
             CREATE TABLE more(id INTEGER PRIMARY KEY, e extra) STRICT;
             INSERT INTO more VALUES (1, union_value('a', 1));",
        )
        .await
        .unwrap();
    }
    let conn = open(&path).await.unwrap();
    assert_eq!(
        rows(
            &conn,
            "SELECT id FROM contacts WHERE union_tag(social) = 'phone'"
        )
        .await,
        ["1000"]
    );
    assert_eq!(rows(&conn, "SELECT id, social.telegram.username FROM contacts WHERE union_tag(social) = 'telegram' ORDER BY id").await, ["1|alice_tg", "2|bob_tg"]);
    assert_eq!(
        rows(&conn, "SELECT count(*), sum(flag) FROM contacts").await,
        ["300|151"]
    );
    assert_eq!(rows(&conn, "SELECT union_tag(e) FROM more").await, ["a"]);
    assert_eq!(rows(&conn, "PRAGMA integrity_check").await, ["ok"]);
}

#[tokio::test]
async fn fts_index_of_the_old_base_and_a_new_one_work() {
    let (_dir, path) = old_database();
    let conn = open(&path).await.unwrap();
    assert_eq!(
        rows(
            &conn,
            "SELECT id FROM docs WHERE fts_match(body, 'quick') ORDER BY id"
        )
        .await,
        ["1", "3"]
    );
    conn.execute("INSERT INTO docs VALUES (4, 'a quick union')", ())
        .await
        .unwrap();
    assert_eq!(
        rows(
            &conn,
            "SELECT id FROM docs WHERE fts_match(body, 'quick') ORDER BY id"
        )
        .await,
        ["1", "3", "4"]
    );
    conn.execute_batch(
        "CREATE TYPE k AS UNION(a INT, b TEXT);
         CREATE TABLE notes(id INTEGER PRIMARY KEY, kind k, body TEXT) STRICT;
         CREATE INDEX notes_fts ON notes USING fts (body);
         INSERT INTO notes VALUES (1, union_value('a', 1), 'hello world');
         INSERT INTO notes VALUES (2, union_value('b', 'x'), 'goodbye world');",
    )
    .await
    .unwrap();
    assert_eq!(
        rows(
            &conn,
            "SELECT id, union_tag(kind) FROM notes WHERE fts_match(body, 'hello')"
        )
        .await,
        ["1|a"]
    );
}

#[tokio::test]
async fn without_the_flag_the_database_of_the_old_base_is_refused() {
    let (_dir, path) = old_database();
    let result = async {
        Builder::new_local(&path)
            .build()
            .await?
            .connect()?
            .query("SELECT 1", ())
            .await
            .map(|_| ())
    }
    .await;
    let message = result
        .expect_err("the SQLite dialect refuses custom types")
        .to_string();
    assert!(message.contains("custom types"), "{message}");
}
