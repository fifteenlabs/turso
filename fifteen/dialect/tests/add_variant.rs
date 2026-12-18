//! `ALTER TYPE ... ADD VARIANT` through the Rust SDK, as the application
//! and diesel reach it.

mod common;

use common::{error, old_database, open, open_database, rows, show};
use std::time::Instant;
use tempfile::TempDir;
use turso::{Builder, Connection, Statement};

/// The rows of a prepared statement, each as its values joined with `|`.
async fn rows_of(statement: &mut Statement) -> Vec<String> {
    let mut rows = statement.query(()).await.unwrap();
    let mut out = Vec::new();
    while let Some(row) = rows.next().await.unwrap() {
        let values: Vec<String> = (0..row.column_count())
            .map(|i| show(&row.get_value(i).unwrap()))
            .collect();
        out.push(values.join("|"));
    }
    out
}

async fn batch(conn: &Connection, sql: &str) {
    conn.execute_batch(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

const SOCIAL: &str = "CREATE TYPE tg AS STRUCT(chat_id BIGINT, name TEXT);
     CREATE TYPE google AS STRUCT(account TEXT, resource TEXT);
     CREATE TYPE social AS UNION(telegram tg, slack TEXT);
     CREATE TABLE t(id INTEGER PRIMARY KEY, s social NOT NULL) STRICT;
     CREATE INDEX t_tag ON t(union_tag(s));
     INSERT INTO t VALUES (1, union_value('telegram', struct_pack(7, 'a')));
     INSERT INTO t VALUES (2, union_value('slack', 'U1'));";

const ROWS_OF_T: &str = "SELECT id, union_tag(s), hex(s) FROM t ORDER BY id";
const TYPE_OF_SOCIAL: &str = "SELECT sql FROM __turso_internal_types WHERE name = 'social'";

/// A database of the old base gets a variant. The rows that it had read
/// back with the same bytes and the same variants as the old base wrote.
#[tokio::test]
async fn database_of_the_old_base_gains_a_variant() {
    let (_dir, path) = old_database();
    let all = "SELECT id, union_tag(social), hex(social), union_tag(p), hex(p), hex(pos) \
               FROM contacts ORDER BY id";
    let first = "SELECT id, union_tag(social), hex(social) FROM contacts WHERE id <= 4 ORDER BY id";
    // What the old base printed for these rows.
    let first_of_the_old_base = [
        "1|telegram|00022403011D64616C6963655F7467",
        "2|slack|0102175530424F42",
        "3|phone|02020500039EED0207",
        "4|NULL|",
    ];
    let before = {
        let conn = open(&path).await.unwrap();
        let before = rows(&conn, all).await;
        assert_eq!(before.len(), 300);
        assert_eq!(rows(&conn, first).await, first_of_the_old_base);
        batch(
            &conn,
            "CREATE TYPE google_contact_id AS STRUCT(account TEXT, resource TEXT);
             ALTER TYPE social_id ADD VARIANT google_contact google_contact_id;
             ALTER TYPE payload ADD VARIANT b BLOB;",
        )
        .await;
        assert_eq!(rows(&conn, all).await, before);
        batch(
            &conn,
            "INSERT INTO contacts(id, name, social, big, flag, p) VALUES
                (301, 'erin', union_value('google_contact', struct_pack('me@x', 'people/c1')),
                 1, true, union_value('b', x'0A0B'));",
        )
        .await;
        before
    };

    let conn = open(&path).await.unwrap();
    assert_eq!(
        rows(
            &conn,
            "SELECT sql FROM __turso_internal_types WHERE name IN ('social_id', 'payload') \
             ORDER BY name"
        )
        .await,
        [
            "CREATE TYPE payload AS UNION(n INT, s TEXT, b BLOB)",
            "CREATE TYPE social_id AS UNION(telegram telegram_id, slack TEXT, phone BIGINT, \
             google_contact google_contact_id)",
        ]
    );
    assert_eq!(
        rows(&conn, &all.replace("ORDER BY", "WHERE id <= 300 ORDER BY")).await,
        before
    );
    assert_eq!(rows(&conn, first).await, first_of_the_old_base);
    assert_eq!(
        rows(
            &conn,
            "SELECT union_tag(social), social.google_contact.resource, hex(social), \
                    union_tag(p), hex(p.b) \
             FROM contacts WHERE id = 301"
        )
        .await,
        ["google_contact|people/c1|03022C03151F6D65407870656F706C652F6331|b|0A0B"]
    );
    // The indexes of the old base take the new variant and still find the
    // old ones.
    for (sql, index, expected) in [
        (
            "SELECT id FROM contacts WHERE union_tag(social) = 'google_contact'",
            "contacts_tag",
            vec!["301"],
        ),
        (
            "SELECT id FROM contacts WHERE union_tag(social) = 'telegram'",
            "contacts_tag",
            vec!["1"],
        ),
        (
            "SELECT id FROM contacts WHERE union_extract(social, 'slack') = 'U250'",
            "contacts_slack",
            vec!["250"],
        ),
    ] {
        assert_eq!(rows(&conn, sql).await, expected, "{sql}");
        let plan = rows(&conn, &format!("EXPLAIN QUERY PLAN {sql}")).await;
        assert!(plan[0].contains(index), "{sql}: {plan:?}");
    }
    assert_eq!(
        rows(
            &conn,
            "SELECT count(*) FROM contacts WHERE union_tag(social) = 'slack'"
        )
        .await,
        ["297"]
    );
    assert_eq!(rows(&conn, "PRAGMA integrity_check").await, ["ok"]);
}

/// The number of rows of the large table. A debug build is slow, so it
/// takes fewer rows; `ADD_VARIANT_ROWS` sets another number.
fn large_table_rows() -> usize {
    match std::env::var("ADD_VARIANT_ROWS") {
        Ok(rows) => rows.parse().expect("ADD_VARIANT_ROWS is a number"),
        Err(_) if cfg!(debug_assertions) => 4_000,
        Err(_) => 300_000,
    }
}

const STRUCT_VARIANTS: usize = 19;

/// The shape that the application has: a union of 19 struct types, in a
/// table with indexes on the variant and on fields of the variants. The
/// type gets variant 20. The statement writes the row of the type and no
/// page of the table or of its indexes.
#[tokio::test]
async fn a_union_of_structs_gains_a_variant_without_a_rewrite() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("large.db");
    let wal = dir.path().join("large.db-wal");
    let path = path.to_str().unwrap();
    let conn = open(path).await.unwrap();

    let mut setup = String::new();
    for i in 0..=STRUCT_VARIANTS {
        setup += &format!("CREATE TYPE id{i} AS STRUCT(account TEXT, number BIGINT);\n");
    }
    let variants: Vec<String> = (0..STRUCT_VARIANTS)
        .map(|i| format!("v{i} id{i}"))
        .collect();
    setup += &format!("CREATE TYPE social AS UNION({});\n", variants.join(", "));
    setup += "CREATE TABLE contacts(id INTEGER PRIMARY KEY, social social NOT NULL, \
              name TEXT NOT NULL) STRICT;
              CREATE INDEX contacts_tag ON contacts(union_tag(social));
              CREATE INDEX contacts_name ON contacts(name);
              CREATE INDEX contacts_v0 ON \
                contacts(struct_extract(union_extract(social, 'v0'), 'number'));
              CREATE INDEX contacts_v18 ON \
                contacts(struct_extract(union_extract(social, 'v18'), 'account'));\n";
    for i in 0..STRUCT_VARIANTS {
        setup += &format!(
            "INSERT INTO contacts(social, name) VALUES \
             (union_value('v{i}', struct_pack('account{i}', {i})), 'name{i}');\n"
        );
    }
    batch(&conn, &setup).await;
    let started_fill = Instant::now();
    let wanted = large_table_rows();
    let mut count = STRUCT_VARIANTS;
    while count < wanted {
        // A row keeps its variant and gets another number in its name.
        batch(
            &conn,
            "INSERT INTO contacts(social, name) SELECT social, name || '-' || id FROM contacts",
        )
        .await;
        count *= 2;
    }

    let filled = started_fill.elapsed();
    let checkpoint = "PRAGMA wal_checkpoint(TRUNCATE)";
    rows(&conn, checkpoint).await;
    let page_size: usize = rows(&conn, "PRAGMA page_size").await[0].parse().unwrap();
    let tags = "SELECT union_tag(social), count(*) FROM contacts GROUP BY 1 ORDER BY 1";
    let sample = "SELECT id, union_tag(social), hex(social), name FROM contacts \
                  WHERE id % 997 = 0 ORDER BY id";
    let tags_before = rows(&conn, tags).await;
    let sample_before = rows(&conn, sample).await;
    assert_eq!(tags_before.len(), STRUCT_VARIANTS);

    batch(&conn, "CREATE TYPE mood AS ENUM ('sad', 'ok')").await;
    let enum_changed = conn
        .execute("ALTER TYPE mood ADD VALUE 'good'", ())
        .await
        .unwrap();
    rows(&conn, checkpoint).await;
    let pages_before = rows(&conn, "PRAGMA page_count").await;
    let file_before = std::fs::read(path).unwrap();
    let wal_before = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);

    let started = Instant::now();
    let changed = conn
        .execute("ALTER TYPE social ADD VARIANT v19 id19", ())
        .await
        .unwrap();
    let took = started.elapsed();

    // What the statement wrote is in the write-ahead log: a few pages.
    let wal_after = std::fs::metadata(&wal).unwrap().len();
    let frames = (wal_after - wal_before.min(wal_after)) as usize / (page_size + 24);
    // The statement reports the number of changes that ALTER TYPE ... ADD
    // VALUE reports for an enum type: both store the row of their type
    // again.
    assert_eq!(changed, enum_changed);
    assert!(frames <= 4, "ALTER TYPE wrote {frames} pages");
    assert_eq!(rows(&conn, tags).await, tags_before);
    assert_eq!(rows(&conn, sample).await, sample_before);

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
        "ALTER TYPE changed pages {changed_pages:?}"
    );
    println!(
        "ALTER TYPE ... ADD VARIANT on {count} rows (written in {filled:?}): {took:?}, {frames} \
         pages written to the log, pages {changed_pages:?} of {} differ in the file of {} bytes",
        file_before.len() / page_size,
        file_before.len(),
    );

    // The new variant is written and found, and the old ones still are.
    batch(
        &conn,
        "INSERT INTO contacts(social, name) VALUES
            (union_value('v19', struct_pack('account19', 19)), 'name19');
         CREATE INDEX contacts_v19 ON
            contacts(struct_extract(union_extract(social, 'v19'), 'number'));",
    )
    .await;
    for (sql, index, expected) in [
        (
            "SELECT name FROM contacts WHERE union_tag(social) = 'v19'".to_string(),
            "contacts_tag",
            "name19".to_string(),
        ),
        (
            "SELECT name FROM contacts \
             WHERE struct_extract(union_extract(social, 'v19'), 'number') = 19"
                .to_string(),
            "contacts_v19",
            "name19".to_string(),
        ),
        (
            "SELECT count(*) FROM contacts \
             WHERE struct_extract(union_extract(social, 'v0'), 'number') = 0"
                .to_string(),
            "contacts_v0",
            (count / STRUCT_VARIANTS).to_string(),
        ),
        (
            "SELECT count(*) FROM contacts \
             WHERE struct_extract(union_extract(social, 'v18'), 'account') = 'account18'"
                .to_string(),
            "contacts_v18",
            (count / STRUCT_VARIANTS).to_string(),
        ),
        (
            "SELECT count(*) FROM contacts WHERE union_tag(social) = 'v7'".to_string(),
            "contacts_tag",
            (count / STRUCT_VARIANTS).to_string(),
        ),
    ] {
        assert_eq!(rows(&conn, &sql).await, [expected], "{sql}");
        let plan = rows(&conn, &format!("EXPLAIN QUERY PLAN {sql}")).await;
        assert!(plan[0].contains(index), "{sql}: {plan:?}");
    }
    assert_eq!(
        rows(
            &conn,
            "SELECT social.v19.account, hex(social) FROM contacts WHERE name = 'name19'"
        )
        .await,
        ["account19|130226031F016163636F756E74313913"]
    );
    assert_eq!(rows(&conn, sample).await, sample_before);
    assert_eq!(rows(&conn, "PRAGMA integrity_check").await, ["ok"]);
}

