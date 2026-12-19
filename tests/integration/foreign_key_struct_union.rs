//! Foreign keys whose parent key is a column of a STRUCT or UNION type, with
//! a dialect that has custom types. The ON DELETE and ON UPDATE actions get
//! the stored key value as a parameter, and compare and store its bytes.

use super::alter_type_add_variant::{error_of, memory_conn, rows, run};
use std::sync::Arc;
use turso_core::Connection;

const FAILED: &str = "FOREIGN KEY constraint failed";

/// A union with a struct variant and two scalar variants.
const SOCIAL: &[&str] = &[
    "PRAGMA foreign_keys = ON",
    "CREATE TYPE tg AS STRUCT(chat_id BIGINT, name TEXT)",
    "CREATE TYPE social AS UNION(telegram tg, slack TEXT, n BIGINT)",
    "CREATE TABLE parent(id social PRIMARY KEY, name TEXT) STRICT",
    "INSERT INTO parent VALUES (union_value('telegram', struct_pack(7, 'a')), 'tg')",
    "INSERT INTO parent VALUES (union_value('slack', 'U1'), 'slack')",
    "INSERT INTO parent VALUES (union_value('n', 5), 'n')",
];

/// One child row of each parent row, one more of the slack row, and one
/// without a parent.
const CHILDREN: &[&str] = &[
    "INSERT INTO child VALUES (1, union_value('telegram', struct_pack(7, 'a')))",
    "INSERT INTO child VALUES (2, union_value('slack', 'U1'))",
    "INSERT INTO child VALUES (3, union_value('n', 5))",
    "INSERT INTO child VALUES (4, NULL)",
    "INSERT INTO child VALUES (5, union_value('slack', 'U1'))",
];

const ROWS_OF_CHILD: &str = "SELECT k, union_tag(p), hex(p) FROM child ORDER BY k";

/// The child rows whose key is not the stored key of a parent row, byte for
/// byte.
const ORPHANS: &str = "SELECT k FROM child WHERE p IS NOT NULL \
                       AND hex(p) NOT IN (SELECT hex(id) FROM parent) ORDER BY k";

fn social_conn(child: &str) -> Arc<Connection> {
    let conn = memory_conn();
    run(&conn, SOCIAL);
    run(&conn, &[child]);
    run(&conn, CHILDREN);
    conn
}

fn assert_consistent(conn: &Arc<Connection>) {
    assert_eq!(rows(conn, "PRAGMA foreign_key_check"), [""; 0]);
    assert_eq!(rows(conn, "PRAGMA integrity_check"), ["ok"]);
}

#[test]
fn delete_cascades_from_a_union_key_with_a_struct_or_a_scalar_payload() {
    let conn = social_conn(
        "CREATE TABLE child(k INTEGER PRIMARY KEY, \
         p social REFERENCES parent(id) ON DELETE CASCADE) STRICT",
    );
    assert_eq!(
        error_of(
            &conn,
            "INSERT INTO child VALUES (9, union_value('slack', 'U2'))"
        ),
        FAILED
    );

    run(&conn, &["DELETE FROM parent WHERE name = 'slack'"]);
    assert_eq!(
        rows(&conn, ROWS_OF_CHILD),
        ["1|telegram|00021603010F0761", "3|n|02020105", "4|NULL|"]
    );
    run(&conn, &["DELETE FROM parent WHERE name = 'tg'"]);
    assert_eq!(rows(&conn, ROWS_OF_CHILD), ["3|n|02020105", "4|NULL|"]);
    run(&conn, &["DELETE FROM parent"]);
    assert_eq!(rows(&conn, ROWS_OF_CHILD), ["4|NULL|"]);
    assert_consistent(&conn);
}

