//! `ALTER TYPE ... ADD FIELD`, `DROP FIELD`, `RENAME FIELD` and `ALTER FIELD
//! ... TYPE`, and `struct_set()`, through the Rust SDK, as the application
//! and diesel reach them.

mod common;

use common::{error, old_database, open, open_for_processes, rows, rows_of};
use std::time::Instant;
use tempfile::TempDir;
use turso::{Builder, Connection};

async fn batch(conn: &Connection, sql: &str) {
    conn.execute_batch(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// A database of the old base gets, loses and renames fields: of a struct
/// type of a column, and of a struct type that is a variant of a union. The
/// rows that it had keep the bytes that the old base wrote.
#[tokio::test]
async fn database_of_the_old_base_changes_its_fields() {
    let (_dir, path) = old_database();
    let all = "SELECT id, hex(social), hex(pos), hex(p) FROM contacts ORDER BY id";
    let first = "SELECT id, struct_extract(pos, 'x'), union_tag(social), \
                 struct_extract(union_extract(social, 'telegram'), 'chat_id') \
                 FROM contacts WHERE id <= 3 ORDER BY id";
    let before = {
        let conn = open(&path).await.unwrap();
        let before = rows(&conn, all).await;
        assert_eq!(before.len(), 300);
        let first_before = rows(&conn, first).await;
        // The index of the old base on `x` of `pos` names the field.
        let refused = error(&conn, "ALTER TYPE point RENAME FIELD x TO xx").await;
        assert!(
            refused.contains("index contacts_x depends on it"),
            "{refused}"
        );
        batch(
            &conn,
            "ALTER TYPE point ADD FIELD z INT;
             ALTER TYPE point DROP FIELD y;
             ALTER TYPE point ADD FIELD label TEXT;
             ALTER TYPE telegram_id ADD FIELD access_hash BIGINT;
             ALTER TYPE telegram_id RENAME FIELD username TO handle;
             ALTER TYPE telegram_id ALTER FIELD chat_id TYPE INTEGER;",
        )
        .await;
        assert_eq!(rows(&conn, all).await, before);
        assert_eq!(rows(&conn, first).await, first_before);
        batch(
            &conn,
            "INSERT INTO contacts(id, name, social, pos, big, flag) VALUES
                (301, 'erin', union_value('telegram', struct_pack(9, 'erin_tg', 77)),
                 struct_pack(5, NULL, 6, 'five'), 1, true);
             UPDATE contacts SET pos = struct_set(pos, 'label', 'one') WHERE id = 1;
             UPDATE contacts SET social = union_value('telegram',
                struct_set(union_extract(social, 'telegram'), 'access_hash', 42))
             WHERE union_tag(social) = 'telegram' AND id = 1;",
        )
        .await;
        before
    };

    let conn = open(&path).await.unwrap();
    assert_eq!(
        rows(
            &conn,
            "SELECT sql FROM __turso_internal_types WHERE name IN ('point', 'telegram_id') \
             ORDER BY name"
        )
        .await,
        [
            "CREATE TYPE point AS STRUCT (x INT, DROPPED, z INT, label TEXT)",
            "CREATE TYPE telegram_id AS STRUCT (chat_id INTEGER, handle TEXT, access_hash BIGINT)",
        ]
    );
    assert_eq!(
        rows(&conn, "SELECT count(*) FROM __turso_internal_types").await,
        ["4"]
    );
    assert_eq!(
        rows(
            &conn,
            &all.replace("ORDER BY", "WHERE id BETWEEN 2 AND 300 ORDER BY")
        )
        .await,
        before[1..]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT id, pos.x, pos.z, pos.label, social.telegram.chat_id, \
             social.telegram.handle, social.telegram.access_hash \
             FROM contacts WHERE id IN (1, 301) ORDER BY id"
        )
        .await,
        ["1|10|NULL|one|100|alice_tg|42", "301|5|6|five|9|erin_tg|77"]
    );
    // The index of the old base on a field still finds old and new rows.
    let by_x = "SELECT id FROM contacts WHERE struct_extract(pos, 'x') = 5";
    let found = rows(&conn, by_x).await;
    assert!(found.contains(&"301".to_string()), "{found:?}");
    let scanned = "SELECT id FROM contacts NOT INDEXED WHERE struct_extract(pos, 'x') = 5";
    assert_eq!(found, rows(&conn, scanned).await);
    let plan = rows(&conn, &format!("EXPLAIN QUERY PLAN {by_x}")).await;
    assert!(plan[0].contains("contacts_x"), "{plan:?}");
    assert_eq!(rows(&conn, "PRAGMA integrity_check").await, ["ok"]);
}

/// A database that the commit 1491d95f74 wrote, the first one with these
/// statements. Its type `tg` got a field, had a field renamed and lost a
/// field, so its catalog has `DROPPED`, and it has rows from before and
/// from after the changes. A later build must read it as this one does.
const DROPPED_FIELD_DATABASE: &[u8] = include_bytes!("fixtures/struct_fields_1491d95f74.db");

#[tokio::test]
async fn database_with_a_dropped_field_reads_as_it_was_written() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("dropped.db");
    std::fs::write(&path, DROPPED_FIELD_DATABASE).unwrap();
    let conn = open(path.to_str().unwrap()).await.unwrap();
    assert_eq!(
        rows(
            &conn,
            "SELECT sql FROM __turso_internal_types ORDER BY name"
        )
        .await,
        [
            "CREATE TYPE social AS UNION(telegram tg, slack TEXT)",
            "CREATE TYPE tg AS STRUCT (chat_id INT, handle TEXT, DROPPED, access_hash INT)",
        ]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT id, union_tag(s), s.telegram.chat_id, s.telegram.handle, \
             s.telegram.access_hash, hex(s), t.handle, t.access_hash, hex(t) \
             FROM contacts ORDER BY id"
        )
        .await,
        [
            "1|telegram|7|alice|NULL|0002240401171107616C6963657031|alice|41|\
             050117110107616C696365703129",
            "2|slack|NULL|NULL|NULL|0102115531|NULL|NULL|",
            "3|telegram|8|bob|42|000220050113000108626F622A|bob|42|050113000108626F622A",
        ]
    );
    let by_chat = "SELECT id FROM contacts \
                   WHERE struct_extract(union_extract(s, 'telegram'), 'chat_id') = 8";
    assert_eq!(rows(&conn, by_chat).await, ["3"]);
    let plan = rows(&conn, &format!("EXPLAIN QUERY PLAN {by_chat}")).await;
    assert!(plan[0].contains("contacts_chat"), "{plan:?}");
    // The name of the dropped field reads nothing, and a new field of the
    // name does not read the bytes of the old one.
    let refused = error(&conn, "SELECT t.photo_id FROM contacts").await;
    assert!(refused.contains("photo_id"), "{refused}");
    batch(&conn, "ALTER TYPE tg ADD FIELD photo_id TEXT").await;
    assert_eq!(
        rows(&conn, "SELECT id, t.photo_id FROM contacts ORDER BY id").await,
        ["1|NULL", "2|NULL", "3|NULL"]
    );
    assert_eq!(rows(&conn, "PRAGMA integrity_check").await, ["ok"]);
}