/// The type gets a variant and a row of it in one transaction, and the
/// transaction is rolled back. The type and the rows are as before, and a
/// statement that was prepared before the transaction still works.
#[tokio::test]
async fn a_rolled_back_transaction_leaves_the_type_as_it_was() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("rollback.db");
    let db = open_database(path.to_str().unwrap()).await.unwrap();
    let conn = db.connect().unwrap();
    let other = db.connect().unwrap();
    batch(&conn, SOCIAL).await;
    let before = rows(&conn, ROWS_OF_T).await;
    let type_before = rows(&conn, TYPE_OF_SOCIAL).await;
    let mut tags = conn
        .prepare("SELECT id, union_tag(s) FROM t ORDER BY id")
        .await
        .unwrap();
    let mut insert = conn
        .prepare("INSERT INTO t VALUES (?1, union_value('slack', ?2))")
        .await
        .unwrap();
    assert_eq!(rows_of(&mut tags).await, ["1|telegram", "2|slack"]);

    batch(
        &conn,
        "BEGIN;
         ALTER TYPE social ADD VARIANT google_contact google;
         INSERT INTO t VALUES (3, union_value('google_contact', struct_pack('me@x', 'people/c1')));",
    )
    .await;
    assert_eq!(
        rows_of(&mut tags).await,
        ["1|telegram", "2|slack", "3|google_contact"]
    );
    assert_eq!(rows(&other, ROWS_OF_T).await, before);
    batch(&conn, "ROLLBACK").await;

    for conn in [&conn, &other] {
        assert_eq!(rows(conn, TYPE_OF_SOCIAL).await, type_before);
        assert_eq!(rows(conn, ROWS_OF_T).await, before);
        let message = error(
            conn,
            "INSERT INTO t VALUES (3, union_value('google_contact', struct_pack('a', 'b')))",
        )
        .await;
        assert!(
            message.contains("unknown variant 'google_contact'"),
            "{message}"
        );
    }
    assert_eq!(rows_of(&mut tags).await, ["1|telegram", "2|slack"]);
    insert.execute((3, "U3")).await.unwrap();
    assert_eq!(
        rows_of(&mut tags).await,
        ["1|telegram", "2|slack", "3|slack"]
    );

    // The same statements, committed.
    batch(
        &conn,
        "BEGIN;
         ALTER TYPE social ADD VARIANT google_contact google;
         INSERT INTO t VALUES (4, union_value('google_contact', struct_pack('me@x', 'people/c1')));
         COMMIT;",
    )
    .await;
    let expected = ["1|telegram", "2|slack", "3|slack", "4|google_contact"];
    assert_eq!(rows_of(&mut tags).await, expected);
    insert.execute((5, "U5")).await.unwrap();
    assert_eq!(
        rows(
            &other,
            "SELECT id, union_tag(s), s.google_contact.resource FROM t WHERE id >= 4"
        )
        .await,
        ["4|google_contact|people/c1", "5|slack|NULL"]
    );
}