#[test]
fn delete_sets_null_and_sets_the_default_of_a_union_key() {
    let conn = social_conn(
        "CREATE TABLE child(k INTEGER PRIMARY KEY, \
         p social REFERENCES parent(id) ON DELETE SET NULL) STRICT",
    );
    run(
        &conn,
        &[
            "CREATE TABLE fallback(k INTEGER PRIMARY KEY, \
             p social DEFAULT (union_value('n', 5)) \
             REFERENCES parent(id) ON DELETE SET DEFAULT) STRICT",
            "INSERT INTO fallback VALUES (1, union_value('telegram', struct_pack(7, 'a')))",
            "INSERT INTO fallback VALUES (2, union_value('slack', 'U1'))",
            "DELETE FROM parent WHERE name IN ('tg', 'slack')",
        ],
    );
    assert_eq!(
        rows(&conn, ROWS_OF_CHILD),
        ["1|NULL|", "2|NULL|", "3|n|02020105", "4|NULL|", "5|NULL|"]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT k, union_tag(p), hex(p) FROM fallback ORDER BY k"
        ),
        ["1|n|02020105", "2|n|02020105"]
    );
    // The default has no parent row after this, as in SQLite.
    assert_eq!(
        error_of(&conn, "DELETE FROM parent WHERE name = 'n'"),
        FAILED
    );
    assert_consistent(&conn);
}

#[test]
fn restrict_and_no_action_refuse_to_orphan_a_union_key() {
    for action in ["RESTRICT", "NO ACTION"] {
        let conn = social_conn(&format!(
            "CREATE TABLE child(k INTEGER PRIMARY KEY, p social \
             REFERENCES parent(id) ON DELETE {action} ON UPDATE {action}) STRICT"
        ));
        let before = rows(&conn, "SELECT hex(id), name FROM parent ORDER BY name");
        for sql in [
            "DELETE FROM parent WHERE name = 'tg'",
            "DELETE FROM parent WHERE name = 'slack'",
            "UPDATE parent SET id = union_value('n', 6) WHERE name = 'n'",
            "UPDATE parent SET id = union_value('slack', 'U2') WHERE name = 'tg'",
        ] {
            assert_eq!(error_of(&conn, sql), FAILED, "{action}: {sql}");
        }
        assert_eq!(
            rows(&conn, "SELECT hex(id), name FROM parent ORDER BY name"),
            before
        );

        // A key that no child row has is free to go and to change.
        run(
            &conn,
            &[
                "DELETE FROM child WHERE k = 3",
                "UPDATE parent SET id = union_value('n', 6) WHERE name = 'n'",
                "DELETE FROM parent WHERE name = 'n'",
            ],
        );
        assert_consistent(&conn);
    }
}

#[test]
fn update_cascades_the_bytes_of_the_new_union_key() {
    let conn = social_conn(
        "CREATE TABLE child(k INTEGER PRIMARY KEY, \
         p social REFERENCES parent(id) ON UPDATE CASCADE) STRICT",
    );
    run(
        &conn,
        &[
            // To another struct payload, to another variant, and from a
            // scalar to the struct variant.
            "UPDATE parent SET id = union_value('telegram', struct_pack(8, 'bb')) \
             WHERE name = 'tg'",
            "UPDATE parent SET id = union_value('n', 77) WHERE name = 'slack'",
            "UPDATE parent SET id = union_value('telegram', struct_pack(9, 'c')) \
             WHERE name = 'n'",
        ],
    );
    assert_eq!(
        rows(&conn, "SELECT name, hex(id) FROM parent ORDER BY name"),
        [
            "n|00021603010F0963",
            "slack|0202014D",
            "tg|000218030111086262"
        ]
    );
    assert_eq!(
        rows(&conn, ROWS_OF_CHILD),
        [
            "1|telegram|000218030111086262",
            "2|n|0202014D",
            "3|telegram|00021603010F0963",
            "4|NULL|",
            "5|n|0202014D"
        ]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT k, p.telegram.chat_id, p.telegram.name, p.n FROM child ORDER BY k"
        ),
        [
            "1|8|bb|NULL",
            "2|NULL|NULL|77",
            "3|9|c|NULL",
            "4|NULL|NULL|NULL",
            "5|NULL|NULL|77"
        ]
    );
    assert_eq!(rows(&conn, ORPHANS), [""; 0]);
    assert_eq!(
        rows(
            &conn,
            "SELECT c.k, q.name FROM child c JOIN parent q ON q.id = c.p ORDER BY c.k"
        ),
        ["1|tg", "2|slack", "3|n", "5|slack"]
    );
    assert_consistent(&conn);
}