/// The number of rows of the large table. It is small, so that the test is
/// fast in every profile; `STRUCT_FIELDS_ROWS` sets another number for a
/// measurement.
fn large_table_rows() -> usize {
    match std::env::var("STRUCT_FIELDS_ROWS") {
        Ok(rows) => rows.parse().expect("STRUCT_FIELDS_ROWS is a number"),
        Err(_) => 4_000,
    }
}

const STRUCT_VARIANTS: usize = 19;
const TABLES: usize = 24;

/// The shape that the application has: a union of 19 struct types, in 24
/// tables with indexes on the variant and on fields of the variants. One of
/// the struct types gets a field, has a field renamed, and loses a field.
/// Each statement writes the row of the type and no page of a table or of
/// an index.
#[tokio::test]
async fn a_struct_in_a_union_changes_its_fields_without_a_rewrite() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("large.db");
    let wal = dir.path().join("large.db-wal");
    let path = path.to_str().unwrap();
    let conn = open(path).await.unwrap();

    let mut setup = String::new();
    for i in 0..STRUCT_VARIANTS {
        setup += &format!("CREATE TYPE id{i} AS STRUCT(account TEXT, number BIGINT, note TEXT);\n");
    }
    let variants: Vec<String> = (0..STRUCT_VARIANTS)
        .map(|i| format!("v{i} id{i}"))
        .collect();
    setup += &format!("CREATE TYPE social AS UNION({});\n", variants.join(", "));
    for table in 0..TABLES {
        setup += &format!(
            "CREATE TABLE t{table}(id INTEGER PRIMARY KEY, social social NOT NULL, \
             name TEXT NOT NULL) STRICT;
             CREATE INDEX t{table}_tag ON t{table}(union_tag(social));
             CREATE INDEX t{table}_v0 ON \
               t{table}(struct_extract(union_extract(social, 'v0'), 'number'));
             CREATE INDEX t{table}_v18 ON \
               t{table}(struct_extract(union_extract(social, 'v18'), 'account'));\n"
        );
        for i in 0..STRUCT_VARIANTS {
            setup += &format!(
                "INSERT INTO t{table}(social, name) VALUES \
                 (union_value('v{i}', struct_pack('account{i}', {i}, 'note{i}')), 'name{i}');\n"
            );
        }
    }
    batch(&conn, &setup).await;
    let started_fill = Instant::now();
    let wanted = large_table_rows();
    let mut count = STRUCT_VARIANTS;
    while count < wanted {
        batch(
            &conn,
            "INSERT INTO t0(social, name) SELECT social, name || '-' || id FROM t0",
        )
        .await;
        count *= 2;
    }
    let filled = started_fill.elapsed();
    let checkpoint = "PRAGMA wal_checkpoint(TRUNCATE)";
    rows(&conn, checkpoint).await;
    let page_size: usize = rows(&conn, "PRAGMA page_size").await[0].parse().unwrap();
    let sample = "SELECT id, union_tag(social), hex(social), name FROM t0 \
                  WHERE id % 997 = 0 OR id <= 19 ORDER BY id";
    let sample_before = rows(&conn, sample).await;
    let pages_before = rows(&conn, "PRAGMA page_count").await;

    for (statement, type_after) in [
        (
            "ALTER TYPE id0 ADD FIELD access_hash BIGINT",
            "CREATE TYPE id0 AS STRUCT (account TEXT, number BIGINT, note TEXT, access_hash BIGINT)",
        ),
        (
            "ALTER TYPE id0 RENAME FIELD account TO login",
            "CREATE TYPE id0 AS STRUCT (login TEXT, number BIGINT, note TEXT, access_hash BIGINT)",
        ),
        (
            "ALTER TYPE id0 ALTER FIELD number TYPE INTEGER",
            "CREATE TYPE id0 AS STRUCT (login TEXT, number INTEGER, note TEXT, access_hash BIGINT)",
        ),
        (
            "ALTER TYPE id0 DROP FIELD note",
            "CREATE TYPE id0 AS STRUCT (login TEXT, number INTEGER, DROPPED, access_hash BIGINT)",
        ),
    ] {
        rows(&conn, checkpoint).await;
        let file_before = std::fs::read(path).unwrap();
        let wal_before = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        let started = Instant::now();
        conn.execute(statement, ()).await.unwrap();
        let took = started.elapsed();
        // What the statement wrote is in the write-ahead log: a few pages.
        let wal_after = std::fs::metadata(&wal).unwrap().len();
        let frames = (wal_after - wal_before.min(wal_after)) as usize / (page_size + 24);
        assert!(frames <= 4, "{statement} wrote {frames} pages");
        assert_eq!(rows(&conn, sample).await, sample_before, "{statement}");
        // In the database file, only pages of the catalog differ.
        rows(&conn, checkpoint).await;
        assert_eq!(rows(&conn, "PRAGMA page_count").await, pages_before);
        let file_after = std::fs::read(path).unwrap();
        assert_eq!(file_after.len(), file_before.len());
        let changed_pages: Vec<usize> = file_before
            .chunks(page_size)
            .zip(file_after.chunks(page_size))
            .enumerate()
            .filter(|(_, (before, after))| before != after)
            .map(|(page, _)| page + 1)
            .collect();
        assert!(
            changed_pages.len() <= 4,
            "{statement} changed pages {changed_pages:?}"
        );
        assert_eq!(
            rows(&conn, "SELECT sql FROM __turso_internal_types WHERE name = 'id0'").await,
            [type_after]
        );
        println!(
            "{statement} on {count} rows in {TABLES} tables (written in {filled:?}): {took:?}, \
             {frames} pages written to the log, pages {changed_pages:?} of {} differ in the \
             file of {} bytes",
            file_before.len() / page_size,
            file_before.len(),
        );
    }

    // The fields are read and written under the type as it is now, in each
    // table, and the indexes still find the rows.
    for table in [0, 7, TABLES - 1] {
        batch(
            &conn,
            &format!(
                "INSERT INTO t{table}(social, name) VALUES
                    (union_value('v0', struct_pack('new', 1000, NULL, 7)), 'new');
                 UPDATE t{table} SET social = union_value('v0',
                    struct_set(union_extract(social, 'v0'), 'access_hash', 5))
                 WHERE name = 'name0';"
            ),
        )
        .await;
        assert_eq!(
            rows(
                &conn,
                &format!(
                    "SELECT name, social.v0.login, social.v0.number, social.v0.access_hash \
                     FROM t{table} WHERE name IN ('name0', 'new') ORDER BY name"
                )
            )
            .await,
            ["name0|account0|0|5", "new|new|1000|7"]
        );
        let by_number = format!(
            "SELECT name FROM t{table} \
             WHERE struct_extract(union_extract(social, 'v0'), 'number') = 1000"
        );
        assert_eq!(rows(&conn, &by_number).await, ["new"]);
        let plan = rows(&conn, &format!("EXPLAIN QUERY PLAN {by_number}")).await;
        assert!(plan[0].contains(&format!("t{table}_v0")), "{plan:?}");
    }
    // The index names `number` of id0 and `account` of id18.
    for (statement, index) in [
        ("ALTER TYPE id0 DROP FIELD number", "_v0 depends on it"),
        (
            "ALTER TYPE id18 RENAME FIELD account TO login",
            "_v18 depends on it",
        ),
    ] {
        let refused = error(&conn, statement).await;
        assert!(refused.contains(index), "{refused}");
    }
    // `account` of the other 18 types has no index.
    batch(&conn, "ALTER TYPE id17 RENAME FIELD account TO login").await;
    assert_eq!(rows(&conn, "PRAGMA integrity_check").await, ["ok"]);
}