/// A connection that was open before the change, with a statement that it
/// prepared before the change, reads and writes the new variant.
#[tokio::test]
async fn a_second_connection_reads_the_new_variant() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("connections.db");
    let db = open_database(path.to_str().unwrap()).await.unwrap();
    let conn = db.connect().unwrap();
    let other = db.connect().unwrap();
    batch(&conn, SOCIAL).await;
    let mut tags = other
        .prepare("SELECT id, union_tag(s), s.slack FROM t ORDER BY id")
        .await
        .unwrap();
    assert_eq!(rows_of(&mut tags).await, ["1|telegram|NULL", "2|slack|U1"]);

    batch(
        &conn,
        "ALTER TYPE social ADD VARIANT google_contact google;
         INSERT INTO t VALUES (3, union_value('google_contact', struct_pack('me@x', 'people/c1')));",
    )
    .await;

    assert_eq!(
        rows_of(&mut tags).await,
        ["1|telegram|NULL", "2|slack|U1", "3|google_contact|NULL"]
    );
    batch(
        &other,
        "INSERT INTO t VALUES (4, union_value('google_contact', struct_pack('you@x', 'people/c2')))",
    )
    .await;
    assert_eq!(
        rows(
            &conn,
            "SELECT id, s.google_contact.account FROM t WHERE union_tag(s) = 'google_contact'"
        )
        .await,
        ["3|me@x", "4|you@x"]
    );
    // A connection that is opened after the change.
    let third = db.connect().unwrap();
    assert_eq!(rows(&third, ROWS_OF_T).await, rows(&conn, ROWS_OF_T).await);
}