#[test]
fn update_sets_null_and_sets_the_default_of_a_union_key() {
    let conn = social_conn(
        "CREATE TABLE child(k INTEGER PRIMARY KEY, \
         p social REFERENCES parent(id) ON UPDATE SET NULL) STRICT",
    );
    run(
        &conn,
        &[
            "CREATE TABLE fallback(k INTEGER PRIMARY KEY, \
             p social DEFAULT (union_value('n', 5)) \
             REFERENCES parent(id) ON UPDATE SET DEFAULT) STRICT",
            "INSERT INTO fallback VALUES (1, union_value('slack', 'U1'))",
            "UPDATE parent SET id = union_value('slack', 'U2') WHERE name = 'slack'",
        ],
    );
    assert_eq!(
        rows(&conn, ROWS_OF_CHILD),
        [
            "1|telegram|00021603010F0761",
            "2|NULL|",
            "3|n|02020105",
            "4|NULL|",
            "5|NULL|"
        ]
    );
    assert_eq!(
        rows(&conn, "SELECT k, union_tag(p), hex(p) FROM fallback"),
        ["1|n|02020105"]
    );
    assert_consistent(&conn);
}

#[test]
fn actions_of_a_struct_key() {
    let conn = memory_conn();
    run(
        &conn,
        &[
            "PRAGMA foreign_keys = ON",
            "CREATE TYPE point AS STRUCT(x INT, y TEXT)",
            "CREATE TABLE parent(id point PRIMARY KEY, name TEXT) STRICT",
            "CREATE TABLE cascades(k INTEGER PRIMARY KEY, p point \
             REFERENCES parent(id) ON DELETE CASCADE ON UPDATE CASCADE) STRICT",
            "CREATE TABLE nulls(k INTEGER PRIMARY KEY, p point \
             REFERENCES parent(id) ON DELETE SET NULL ON UPDATE SET NULL) STRICT",
            "CREATE TABLE defaults(k INTEGER PRIMARY KEY, \
             p point DEFAULT (struct_pack(0, 'none')) \
             REFERENCES parent(id) ON DELETE SET DEFAULT ON UPDATE SET DEFAULT) STRICT",
            "INSERT INTO parent VALUES (struct_pack(0, 'none'), 'default')",
            "INSERT INTO parent VALUES (struct_pack(1, 'a'), 'a')",
            "INSERT INTO parent VALUES (struct_pack(2, 'b'), 'b')",
        ],
    );
    for table in ["cascades", "nulls", "defaults"] {
        run(
            &conn,
            &[
                &format!("INSERT INTO {table} VALUES (1, struct_pack(1, 'a'))"),
                &format!("INSERT INTO {table} VALUES (2, struct_pack(2, 'b'))"),
            ],
        );
    }
    let of = |table: &str| rows(&conn, &format!("SELECT k, hex(p), p.x, p.y FROM {table}"));

    run(
        &conn,
        &["UPDATE parent SET id = struct_pack(3, 'c') WHERE name = 'a'"],
    );
    assert_eq!(of("cascades"), ["1|03010F0363|3|c", "2|03010F0262|2|b"]);
    assert_eq!(of("nulls"), ["1||NULL|NULL", "2|03010F0262|2|b"]);
    assert_eq!(
        of("defaults"),
        ["1|0308156E6F6E65|0|none", "2|03010F0262|2|b"]
    );

    run(&conn, &["DELETE FROM parent WHERE name = 'b'"]);
    assert_eq!(of("cascades"), ["1|03010F0363|3|c"]);
    assert_eq!(of("nulls"), ["1||NULL|NULL", "2||NULL|NULL"]);
    assert_eq!(
        of("defaults"),
        ["1|0308156E6F6E65|0|none", "2|0308156E6F6E65|0|none"]
    );

    for action in ["RESTRICT", "NO ACTION"] {
        run(
            &conn,
            &[
                &format!(
                    "CREATE TABLE refuses(k INTEGER PRIMARY KEY, p point \
                     REFERENCES parent(id) ON DELETE {action} ON UPDATE {action}) STRICT"
                ),
                "INSERT INTO refuses VALUES (1, struct_pack(3, 'c'))",
            ],
        );
        assert_eq!(
            error_of(&conn, "DELETE FROM parent WHERE name = 'a'"),
            FAILED
        );
        assert_eq!(
            error_of(
                &conn,
                "UPDATE parent SET id = struct_pack(4, 'd') WHERE name = 'a'"
            ),
            FAILED
        );
        run(&conn, &["DROP TABLE refuses"]);
    }
    assert_consistent(&conn);
}