/// A connection that was open before the change, with statements that it
/// prepared before the change, reads and writes the fields of the type as
/// it is now.
#[tokio::test]
async fn a_second_connection_reads_the_changed_fields() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("second.db");
    let db = Builder::new_local(path.to_str().unwrap())
        .experimental_custom_types(true)
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();
    let other = db.connect().unwrap();
    batch(
        &conn,
        "CREATE TYPE tg AS STRUCT(chat_id BIGINT, name TEXT);
         CREATE TABLE t(id INTEGER PRIMARY KEY, s tg) STRICT;
         INSERT INTO t VALUES (1, struct_pack(7, 'a'));",
    )
    .await;
    let mut read = other
        .prepare("SELECT id, hex(s), struct_extract(s, 'chat_id') FROM t ORDER BY id")
        .await
        .unwrap();
    let mut write = other
        .prepare("INSERT INTO t VALUES (?1, struct_pack(?2, ?3))")
        .await
        .unwrap();
    assert_eq!(rows_of(&mut read).await, ["1|03010F0761|7"]);

    batch(&conn, "ALTER TYPE tg ADD FIELD hash BIGINT").await;
    write.execute((2, 8, "b")).await.unwrap();
    assert_eq!(
        rows_of(&mut read).await,
        ["1|03010F0761|7", "2|03010F0862|8"]
    );
    assert_eq!(
        rows(&other, "SELECT id, s.name, s.hash FROM t ORDER BY id").await,
        ["1|a|NULL", "2|b|NULL"]
    );
    // A bound record that has the new field is stored as it is.
    other
        .execute(
            "INSERT INTO t VALUES (3, ?1)",
            (vec![4u8, 1, 15, 1, 9, b'c', 5],),
        )
        .await
        .unwrap();
    assert_eq!(
        rows(
            &conn,
            "SELECT s.chat_id, s.name, s.hash FROM t WHERE id = 3"
        )
        .await,
        ["9|c|5"]
    );

    batch(&conn, "ALTER TYPE tg DROP FIELD name").await;
    // The statement would put ?3 at the place of the dropped field.
    let refused = write.execute((4, 9, "d")).await.unwrap_err().to_string();
    assert!(refused.contains("position of a dropped field"), "{refused}");
    assert_eq!(
        rows(&other, "SELECT id, s.chat_id, s.hash FROM t ORDER BY id").await,
        ["1|7|NULL", "2|8|NULL", "3|9|5"]
    );
}