const CHILD_TEST: &str = "add_variant_child_process";
const CHILD_PATH: &str = "FIFTEEN_ADD_VARIANT_DB_PATH";
/// Set when the child process is the one that adds the variant.
const CHILD_ADDS: &str = "FIFTEEN_ADD_VARIANT_CHILD_ADDS";

async fn open_for_processes(path: &str) -> Connection {
    Builder::new_local(path)
        .experimental_custom_types(true)
        .experimental_multiprocess_wal(true)
        .build()
        .await
        .unwrap()
        .connect()
        .unwrap()
}

/// A second process that opens the database while this one has it open
/// reads the new variant.
#[tokio::test]
async fn a_second_process_reads_the_new_variant() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("processes.db");
    let path = path.to_str().unwrap();
    let conn = open_for_processes(path).await;
    batch(&conn, SOCIAL).await;
    batch(
        &conn,
        "ALTER TYPE social ADD VARIANT google_contact google;
         INSERT INTO t VALUES (3, union_value('google_contact', struct_pack('me@x', 'people/c1')));",
    )
    .await;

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
    assert_eq!(
        rows(&conn, "SELECT id, union_tag(s) FROM t ORDER BY id").await,
        [
            "1|telegram",
            "2|slack",
            "3|google_contact",
            "4|google_contact"
        ]
    );
}