/// A struct that is a key takes no field: a value that was stored without
/// the field would not be equal to the same value with it. Its fields still
/// take another name, which changes no stored value.
#[test]
fn a_struct_that_is_a_parent_key_takes_no_field() {
    let conn = memory_conn();
    run(
        &conn,
        &[
            "PRAGMA foreign_keys = ON",
            "CREATE TYPE point AS STRUCT(x INT, y TEXT)",
            "CREATE TABLE parent(id point PRIMARY KEY) STRICT",
            "CREATE TABLE child(k INTEGER PRIMARY KEY, \
             p point REFERENCES parent(id) ON DELETE CASCADE ON UPDATE CASCADE) STRICT",
            "INSERT INTO parent VALUES (struct_pack(1, 'a'))",
            "INSERT INTO child VALUES (1, struct_pack(1, 'a'))",
        ],
    );
    assert_eq!(
        error_of(&conn, "ALTER TYPE point ADD FIELD z INT"),
        "cannot add a field to type point: key column id of table parent \
         compares whole values of the type, and a value that was stored without the field \
         is not equal to the same value with the field"
    );
    assert!(error_of(&conn, "ALTER TYPE point DROP FIELD y").contains("key column id"));

    run(
        &conn,
        &[
            "ALTER TYPE point RENAME FIELD y TO label",
            "UPDATE parent SET id = struct_pack(2, 'b')",
        ],
    );
    assert_eq!(
        rows(&conn, "SELECT k, hex(p), p.x, p.label FROM child"),
        ["1|03010F0262|2|b"]
    );
    run(&conn, &["DELETE FROM parent"]);
    assert_eq!(rows(&conn, "SELECT count(*) FROM child"), ["0"]);
    assert_consistent(&conn);
}

#[test]
fn a_variant_that_was_added_is_a_key() {
    let conn = social_conn(
        "CREATE TABLE child(k INTEGER PRIMARY KEY, \
         p social REFERENCES parent(id) ON DELETE CASCADE ON UPDATE CASCADE) STRICT",
    );
    run(
        &conn,
        &[
            "CREATE TYPE google AS STRUCT(account TEXT, resource TEXT)",
            "ALTER TYPE social ADD VARIANT google google",
            "INSERT INTO parent VALUES (union_value('google', struct_pack('me', 'c1')), 'g')",
            "INSERT INTO child VALUES (6, union_value('google', struct_pack('me', 'c1')))",
            // A key of an old variant changes to the new variant and back.
            "UPDATE parent SET id = union_value('google', struct_pack('me', 'c2')) \
             WHERE name = 'slack'",
            "UPDATE parent SET id = union_value('slack', 'U9') WHERE name = 'g'",
        ],
    );
    assert_eq!(
        rows(&conn, ROWS_OF_CHILD),
        [
            "1|telegram|00021603010F0761",
            "2|google|03021A0311116D656332",
            "3|n|02020105",
            "4|NULL|",
            "5|google|03021A0311116D656332",
            "6|slack|0102115539"
        ]
    );
    assert_eq!(rows(&conn, ORPHANS), [""; 0]);
    run(&conn, &["DELETE FROM parent WHERE name = 'slack'"]);
    assert_eq!(
        rows(&conn, ROWS_OF_CHILD),
        [
            "1|telegram|00021603010F0761",
            "3|n|02020105",
            "4|NULL|",
            "6|slack|0102115539"
        ]
    );
    assert_consistent(&conn);
}

