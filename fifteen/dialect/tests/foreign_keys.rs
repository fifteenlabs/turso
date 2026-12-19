//! Foreign keys whose parent key is a column of a UNION or STRUCT type,
//! through the Rust SDK, as the application declares them: the ON DELETE and
//! ON UPDATE actions compare and store the bytes of the key.

mod common;

use common::{error, open, rows};
use turso::Connection;

async fn batch(conn: &Connection, sql: &str) {
    conn.execute_batch(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn assert_consistent(conn: &Connection) {
    assert_eq!(rows(conn, "PRAGMA foreign_key_check").await, [""; 0]);
    assert_eq!(rows(conn, "PRAGMA integrity_check").await, ["ok"]);
}

/// Tables like those of the application: a union is the primary key of
/// `socials`, and other tables reference it with each action.
const SOCIALS: &str = "PRAGMA foreign_keys = ON;
     CREATE TYPE tg AS STRUCT(chat_id BIGINT, name TEXT);
     CREATE TYPE social_id AS UNION(telegram tg, slack TEXT, phone BIGINT);
     CREATE TABLE socials(id social_id PRIMARY KEY, name TEXT NOT NULL) STRICT;
     CREATE TABLE contact_socials(
         contact BIGINT NOT NULL,
         social social_id NOT NULL REFERENCES socials(id) ON DELETE CASCADE ON UPDATE CASCADE,
         PRIMARY KEY (contact, social)) STRICT;
     CREATE TABLE avatars(
         social social_id PRIMARY KEY
             REFERENCES socials(id) ON DELETE CASCADE ON UPDATE CASCADE,
         seen TIMESTAMP) STRICT;
     CREATE TABLE drafts(
         id INTEGER PRIMARY KEY,
         social social_id REFERENCES socials(id) ON DELETE SET NULL ON UPDATE SET NULL) STRICT;
     CREATE TABLE pins(
         id INTEGER PRIMARY KEY,
         social social_id REFERENCES socials(id) ON DELETE RESTRICT) STRICT;
     INSERT INTO socials VALUES (union_value('telegram', struct_pack(7, 'alice')), 'alice');
     INSERT INTO socials VALUES (union_value('slack', 'U1'), 'bob');
     INSERT INTO socials VALUES (union_value('phone', 15550100), 'carol');
     INSERT INTO contact_socials VALUES (1, union_value('telegram', struct_pack(7, 'alice')));
     INSERT INTO contact_socials VALUES (1, union_value('slack', 'U1'));
     INSERT INTO contact_socials VALUES (2, union_value('phone', 15550100));
     INSERT INTO avatars VALUES (union_value('telegram', struct_pack(7, 'alice')), '2026-12-19 10:00:00');
     INSERT INTO avatars VALUES (union_value('slack', 'U1'), NULL);
     INSERT INTO drafts VALUES (1, union_value('telegram', struct_pack(7, 'alice')));
     INSERT INTO drafts VALUES (2, union_value('slack', 'U1'));
     INSERT INTO pins VALUES (1, union_value('phone', 15550100));";

#[tokio::test]
async fn actions_of_a_union_primary_key() {
    let conn = open(":memory:").await.unwrap();
    batch(&conn, SOCIALS).await;

    assert_eq!(
        error(&conn, "DELETE FROM socials WHERE name = 'carol'").await,
        "FOREIGN KEY constraint failed"
    );
    batch(&conn, "DELETE FROM socials WHERE name = 'alice'").await;
    assert_eq!(
        rows(
            &conn,
            "SELECT contact, union_tag(social), hex(social) FROM contact_socials ORDER BY contact"
        )
        .await,
        ["1|slack|0102115531", "2|phone|02020400ED4694"]
    );
    assert_eq!(
        rows(&conn, "SELECT union_tag(social) FROM avatars").await,
        ["slack"]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT id, union_tag(social) FROM drafts ORDER BY id"
        )
        .await,
        ["1|NULL", "2|slack"]
    );

    batch(
        &conn,
        "UPDATE socials SET id = union_value('telegram', struct_pack(8, 'bob')) WHERE name = 'bob'",
    )
    .await;
    assert_eq!(
        rows(
            &conn,
            "SELECT contact, hex(social), social.telegram.name FROM contact_socials ORDER BY contact"
        )
        .await,
        [
            "1|00021A03011308626F62|bob",
            "2|02020400ED4694|NULL"
        ]
    );
    assert_eq!(
        rows(&conn, "SELECT hex(social) FROM avatars").await,
        ["00021A03011308626F62"]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT id, union_tag(social) FROM drafts ORDER BY id"
        )
        .await,
        ["1|NULL", "2|NULL"]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT count(*) FROM contact_socials c JOIN socials s ON s.id = c.social"
        )
        .await,
        ["2"]
    );
    assert_consistent(&conn).await;
}