/// This process has the database open, and has read its schema, before
/// another process adds the variant. Its next statement names the variant.
#[tokio::test]
async fn a_process_that_was_open_before_reads_and_writes_the_new_variant() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("open_before.db");
    let path = path.to_str().unwrap();
    let conn = open_for_processes(path).await;
    batch(&conn, SOCIAL).await;
    assert_eq!(rows(&conn, ROWS_OF_T).await.len(), 2);

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg(CHILD_TEST)
        .arg("--exact")
        .arg("--nocapture")
        .env(CHILD_PATH, path)
        .env(CHILD_ADDS, "1")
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
        "INSERT INTO t VALUES (4, union_value('google_contact', struct_pack('me@x', 'people/c1')))",
    )
    .await;
    assert_eq!(
        rows(
            &conn,
            "SELECT id, s.google_contact.resource FROM t WHERE id >= 3 ORDER BY id"
        )
        .await,
        ["3|people/c0", "4|people/c1"]
    );
}

#[tokio::test]
async fn add_variant_child_process() {
    let Some(path) = std::env::var_os(CHILD_PATH) else {
        return;
    };
    let conn = open_for_processes(path.to_str().unwrap()).await;
    if std::env::var_os(CHILD_ADDS).is_some() {
        batch(
            &conn,
            "ALTER TYPE social ADD VARIANT google_contact google;
             INSERT INTO t VALUES
                (3, union_value('google_contact', struct_pack('you@x', 'people/c0')));",
        )
        .await;
        return;
    }
    assert_eq!(
        rows(
            &conn,
            "SELECT id, union_tag(s), s.google_contact.resource FROM t ORDER BY id"
        )
        .await,
        [
            "1|telegram|NULL",
            "2|slack|NULL",
            "3|google_contact|people/c1"
        ]
    );
    batch(
        &conn,
        "INSERT INTO t VALUES (4, union_value('google_contact', struct_pack('you@x', 'people/c2')))",
    )
    .await;
}