#[test]
fn composite_key_of_a_union_and_an_integer() {
    let conn = memory_conn();
    run(&conn, &SOCIAL[..3]);
    run(
        &conn,
        &[
            "CREATE TABLE parent(a social, b INTEGER, name TEXT, PRIMARY KEY (a, b)) STRICT",
            "CREATE TABLE child(k INTEGER PRIMARY KEY, a social, b INTEGER, \
             FOREIGN KEY (a, b) REFERENCES parent(a, b) \
             ON DELETE CASCADE ON UPDATE CASCADE) STRICT",
            "CREATE TABLE nulls(k INTEGER PRIMARY KEY, a social, b INTEGER, \
             FOREIGN KEY (a, b) REFERENCES parent(a, b) \
             ON DELETE SET NULL ON UPDATE SET NULL) STRICT",
            "INSERT INTO parent VALUES (union_value('n', 1), 1, 'x')",
            "INSERT INTO parent VALUES (union_value('n', 1), 2, 'y')",
            "INSERT INTO parent VALUES (union_value('telegram', struct_pack(7, 'a')), 1, 'z')",
        ],
    );
    for table in ["child", "nulls"] {
        run(
            &conn,
            &[
                &format!("INSERT INTO {table} VALUES (1, union_value('n', 1), 1)"),
                &format!("INSERT INTO {table} VALUES (2, union_value('n', 1), 2)"),
                &format!(
                    "INSERT INTO {table} VALUES \
                     (3, union_value('telegram', struct_pack(7, 'a')), 1)"
                ),
                &format!("INSERT INTO {table} VALUES (4, union_value('n', 1), NULL)"),
            ],
        );
    }
    assert_eq!(
        error_of(
            &conn,
            "INSERT INTO child VALUES (9, union_value('n', 1), 3)"
        ),
        FAILED
    );
    let of = |table: &str| {
        rows(
            &conn,
            &format!("SELECT k, hex(a), b FROM {table} ORDER BY k"),
        )
    };

    run(
        &conn,
        &["UPDATE parent SET a = union_value('slack', 's'), b = 7 WHERE name = 'x'"],
    );
    assert_eq!(
        of("child"),
        [
            "1|01020F73|7",
            "2|020209|2",
            "3|00021603010F0761|1",
            "4|020209|NULL"
        ]
    );
    assert_eq!(
        of("nulls"),
        [
            "1||NULL",
            "2|020209|2",
            "3|00021603010F0761|1",
            "4|020209|NULL"
        ]
    );

    run(&conn, &["DELETE FROM parent WHERE name IN ('y', 'z')"]);
    assert_eq!(of("child"), ["1|01020F73|7", "4|020209|NULL"]);
    assert_eq!(
        of("nulls"),
        ["1||NULL", "2||NULL", "3||NULL", "4|020209|NULL"]
    );
    assert_consistent(&conn);
}