/// A key of a union and a date or a timestamp. The date and the timestamp
/// have an ENCODE, and the union has none: the action gets the stored value
/// of each.
#[tokio::test]
async fn composite_key_of_a_union_and_a_date() {
    let conn = open(":memory:").await.unwrap();
    batch(
        &conn,
        "PRAGMA foreign_keys = ON;
         CREATE TYPE message_id AS UNION(telegram BIGINT, slack TEXT);
         CREATE TABLE messages(
             mid message_id, day DATE, at TIMESTAMP, body TEXT,
             PRIMARY KEY (mid, day), UNIQUE (at, mid)) STRICT;
         CREATE TABLE reactions(
             id INTEGER PRIMARY KEY, mid message_id, day DATE,
             FOREIGN KEY (mid, day) REFERENCES messages(mid, day)
                 ON DELETE CASCADE ON UPDATE CASCADE) STRICT;
         CREATE TABLE reads(
             id INTEGER PRIMARY KEY, at TIMESTAMP, mid message_id,
             FOREIGN KEY (at, mid) REFERENCES messages(at, mid)
                 ON DELETE SET NULL ON UPDATE CASCADE) STRICT;
         INSERT INTO messages VALUES (union_value('telegram', 1), '2026-12-18', '2026-12-18 09:00:00', 'a');
         INSERT INTO messages VALUES (union_value('telegram', 1), '2026-12-19', '2026-12-19 09:00:00', 'b');
         INSERT INTO messages VALUES (union_value('slack', 'm1'), '2026-12-19', '2026-12-19 10:00:00', 'c');
         INSERT INTO reactions VALUES (1, union_value('telegram', 1), '2026-12-18');
         INSERT INTO reactions VALUES (2, union_value('telegram', 1), '2026-12-19');
         INSERT INTO reactions VALUES (3, union_value('slack', 'm1'), '2026-12-19');
         INSERT INTO reads VALUES (1, '2026-12-18 09:00:00', union_value('telegram', 1));
         INSERT INTO reads VALUES (2, '2026-12-19 10:00:00', union_value('slack', 'm1'));",
    )
    .await;
    assert_eq!(
        error(
            &conn,
            "INSERT INTO reactions VALUES (9, union_value('telegram', 1), '2026-12-20')"
        )
        .await,
        "FOREIGN KEY constraint failed"
    );

    batch(
        &conn,
        "UPDATE messages SET mid = union_value('slack', 'm2'), day = '2027-01-01',
                             at = '2027-01-01 00:00:00'
         WHERE body = 'a'",
    )
    .await;
    const REACTIONS: &str =
        "SELECT id, union_tag(mid), hex(mid), CAST(day AS TEXT) FROM reactions ORDER BY id";
    const READS: &str =
        "SELECT id, CAST(at AS TEXT), union_tag(mid), hex(mid) FROM reads ORDER BY id";
    assert_eq!(
        rows(&conn, REACTIONS).await,
        [
            "1|slack|0102116D32|2027-01-01",
            "2|telegram|000209|2026-12-19",
            "3|slack|0102116D31|2026-12-19"
        ]
    );
    assert_eq!(
        rows(&conn, READS).await,
        [
            "1|2027-01-01 00:00:00|slack|0102116D32",
            "2|2026-12-19 10:00:00|slack|0102116D31"
        ]
    );
    // The stored values of the child keys are those of the parent keys.
    assert_eq!(
        rows(
            &conn,
            "SELECT count(*) FROM reactions r JOIN messages m ON m.mid = r.mid AND m.day = r.day"
        )
        .await,
        ["3"]
    );

    batch(&conn, "DELETE FROM messages WHERE body IN ('a', 'c')").await;
    assert_eq!(
        rows(&conn, REACTIONS).await,
        ["2|telegram|000209|2026-12-19"]
    );
    assert_eq!(rows(&conn, READS).await, ["1|NULL|NULL|", "2|NULL|NULL|"]);
    assert_consistent(&conn).await;
}