/// A union in a union and a union in a struct take the new variant of the
/// inner union.
#[tokio::test]
async fn a_union_in_a_union_and_in_a_struct_gains_the_variant() {
    let conn = open(":memory:").await.unwrap();
    batch(&conn, SOCIAL).await;
    batch(
        &conn,
        "CREATE TYPE owner AS UNION(person social, team TEXT);
         CREATE TYPE entry AS STRUCT(position INT, who social);
         CREATE TABLE nested(id INTEGER PRIMARY KEY, o owner, e entry) STRICT;
         INSERT INTO nested(id, o) VALUES (1, union_value('person', union_value('slack', 'U1')));
         UPDATE nested SET e = struct_pack(1, (SELECT s FROM t WHERE id = 2));",
    )
    .await;
    let old = "SELECT hex(o), hex(e) FROM nested WHERE id = 1";
    let before = rows(&conn, old).await;

    batch(
        &conn,
        "ALTER TYPE social ADD VARIANT google_contact google;
         INSERT INTO t VALUES (3, union_value('google_contact', struct_pack('me@x', 'people/c1')));
         INSERT INTO nested(id, o) VALUES
            (2, union_value('person', union_value('google_contact', struct_pack('me@x', 'people/c1'))));
         UPDATE nested SET e = struct_pack(2, (SELECT s FROM t WHERE id = 3)) WHERE id = 2;",
    )
    .await;
    assert_eq!(rows(&conn, old).await, before);
    // The inner value is the value of the column of `t`: it starts with the
    // position of the new variant.
    let inner = rows(&conn, "SELECT hex(s) FROM t WHERE id = 3").await;
    assert!(inner[0].starts_with("02"), "{inner:?}");
    assert_eq!(
        rows(
            &conn,
            "SELECT union_tag(o), hex(o.person), hex(e.who), e.position FROM nested WHERE id = 2"
        )
        .await,
        [format!("person|{0}|{0}|2", inner[0])]
    );
    // The outer types cannot take the inner one into itself.
    for sql in [
        "ALTER TYPE social ADD VARIANT o owner",
        "ALTER TYPE social ADD VARIANT e entry",
    ] {
        let message = error(&conn, sql).await;
        assert!(
            message.contains("cannot hold a value of type social itself"),
            "{sql}: {message}"
        );
    }
}