#[test]
fn cascade_goes_through_several_levels_of_union_keys() {
    let conn = memory_conn();
    run(&conn, &SOCIAL[..3]);
    run(
        &conn,
        &[
            "CREATE TABLE top(id social PRIMARY KEY) STRICT",
            "CREATE TABLE middle(id social PRIMARY KEY, \
             top social REFERENCES top(id) ON DELETE CASCADE ON UPDATE CASCADE) STRICT",
            "CREATE TABLE bottom(k INTEGER PRIMARY KEY, \
             middle social REFERENCES middle(id) ON DELETE CASCADE ON UPDATE CASCADE) STRICT",
            "INSERT INTO top VALUES (union_value('n', 1))",
            "INSERT INTO top VALUES (union_value('n', 2))",
            "INSERT INTO middle VALUES (union_value('slack', 'm1'), union_value('n', 1))",
            "INSERT INTO middle VALUES (union_value('slack', 'm2'), union_value('n', 1))",
            "INSERT INTO middle VALUES (union_value('slack', 'm3'), union_value('n', 2))",
            "INSERT INTO bottom VALUES (1, union_value('slack', 'm1'))",
            "INSERT INTO bottom VALUES (2, union_value('slack', 'm2'))",
            "INSERT INTO bottom VALUES (3, union_value('slack', 'm3'))",
            "UPDATE top SET id = union_value('telegram', struct_pack(1, 't')) WHERE id.n = 1",
        ],
    );
    assert_eq!(
        rows(&conn, "SELECT hex(id), hex(top) FROM middle ORDER BY 1"),
        [
            "0102116D31|00021403090F74",
            "0102116D32|00021403090F74",
            "0102116D33|02020102"
        ]
    );
    run(&conn, &["DELETE FROM top WHERE union_tag(id) = 'telegram'"]);
    assert_eq!(
        rows(&conn, "SELECT hex(id), hex(top) FROM middle"),
        ["0102116D33|02020102"]
    );
    assert_eq!(
        rows(&conn, "SELECT k, hex(middle) FROM bottom"),
        ["3|0102116D33"]
    );
    assert_consistent(&conn);
}

#[test]
fn a_table_references_its_own_union_key() {
    let conn = memory_conn();
    run(&conn, &SOCIAL[..3]);
    run(
        &conn,
        &[
            "CREATE TABLE node(id social PRIMARY KEY, \
             up social REFERENCES node(id) ON DELETE CASCADE ON UPDATE CASCADE) STRICT",
            "INSERT INTO node VALUES (union_value('n', 1), NULL)",
            "INSERT INTO node VALUES (union_value('n', 2), union_value('n', 1))",
            "INSERT INTO node VALUES (union_value('n', 3), union_value('n', 2))",
            "INSERT INTO node VALUES (union_value('n', 4), union_value('n', 4))",
            "UPDATE node SET id = union_value('n', 40) WHERE id.n = 4",
            "UPDATE node SET id = union_value('slack', 'root') WHERE id.n = 1",
        ],
    );
    const NODES: &str = "SELECT hex(id), hex(up) FROM node ORDER BY 1";
    assert_eq!(
        rows(&conn, NODES),
        [
            "010215726F6F74|",
            "02020102|010215726F6F74",
            "02020103|02020102",
            "02020128|02020128"
        ]
    );
    run(&conn, &["DELETE FROM node WHERE union_tag(id) = 'slack'"]);
    assert_eq!(rows(&conn, NODES), ["02020128|02020128"]);
    run(&conn, &["DELETE FROM node"]);
    assert_eq!(rows(&conn, NODES), [""; 0]);
    assert_consistent(&conn);
}

#[test]
fn a_deferred_key_of_a_union_is_checked_at_commit() {
    let conn = social_conn(
        "CREATE TABLE child(k INTEGER PRIMARY KEY, p social \
         REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED) STRICT",
    );
    run(
        &conn,
        &[
            "CREATE TABLE cascades(k INTEGER PRIMARY KEY, p social REFERENCES parent(id) \
             ON DELETE CASCADE ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED) STRICT",
            "INSERT INTO cascades VALUES (1, union_value('slack', 'U1'))",
            "INSERT INTO cascades VALUES (2, union_value('n', 5))",
            // The child row comes before its parent row.
            "BEGIN",
            "INSERT INTO child VALUES (6, union_value('slack', 'later'))",
        ],
    );
    assert_eq!(error_of(&conn, "COMMIT"), FAILED);
    run(
        &conn,
        &[
            "INSERT INTO parent VALUES (union_value('slack', 'later'), 'later')",
            "COMMIT",
            // The parent row goes before its child rows.
            "BEGIN",
            "DELETE FROM parent WHERE name = 'slack'",
        ],
    );
    // The cascade ran with the delete, and the two rows of `child` wait.
    assert_eq!(
        rows(&conn, "SELECT k, hex(p) FROM cascades"),
        ["2|02020105"]
    );
    assert_eq!(error_of(&conn, "COMMIT"), FAILED);
    run(&conn, &["DELETE FROM child WHERE k IN (2, 5)", "COMMIT"]);

    run(
        &conn,
        &[
            "BEGIN",
            "UPDATE parent SET id = union_value('n', 6) WHERE name = 'n'",
        ],
    );
    assert_eq!(
        rows(&conn, "SELECT k, hex(p) FROM cascades"),
        ["2|02020106"]
    );
    assert_eq!(error_of(&conn, "COMMIT"), FAILED);
    run(
        &conn,
        &[
            "UPDATE child SET p = union_value('n', 6) WHERE k = 3",
            "COMMIT",
        ],
    );
    assert_eq!(
        rows(&conn, ROWS_OF_CHILD),
        [
            "1|telegram|00021603010F0761",
            "3|n|02020106",
            "4|NULL|",
            "6|slack|0102176C61746572"
        ]
    );
    assert_consistent(&conn);
}