const CHILD_TEST: &str = "struct_fields_child_process";
const CHILD_PATH: &str = "FIFTEEN_STRUCT_FIELDS_DB_PATH";

/// This process has the database open, and has read its schema, before
/// another process changes the type. Its next statement names the new
/// field.
#[tokio::test]
async fn a_process_that_was_open_before_reads_and_writes_the_new_field() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("open_before.db");
    let path = path.to_str().unwrap();
    let conn = open_for_processes(path).await;
    batch(
        &conn,
        "CREATE TYPE tg AS STRUCT(chat_id BIGINT, name TEXT);
         CREATE TABLE t(id INTEGER PRIMARY KEY, s tg) STRICT;
         INSERT INTO t VALUES (1, struct_pack(7, 'a'));",
    )
    .await;
    assert_eq!(rows(&conn, "SELECT s.name FROM t").await, ["a"]);

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg(CHILD_TEST)
        .arg("--exact")
        .arg("--nocapture")
        .env(CHILD_PATH, path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "child process failed: stdout={}; stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    batch(
        &conn,
        "UPDATE t SET s = struct_set(s, 'hash', 1) WHERE id = 1",
    )
    .await;
    assert_eq!(
        rows(
            &conn,
            "SELECT id, s.chat_id, s.handle, s.hash FROM t ORDER BY id"
        )
        .await,
        ["1|7|a|1", "2|8|b|2"]
    );
}

/// What the test above runs in another process. It does nothing as a test
/// of its own.
#[tokio::test]
async fn struct_fields_child_process() {
    let Some(path) = std::env::var_os(CHILD_PATH) else {
        return;
    };
    let conn = open_for_processes(path.to_str().unwrap()).await;
    batch(
        &conn,
        "ALTER TYPE tg ADD FIELD hash BIGINT;
         ALTER TYPE tg RENAME FIELD name TO handle;
         INSERT INTO t VALUES (2, struct_pack(8, 'b', 2));",
    )
    .await;
}

/// The statements belong to the dialect that has custom types.
#[tokio::test]
async fn without_the_flag_the_changes_are_refused() {
    let conn = Builder::new_local(":memory:")
        .build()
        .await
        .unwrap()
        .connect()
        .unwrap();
    for sql in [
        "ALTER TYPE p ADD FIELD z INT",
        "ALTER TYPE p DROP FIELD z",
        "ALTER TYPE p RENAME FIELD z TO w",
        "ALTER TYPE p ALTER FIELD z TYPE INT",
        "SELECT struct_set(x'0100', 'a', 1)",
    ] {
        assert!(conn.execute(sql, ()).await.is_err(), "{sql} was accepted");
    }
}