#[tokio::test]
async fn a_type_that_more_than_twenty_tables_use_gains_a_variant() {
    let conn = open(":memory:").await.unwrap();
    batch(&conn, SOCIAL).await;
    let tables = 24;
    let mut setup = String::new();
    for i in 0..tables {
        setup += &format!(
            "CREATE TABLE u{i}(id INTEGER PRIMARY KEY, s social, other social) STRICT;
             CREATE INDEX u{i}_tag ON u{i}(union_tag(s));
             INSERT INTO u{i} VALUES (1, union_value('slack', 'U{i}'), NULL);\n"
        );
    }
    batch(&conn, &setup).await;
    batch(&conn, "ALTER TYPE social ADD VARIANT google_contact google").await;
    for i in 0..tables {
        batch(
            &conn,
            &format!(
                "INSERT INTO u{i} VALUES (2, union_value('google_contact', struct_pack('a{i}', 'r')),
                                          union_value('google_contact', struct_pack('b{i}', 'r')))"
            ),
        )
        .await;
        assert_eq!(
            rows(
                &conn,
                &format!(
                    "SELECT id, union_tag(s), s.slack, s.google_contact.account, \
                            other.google_contact.account \
                     FROM u{i} ORDER BY id"
                )
            )
            .await,
            [
                format!("1|slack|U{i}|NULL|NULL"),
                format!("2|google_contact|NULL|a{i}|b{i}")
            ]
        );
        assert_eq!(
            rows(
                &conn,
                &format!("SELECT id FROM u{i} WHERE union_tag(s) = 'google_contact'")
            )
            .await,
            ["2"]
        );
    }
    assert_eq!(rows(&conn, "PRAGMA integrity_check").await, ["ok"]);
}

#[tokio::test]
async fn add_variant_refuses_what_it_cannot_add() {
    let conn = open(":memory:").await.unwrap();
    batch(&conn, SOCIAL).await;
    batch(&conn, "CREATE DOMAIN positive AS integer CHECK (value > 0)").await;
    let before = rows(&conn, TYPE_OF_SOCIAL).await;
    for (sql, expected) in [
        (
            "ALTER TYPE nosuch ADD VARIANT x INT",
            "no such type: nosuch",
        ),
        // The types that the dialect adds are built in.
        (
            "ALTER TYPE bigint ADD VARIANT x INT",
            "cannot alter built-in type: bigint",
        ),
        (
            "ALTER TYPE uuid ADD VARIANT x INT",
            "cannot alter built-in type: uuid",
        ),
        (
            "ALTER TYPE positive ADD VARIANT x INT",
            "it is a domain, not a union",
        ),
        (
            "ALTER TYPE tg ADD VARIANT x INT",
            "it is a struct, not a union",
        ),
        (
            "ALTER TYPE social ADD VARIANT slack TEXT",
            "variant slack of type social already exists",
        ),
        (
            "ALTER TYPE social ADD VARIANT x nosuch",
            "unknown datatype for variant x of type social: \"nosuch\"",
        ),
        (
            "ALTER TYPE social ADD VARIANT x social",
            "cannot hold a value of type social itself",
        ),
        (
            "ALTER TYPE social ADD VARIANT x BIGINT[]",
            "cannot be an array",
        ),
        (
            "ALTER TYPE social ADD VARIANT x VARCHAR(10)",
            "cannot have parameters",
        ),
    ] {
        let message = error(&conn, sql).await;
        assert!(message.contains(expected), "{sql}: {message}");
        assert_eq!(rows(&conn, TYPE_OF_SOCIAL).await, before, "{sql}");
    }
    // The types of the dialect are types of a variant.
    batch(
        &conn,
        "ALTER TYPE social ADD VARIANT phone BIGINT;
         ALTER TYPE social ADD VARIANT flag BOOLEAN;
         ALTER TYPE social ADD VARIANT IF NOT EXISTS phone TEXT;
         INSERT INTO t VALUES (3, union_value('phone', 15551234567));",
    )
    .await;
    assert_eq!(
        rows(&conn, "SELECT union_tag(s), s.phone FROM t WHERE id = 3").await,
        ["phone|15551234567"]
    );
}