/// The child key need not have the type of the parent key. An action
/// compares the stored bytes of both, and ON UPDATE CASCADE stores the bytes
/// of the new parent key in a child column of the same type or of a type
/// that is no STRUCT or UNION.
#[test]
fn a_child_key_of_another_type_gets_the_bytes_of_the_parent_key() {
    let conn = memory_conn();
    run(&conn, &SOCIAL[..3]);
    run(
        &conn,
        &[
            "CREATE TYPE wider AS UNION(telegram tg, slack TEXT, n BIGINT, r REAL)",
            "CREATE TABLE parent(id social PRIMARY KEY, name TEXT) STRICT",
            // The child key is the first column of an index.
            "CREATE TABLE indexed(p social REFERENCES parent(id) \
             ON DELETE CASCADE ON UPDATE CASCADE, k INT, PRIMARY KEY (p, k)) STRICT",
            "CREATE TABLE blobs(k INTEGER PRIMARY KEY, p BLOB REFERENCES parent(id) \
             ON DELETE CASCADE ON UPDATE CASCADE) STRICT",
            "CREATE TABLE wide(k INTEGER PRIMARY KEY, p wider REFERENCES parent(id) \
             ON DELETE SET NULL) STRICT",
            "INSERT INTO parent VALUES (union_value('slack', 'U1'), 'slack')",
            "INSERT INTO parent VALUES (union_value('n', 5), 'n')",
            "INSERT INTO indexed VALUES (union_value('slack', 'U1'), 1)",
            "INSERT INTO indexed VALUES (union_value('n', 5), 2)",
            "INSERT INTO indexed VALUES (union_value('n', 5), 3)",
            "INSERT INTO blobs VALUES (1, x'02020105')",
            "INSERT INTO wide VALUES (2, union_value('slack', 'U1'))",
        ],
    );
    assert_eq!(
        rows(&conn, "SELECT name, hex(id) FROM parent ORDER BY name"),
        ["n|02020105", "slack|0102115531"]
    );
    assert_eq!(
        error_of(&conn, "INSERT INTO blobs VALUES (2, x'020205')"),
        FAILED
    );
    assert_eq!(
        error_of(&conn, "INSERT INTO wide VALUES (3, union_value('r', 1.5))"),
        FAILED
    );

    run(
        &conn,
        &["UPDATE parent SET id = union_value('n', 6) WHERE name = 'n'"],
    );
    assert_eq!(
        rows(&conn, "SELECT k, hex(p) FROM indexed ORDER BY k"),
        ["1|0102115531", "2|02020106", "3|02020106"]
    );
    assert_eq!(rows(&conn, "SELECT k, hex(p) FROM blobs"), ["1|02020106"]);
    assert_eq!(
        rows(
            &conn,
            "SELECT k, union_tag(p), hex(p), p.n FROM wide ORDER BY k"
        ),
        ["2|slack|0102115531|NULL"]
    );

    run(
        &conn,
        &[
            "INSERT INTO wide VALUES (1, union_value('n', 6))",
            "DELETE FROM parent WHERE name = 'n'",
        ],
    );
    assert_eq!(
        rows(&conn, "SELECT k, hex(p) FROM indexed ORDER BY k"),
        ["1|0102115531"]
    );
    assert_eq!(rows(&conn, "SELECT count(*) FROM blobs"), ["0"]);
    assert_eq!(
        rows(&conn, "SELECT k, union_tag(p), hex(p) FROM wide ORDER BY k"),
        ["1|NULL|", "2|slack|0102115531"]
    );
    assert_consistent(&conn);
}

