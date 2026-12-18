//! `ALTER TYPE ... ADD VARIANT` through the Rust SDK, as the application
//! and diesel reach it.

mod common;

use common::{error, old_database, open, open_database, open_for_processes, rows, rows_of};
use std::time::Instant;
use tempfile::TempDir;
use turso::{Builder, Connection};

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
            "CREATE TYPE payload AS UNION (n INT, s TEXT, b BLOB)",
            "CREATE TYPE social_id AS UNION (telegram telegram_id, slack TEXT, phone BIGINT, \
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

/// The number of rows of the large table. It is small, so that the test
/// is fast in every profile; `ADD_VARIANT_ROWS` sets another number for a
/// measurement.
fn large_table_rows() -> usize {
    match std::env::var("ADD_VARIANT_ROWS") {
        Ok(rows) => rows.parse().expect("ADD_VARIANT_ROWS is a number"),
        Err(_) => 4_000,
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

/// Runs [add_variant_child_process] on the database `path` in another
/// process.
fn spawn_child(path: &str) {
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

    spawn_child(path);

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

/// What [spawn_child] runs. It does nothing as a test of its own.
#[tokio::test]
async fn add_variant_child_process() {
    let Some(path) = std::env::var_os(CHILD_PATH) else {
        return;
    };
    let conn = open_for_processes(path.to_str().unwrap()).await;
    batch(
        &conn,
        "ALTER TYPE social ADD VARIANT google_contact google;
         INSERT INTO t VALUES
            (3, union_value('google_contact', struct_pack('you@x', 'people/c0')));",
    )
    .await;
}

/// The types that the dialect adds are built in: they do not take a variant,
/// and they are types of a variant.
#[tokio::test]
async fn the_types_of_the_dialect_are_types_of_a_variant() {
    let conn = open(":memory:").await.unwrap();
    batch(&conn, SOCIAL).await;
    let before = rows(&conn, TYPE_OF_SOCIAL).await;
    for (sql, expected) in [
        (
            "ALTER TYPE bigint ADD VARIANT x INT",
            "cannot alter built-in type: bigint",
        ),
        (
            "ALTER TYPE uuid ADD VARIANT x INT",
            "cannot alter built-in type: uuid",
        ),
        (
            "ALTER TYPE social ADD VARIANT x BIGINT[]",
            "cannot be an array",
        ),
    ] {
        let message = error(&conn, sql).await;
        assert!(message.contains(expected), "{sql}: {message}");
        assert_eq!(rows(&conn, TYPE_OF_SOCIAL).await, before, "{sql}");
    }
    batch(
        &conn,
        "ALTER TYPE social ADD VARIANT phone BIGINT;
         ALTER TYPE social ADD VARIANT flag BOOLEAN;
         ALTER TYPE social ADD VARIANT uid UUID;
         ALTER TYPE social ADD VARIANT IF NOT EXISTS phone TEXT;
         INSERT INTO t VALUES (3, union_value('phone', 15551234567));
         INSERT INTO t VALUES (4, union_value('flag', true));
         INSERT INTO t VALUES (5, union_value('uid', '0198c6a1-6f6c-7c7e-8b0e-5b1f0a2d3c4e'));",
    )
    .await;
    assert_eq!(
        rows(
            &conn,
            "SELECT union_tag(s), s.phone, s.flag, s.uid FROM t WHERE id >= 3 ORDER BY id"
        )
        .await,
        [
            "phone|15551234567|NULL|NULL",
            "flag|NULL|1|NULL",
            "uid|NULL|NULL|0198c6a1-6f6c-7c7e-8b0e-5b1f0a2d3c4e"
        ]
    );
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