#[tokio::test]
async fn a_type_takes_256_variants_and_no_more() {
    let conn = open(":memory:").await.unwrap();
    let variants: Vec<String> = (0..255).map(|i| format!("v{i} tg")).collect();
    batch(
        &conn,
        &format!(
            "CREATE TYPE tg AS STRUCT(chat_id BIGINT, name TEXT);
             CREATE TYPE wide AS UNION({});
             CREATE TABLE t(id INTEGER PRIMARY KEY, w wide) STRICT;
             ALTER TYPE wide ADD VARIANT v255 tg;
             INSERT INTO t VALUES (1, union_value('v255', struct_pack(7, 'last')));",
            variants.join(", ")
        ),
    )
    .await;
    assert_eq!(
        rows(
            &conn,
            "SELECT union_tag(w), w.v255.name, substr(hex(w), 1, 2) FROM t"
        )
        .await,
        ["v255|last|FF"]
    );
    let stored = "SELECT length(sql) FROM __turso_internal_types WHERE name = 'wide'";
    let stored_before = rows(&conn, stored).await;
    // The statement refuses the variant before it writes: its message
    // counts the variants that the type has. The check of the schema, which
    // would come when the new type is stored, counts the variants of the
    // new type.
    let message = error(&conn, "ALTER TYPE wide ADD VARIANT v256 tg").await;
    assert!(
        message.contains("UNION type cannot have more than 256 variants: type wide has 256"),
        "{message}"
    );
    assert_eq!(rows(&conn, stored).await, stored_before);
}

/// A variant cannot be renamed or dropped, so the statement refuses a name
/// that the engine would keep with quotes, as it keeps a keyword.
#[tokio::test]
async fn a_keyword_is_not_the_name_of_a_new_variant() {
    let conn = open(":memory:").await.unwrap();
    batch(&conn, SOCIAL).await;
    for name in [
        "key",
        "first",
        "action",
        "row",
        "\"select\"",
        "\"b c\"",
        "\"\"",
        "É",
    ] {
        let sql = format!("ALTER TYPE social ADD VARIANT {name} TEXT");
        let message = error(&conn, &sql).await;
        assert!(
            message.contains("the name is a keyword or needs quotes"),
            "{sql}: {message}"
        );
    }
    batch(
        &conn,
        "ALTER TYPE social ADD VARIANT \"email\" TEXT;
         INSERT INTO t VALUES (3, union_value('email', 'me@x'));",
    )
    .await;
    assert_eq!(
        rows(&conn, "SELECT s.email FROM t WHERE union_tag(s) = 'email'").await,
        ["me@x"]
    );
}

/// The type is found by its name with quotes and in another case, and the
/// table of types still has one row for it.
#[tokio::test]
async fn a_quoted_type_name_keeps_one_row_of_the_type() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("quoted.db");
    let path = path.to_str().unwrap();
    let types = "SELECT name, sql FROM __turso_internal_types WHERE name LIKE '%social%'";
    let expected =
        ["social|CREATE TYPE social AS UNION(telegram tg, slack TEXT, a INT, b INT, c INT)"];
    {
        let conn = open(path).await.unwrap();
        batch(&conn, SOCIAL).await;
        batch(
            &conn,
            "ALTER TYPE \"social\" ADD VARIANT a INT;
             ALTER TYPE `SOCIAL` ADD VARIANT b INT;
             ALTER TYPE Social ADD VARIANT c INT;",
        )
        .await;
        assert_eq!(rows(&conn, types).await, expected);
    }
    let conn = open(path).await.unwrap();
    assert_eq!(rows(&conn, types).await, expected);
    batch(&conn, "DROP TABLE t; DROP TYPE \"Social\";").await;
    assert_eq!(rows(&conn, types).await, Vec::<String>::new());
    drop(conn);
    let conn = open(path).await.unwrap();
    assert_eq!(rows(&conn, types).await, Vec::<String>::new());
}

/// Without the flag for custom types, the SDK opens the database with the
/// SQLite dialect, which has no custom types.
#[tokio::test]
async fn without_the_flag_add_variant_is_refused() {
    let conn = Builder::new_local(":memory:")
        .build()
        .await
        .unwrap()
        .connect()
        .unwrap();
    let message = error(&conn, "ALTER TYPE social ADD VARIANT slack TEXT").await;
    assert!(
        message.contains("not supported in SQLite mode"),
        "{message}"
    );
}