/// The parent key is a UNIQUE column, not the primary key.
#[test]
fn a_unique_union_column_is_a_parent_key() {
    let conn = memory_conn();
    run(&conn, &SOCIAL[..3]);
    run(
        &conn,
        &[
            "CREATE TABLE parent(k INTEGER PRIMARY KEY, id social UNIQUE) STRICT",
            "CREATE TABLE child(k INTEGER PRIMARY KEY, p social REFERENCES parent(id) \
             ON DELETE CASCADE ON UPDATE CASCADE) STRICT",
            "INSERT INTO parent VALUES (1, union_value('telegram', struct_pack(7, 'a')))",
            "INSERT INTO parent VALUES (2, union_value('slack', 'U1'))",
            "INSERT INTO child VALUES (1, union_value('telegram', struct_pack(7, 'a')))",
            "INSERT INTO child VALUES (2, union_value('slack', 'U1'))",
            "UPDATE parent SET id = union_value('n', 3) WHERE k = 1",
            "DELETE FROM parent WHERE k = 2",
        ],
    );
    assert_eq!(rows(&conn, ROWS_OF_CHILD), ["1|n|02020103"]);
    assert_consistent(&conn);
}

/// ON UPDATE CASCADE stores the bytes of the new parent key in the child
/// column. A child column of another STRUCT or UNION type could not read
/// them: a union with fewer variants has no variant for the tag. The update
/// of the parent key is refused, and each other statement works.
#[test]
fn update_does_not_cascade_to_a_child_key_of_another_struct_or_union_type() {
    for (child_type, type_name) in [
        (
            "CREATE TYPE narrow AS UNION(telegram tg, slack TEXT)",
            "narrow",
        ),
        (
            "CREATE TYPE wider AS UNION(telegram tg, slack TEXT, n BIGINT, r REAL)",
            "wider",
        ),
        ("CREATE TYPE pair AS STRUCT(a INT, b TEXT)", "pair"),
    ] {
        let conn = memory_conn();
        run(&conn, &SOCIAL[..3]);
        run(
            &conn,
            &[
                child_type,
                "CREATE TABLE parent(id social PRIMARY KEY, name TEXT) STRICT",
                &format!(
                    "CREATE TABLE child(k INTEGER PRIMARY KEY, p {type_name} \
                     REFERENCES parent(id) ON DELETE CASCADE ON UPDATE CASCADE) STRICT"
                ),
                "INSERT INTO parent VALUES (union_value('slack', 'U1'), 'one')",
                "INSERT INTO parent VALUES (union_value('slack', 'U2'), 'two')",
                "INSERT INTO child VALUES (1, x'0102115531')",
                // A change of another column of the parent row.
                "UPDATE parent SET name = 'uno' WHERE name = 'one'",
            ],
        );
        assert_eq!(
            error_of(
                &conn,
                "UPDATE parent SET id = union_value('n', 5) WHERE name = 'uno'"
            ),
            format!(
                "foreign key of table child cannot cascade an update of parent.id to column p: \
                 the column has type {type_name}, which does not read each value of type \
                 social. Give both columns the same type"
            )
        );
        assert_eq!(
            rows(&conn, "SELECT name, hex(id) FROM parent ORDER BY name"),
            ["two|0102115532", "uno|0102115531"]
        );
        assert_eq!(rows(&conn, "SELECT k, hex(p) FROM child"), ["1|0102115531"]);
        run(&conn, &["DELETE FROM parent WHERE name = 'uno'"]);
        assert_eq!(rows(&conn, "SELECT count(*) FROM child"), ["0"]);
        assert_consistent(&conn);
    }
}
