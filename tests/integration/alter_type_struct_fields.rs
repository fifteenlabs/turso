//! `ALTER TYPE ... ADD FIELD`, `DROP FIELD`, `RENAME FIELD` and `ALTER FIELD
//! ... TYPE` on a struct type, `struct_set()`, and the check of
//! `struct_pack()`, with a dialect that has custom types.

use super::alter_type_add_variant::{
    collect, connect, error_of, memory_conn, multiprocess_opts, next_row, open, open_with, rows,
    run, temp_db, try_rows, TYPES,
};
use std::sync::Arc;
use turso_core::Connection;

const POINT: &[&str] = &[
    "CREATE TYPE point AS STRUCT(x INT, y TEXT)",
    "CREATE TABLE t(id INTEGER PRIMARY KEY, p point) STRICT",
    "CREATE INDEX t_x ON t(struct_extract(p, 'x'))",
    "INSERT INTO t VALUES (1, struct_pack(1, 'a'))",
    "INSERT INTO t VALUES (2, struct_pack(2, 'b'))",
];

const TYPE_OF_POINT: &str = "SELECT sql FROM __turso_internal_types WHERE name = 'point'";

const BYTES_OF_T: &str = "SELECT id, hex(p) FROM t ORDER BY id";

fn point_conn() -> Arc<Connection> {
    let conn = memory_conn();
    run(&conn, POINT);
    conn
}

fn assert_error(conn: &Arc<Connection>, sql: &str, expected: &str) {
    let error = error_of(conn, sql);
    assert!(error.contains(expected), "{sql}: {error}");
}

#[test]
fn add_field_takes_the_next_position_and_keeps_the_stored_values() {
    let conn = point_conn();
    let before = rows(&conn, BYTES_OF_T);
    assert_eq!(before, ["1|03090F61", "2|03010F0262"]);
    run(&conn, &["ALTER TYPE point ADD FIELD z REAL"]);
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, y TEXT, z REAL)"]
    );
    // No stored value changed, and a value without the field reads NULL.
    assert_eq!(rows(&conn, BYTES_OF_T), before);
    assert_eq!(
        rows(&conn, "SELECT id, p.x, p.y, p.z FROM t ORDER BY id"),
        ["1|1|a|NULL", "2|2|b|NULL"]
    );
    assert_eq!(
        rows(&conn, "SELECT struct_extract(p, 'z') IS NULL FROM t"),
        ["1", "1"]
    );
    run(
        &conn,
        &[
            "INSERT INTO t VALUES (3, struct_pack(3, 'c', 1.5))",
            // A statement that was written before the field still works.
            "INSERT INTO t VALUES (4, struct_pack(4, 'd'))",
            "UPDATE t SET p = struct_set(p, 'z', 2.5) WHERE id = 1",
        ],
    );
    assert_eq!(
        rows(&conn, "SELECT id, p.x, p.y, p.z FROM t ORDER BY id"),
        ["1|1|a|2.5", "2|2|b|NULL", "3|3|c|1.5", "4|4|d|NULL"]
    );
    // The index on a field is still used and still right.
    assert_eq!(
        rows(&conn, "SELECT id FROM t WHERE struct_extract(p, 'x') = 3"),
        ["3"]
    );
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);

    run(&conn, &["ALTER TYPE point ADD FIELD IF NOT EXISTS z TEXT"]);
    run(&conn, &["ALTER TYPE point ADD FIELD IF NOT EXISTS w TEXT"]);
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, y TEXT, z REAL, w TEXT)"]
    );
    assert_eq!(
        rows(&conn, "SELECT count(*) FROM __turso_internal_types"),
        ["1"]
    );
}

#[test]
fn add_field_refuses_what_it_cannot_add() {
    let conn = point_conn();
    run(
        &conn,
        &[
            "CREATE TYPE color AS ENUM('red')",
            "CREATE TYPE u AS UNION(a INT, pt point)",
            "CREATE DOMAIN d AS INT",
            "CREATE TYPE outer_t AS STRUCT(inner_p point, n INT)",
        ],
    );
    for (sql, expected) in [
        (
            "ALTER TYPE point ADD FIELD x INT",
            "field x of type point already exists",
        ),
        ("ALTER TYPE point ADD FIELD X INT", "already exists"),
        ("ALTER TYPE nosuch ADD FIELD z INT", "no such type: nosuch"),
        (
            "ALTER TYPE color ADD FIELD z INT",
            "it is an enum, not a struct",
        ),
        (
            "ALTER TYPE u ADD FIELD z INT",
            "it is a union, not a struct",
        ),
        (
            "ALTER TYPE d ADD FIELD z INT",
            "it is a domain, not a struct",
        ),
        (
            "ALTER TYPE point ADD FIELD z nosuch",
            "unknown datatype for field z of type point: \"nosuch\"",
        ),
        (
            "ALTER TYPE point ADD FIELD z point",
            "cannot hold a value of type point itself",
        ),
        (
            "ALTER TYPE point ADD FIELD z outer_t",
            "cannot hold a value of type point itself",
        ),
        (
            "ALTER TYPE point ADD FIELD z u",
            "cannot hold a value of type point itself",
        ),
        ("ALTER TYPE point ADD FIELD z INT[]", "cannot be an array"),
        (
            "ALTER TYPE point ADD FIELD z VARCHAR(10)",
            "cannot have parameters",
        ),
        (
            "ALTER TYPE point ADD FIELD \"key\" INT",
            "the name is a keyword or needs quotes",
        ),
        (
            "ALTER TYPE point ADD FIELD \"two words\" INT",
            "the name is a keyword or needs quotes",
        ),
        (
            "ALTER TYPE point ADD FIELD \"\" INT",
            "the name is a keyword or needs quotes",
        ),
        // A position, a default and a constraint are refused by name.
        (
            "ALTER TYPE point ADD FIELD z INT FIRST",
            "FIRST, BEFORE and AFTER are not supported",
        ),
        (
            "ALTER TYPE point ADD FIELD z INT AFTER x",
            "FIRST, BEFORE and AFTER are not supported",
        ),
        (
            "ALTER TYPE point ADD FIELD z INT BEFORE x",
            "FIRST, BEFORE and AFTER are not supported",
        ),
        (
            "ALTER TYPE point ADD FIELD z INT DEFAULT 0",
            "cannot have a DEFAULT",
        ),
        (
            "ALTER TYPE point ADD FIELD z INT NOT NULL",
            "cannot have NOT NULL or NULL",
        ),
        (
            "ALTER TYPE point ADD FIELD z INT UNIQUE",
            "cannot have a constraint",
        ),
        (
            "ALTER TYPE point ADD FIELD z INT CHECK (z > 0)",
            "cannot have a constraint",
        ),
        (
            "ALTER TYPE point ADD FIELD z",
            "expected type after field name in ADD FIELD",
        ),
        ("ALTER TYPE point ADD FIELD z INT, w INT", "syntax error"),
        ("ALTER TYPE point ADD COLUMN z INT", "syntax error"),
    ] {
        assert_error(&conn, sql, expected);
    }
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT(x INT, y TEXT)"]
    );
}

/// The engine compares two values of a struct type by their bytes, and a
/// value that was stored before a field was added or dropped has other
/// bytes than the same value stored after. So the statements refuse a type
/// that a key compares whole values of.
#[test]
fn a_key_that_compares_whole_values_refuses_add_and_drop() {
    let key_schemas: &[(&[&str], &str)] = &[
        (
            &["CREATE TABLE k(p point PRIMARY KEY) STRICT"],
            "key column p of table k",
        ),
        (
            &["CREATE TABLE k(id INTEGER PRIMARY KEY, p point UNIQUE) STRICT"],
            "key column p of table k",
        ),
        (
            &["CREATE TABLE k(id INTEGER PRIMARY KEY, n INT, p point, UNIQUE(n, p)) STRICT"],
            "key column p of table k",
        ),
        (
            &["CREATE TABLE k(n INT, p point, PRIMARY KEY(n, p)) STRICT"],
            "key column p of table k",
        ),
        // The type is held by the type of the key column.
        (
            &[
                "CREATE TYPE u AS UNION(a INT, pt point)",
                "CREATE TABLE k(v u PRIMARY KEY) STRICT",
            ],
            "key column v of table k",
        ),
        (
            &[
                "CREATE TYPE outer_t AS STRUCT(n INT, inner_p point)",
                "CREATE TYPE u AS UNION(a INT, o outer_t)",
                "CREATE TABLE k(id INTEGER PRIMARY KEY, v u UNIQUE) STRICT",
            ],
            "key column v of table k",
        ),
        (
            &[
                "CREATE DOMAIN dp AS point",
                "CREATE TABLE k(id INTEGER PRIMARY KEY, v dp UNIQUE) STRICT",
            ],
            "key column v of table k",
        ),
        // An index whose key is an expression that gives a whole value.
        (
            &[
                "CREATE TYPE u AS UNION(a INT, pt point)",
                "CREATE TABLE k(id INTEGER PRIMARY KEY, v u) STRICT",
                "CREATE INDEX k_pt ON k(union_extract(v, 'pt'))",
            ],
            "index k_pt on table k",
        ),
        (
            &[
                "CREATE TYPE outer_t AS STRUCT(n INT, inner_p point)",
                "CREATE TABLE k(id INTEGER PRIMARY KEY, o outer_t) STRICT",
                "CREATE INDEX k_inner ON k(struct_extract(o, 'inner_p'))",
            ],
            "index k_inner on table k",
        ),
        // A function of the whole value sees its bytes.
        (
            &[
                "CREATE TABLE k(id INTEGER PRIMARY KEY, p point) STRICT",
                "CREATE INDEX k_hex ON k(hex(p))",
            ],
            "index k_hex on table k",
        ),
        (
            &[
                "CREATE TABLE k(id INTEGER PRIMARY KEY, p point) STRICT",
                "CREATE INDEX k_set ON k(struct_set(p, 'x', 0))",
            ],
            "index k_set on table k",
        ),
        // The WHERE clause of a partial index.
        (
            &[
                "CREATE TABLE k(id INTEGER PRIMARY KEY, p point) STRICT",
                "CREATE INDEX k_part ON k(id) WHERE p = x'00'",
            ],
            "index k_part on table k",
        ),
    ];
    for (schema, key) in key_schemas {
        let conn = point_conn();
        for sql in *schema {
            run(&conn, &[sql]);
        }
        let error = error_of(&conn, "ALTER TYPE point ADD FIELD z INT");
        assert!(
            error.contains(key) && error.contains("compares whole values of the type"),
            "{schema:?}: {error}"
        );
        let error = error_of(&conn, "ALTER TYPE point DROP FIELD y");
        assert!(
            error.contains(key) && error.contains("compares whole values of the type"),
            "{schema:?}: {error}"
        );
        // RENAME FIELD and ALTER FIELD TYPE change no bytes of a value.
        run(&conn, &["ALTER TYPE point RENAME FIELD y TO label"]);
        run(&conn, &["ALTER TYPE point ALTER FIELD x TYPE INTEGER"]);
    }

    // The engine has no index on a column of a struct or union type, and no
    // `.` in the key of an index. If it gets them, they are keys that
    // compare whole values, and they belong to the list above.
    let conn = point_conn();
    run(
        &conn,
        &[
            "CREATE TYPE outer_t AS STRUCT(n INT, inner_p point)",
            "CREATE TABLE k(id INTEGER PRIMARY KEY, n INT, p point, o outer_t) STRICT",
        ],
    );
    for (sql, expected) in [
        (
            "CREATE INDEX k_p ON k(p)",
            "cannot create index on STRUCT/UNION column 'p'",
        ),
        (
            "CREATE UNIQUE INDEX k_p ON k(n, p)",
            "cannot create index on STRUCT/UNION column 'p'",
        ),
        (
            "CREATE INDEX k_inner ON k(o.inner_p)",
            "the \".\" operator prohibited in index expressions",
        ),
    ] {
        assert_error(&conn, sql, expected);
    }
}

/// A key that takes a field out of the value is the same for each stored
/// form of the value, so it refuses nothing.
#[test]
fn a_key_on_a_field_of_the_value_allows_add_and_drop() {
    let conn = point_conn();
    run(
        &conn,
        &[
            "CREATE TYPE u AS UNION(a INT, pt point)",
            "CREATE TYPE other AS STRUCT(x INT, y TEXT)",
            "CREATE TABLE k(id INTEGER PRIMARY KEY, v u, o other UNIQUE, n INT, \
             g INT GENERATED ALWAYS AS (struct_extract(union_extract(v, 'pt'), 'x')) VIRTUAL) STRICT",
            "CREATE INDEX k_tag ON k(union_tag(v))",
            "CREATE INDEX k_x ON k(struct_extract(union_extract(v, 'pt'), 'x'))",
            "CREATE INDEX k_null ON k(n) WHERE v IS NOT NULL",
            "CREATE UNIQUE INDEX k_g ON k(g)",
            "ALTER TYPE point ADD FIELD z INT",
            "ALTER TYPE point DROP FIELD y",
        ],
    );
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, DROPPED, z INT)"]
    );
}

#[test]
fn drop_field_leaves_its_position_and_the_name_reads_nothing() {
    let conn = point_conn();
    run(&conn, &["ALTER TYPE point ADD FIELD z INT"]);
    run(
        &conn,
        &["INSERT INTO t VALUES (3, struct_pack(3, 'c', 30))"],
    );
    let before = rows(&conn, BYTES_OF_T);
    run(&conn, &["ALTER TYPE point DROP FIELD y"]);
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, DROPPED, z INT)"]
    );
    assert_eq!(rows(&conn, BYTES_OF_T), before);
    assert_eq!(
        rows(&conn, "SELECT id, p.x, p.z FROM t ORDER BY id"),
        ["1|1|NULL", "2|2|NULL", "3|3|30"]
    );
    assert_error(&conn, "SELECT p.y FROM t", "y");
    assert_error(
        &conn,
        "SELECT struct_extract(p, 'y') FROM t",
        "cannot resolve struct field 'y'",
    );
    assert_error(
        &conn,
        "SELECT struct_extract(p, '') FROM t",
        "cannot resolve struct field ''",
    );
    assert_error(
        &conn,
        "SELECT struct_extract(p, 'DROPPED') FROM t",
        "cannot resolve struct field",
    );
    assert_error(
        &conn,
        "UPDATE t SET p = struct_set(p, 'y', 'q')",
        "cannot resolve struct field 'y'",
    );

    // A field of the same name is a new field at a new position. It does
    // not read the bytes of the dropped field.
    run(&conn, &["ALTER TYPE point ADD FIELD y TEXT"]);
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, DROPPED, z INT, y TEXT)"]
    );
    assert_eq!(
        rows(&conn, "SELECT id, p.x, p.z, p.y FROM t ORDER BY id"),
        ["1|1|NULL|NULL", "2|2|NULL|NULL", "3|3|30|NULL"]
    );
    assert_eq!(rows(&conn, BYTES_OF_T), before);

    run(&conn, &["ALTER TYPE point DROP FIELD IF EXISTS nosuch"]);
    run(&conn, &["ALTER TYPE point DROP FIELD IF EXISTS y"]);
    run(&conn, &["ALTER TYPE point DROP FIELD IF EXISTS y"]);
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, DROPPED, z INT, DROPPED)"]
    );
    assert_error(
        &conn,
        "ALTER TYPE point DROP FIELD y",
        "no such field y in type point",
    );
    run(&conn, &["ALTER TYPE point DROP FIELD z"]);
    assert_error(
        &conn,
        "ALTER TYPE point DROP FIELD x",
        "it is the only field of the type",
    );
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
}

/// A writer of a type that has a dropped field gives each position, with
/// NULL at the position of the dropped field, or sets fields by their name.
#[test]
fn struct_pack_is_checked_against_the_type_of_the_column() {
    let conn = point_conn();
    run(
        &conn,
        &[
            "CREATE TYPE outer_t AS STRUCT(n INT, inner_p point)",
            "CREATE TYPE u AS UNION(a INT, pt point, o outer_t)",
            "CREATE TABLE w(id INTEGER PRIMARY KEY, p point, o outer_t, v u, ps point[]) STRICT",
        ],
    );
    // More values than the type has fields were never right.
    assert_error(
        &conn,
        "INSERT INTO t VALUES (9, struct_pack(1, 'a', 3))",
        "struct_pack() has 3 values, and type point has 2 fields",
    );
    run(
        &conn,
        &[
            "ALTER TYPE point ADD FIELD z INT",
            "ALTER TYPE point DROP FIELD y",
        ],
    );
    let dropped = "is at the position of a dropped field of type point";
    for (sql, expected) in [
        ("INSERT INTO t VALUES (9, struct_pack(1, 30))", dropped),
        ("INSERT INTO t VALUES (9, struct_pack(1, 'a', 30))", dropped),
        ("INSERT INTO t(id, p) VALUES (9, (struct_pack(1, 30)))", dropped),
        ("UPDATE t SET p = struct_pack(1, 30)", dropped),
        ("UPDATE t SET p = CASE WHEN id = 1 THEN p ELSE struct_pack(1, 30) END", dropped),
        ("UPDATE t SET p = coalesce(p, struct_pack(1, 30))", dropped),
        (
            "INSERT INTO t VALUES (1, struct_pack(1)) ON CONFLICT(id) DO UPDATE SET p = struct_pack(1, 30)",
            dropped,
        ),
        (
            "INSERT INTO t VALUES (9, struct_pack(1, NULL, 30, 4))",
            "struct_pack() has 4 values, and type point has 3 positions (1 of them of a dropped field)",
        ),
        // In a field of a struct, in a variant of a union, and in struct_set.
        ("INSERT INTO w(id, o) VALUES (1, struct_pack(1, struct_pack(1, 30)))", dropped),
        ("INSERT INTO w(id, v) VALUES (1, union_value('pt', struct_pack(1, 30)))", dropped),
        (
            "INSERT INTO w(id, v) VALUES (1, union_value('o', struct_pack(1, struct_pack(1, 30))))",
            dropped,
        ),
        ("UPDATE w SET o = struct_set(o, 'inner_p', struct_pack(1, 30))", dropped),
    ] {
        assert_error(&conn, sql, expected);
    }
    run(
        &conn,
        &[
            "INSERT INTO t VALUES (9, struct_pack(9, NULL, 90))",
            "INSERT INTO t VALUES (10, struct_pack(10))",
            "INSERT INTO t VALUES (11, struct_pack(11))",
            "UPDATE t SET p = struct_set(p, 'z', 110) WHERE id = 11",
            "INSERT INTO w(id, o) VALUES (1, struct_pack(1, struct_pack(1, NULL, 30)))",
            "INSERT INTO w(id, v) VALUES (2, union_value('pt', struct_pack(2, NULL, 30)))",
            "INSERT INTO w(id, v) VALUES (3, union_value('o', struct_pack(3, struct_pack(3, NULL, 30))))",
            // The value of an array column is an array, which the check
            // does not read.
            "INSERT INTO w(id, ps) VALUES (4, ARRAY[struct_pack(1, 2, 3, 4)])",
            // A value of another type inside a function is not a value of
            // the column.
            "INSERT INTO w(id, p) VALUES (5, struct_pack(length(hex(struct_pack(1, 2, 3, 4, 5)))))",
        ],
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT id, p.x, p.z FROM t WHERE id >= 9 ORDER BY id"
        ),
        ["9|9|90", "10|10|NULL", "11|11|110"]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT o.inner_p.z, v.pt.z, struct_extract(struct_extract(union_extract(v, 'o'), \
             'inner_p'), 'z') FROM w WHERE id <= 3 ORDER BY id"
        ),
        ["30|NULL|NULL", "NULL|30|NULL", "NULL|NULL|30"]
    );
}

/// An expression that the schema stores and that names the field does not
/// compile after the field has another name or none. The expressions of a
/// table are checked with the types of their parts.
#[test]
fn drop_and_rename_refuse_a_field_that_the_schema_names() {
    let dependents: &[(&str, &str)] = &[
        ("CREATE INDEX t_y ON t(struct_extract(p, 'y'))", "index t_y"),
        ("CREATE INDEX t_part ON t(id) WHERE p.y = 'a'", "index t_part"),
        ("CREATE INDEX t_part ON t(id) WHERE t.p.y = 'a'", "index t_part"),
        (
            "CREATE TABLE c(id INTEGER PRIMARY KEY, q point, CHECK (struct_extract(q, 'y') <> '')) STRICT",
            "c",
        ),
        (
            "CREATE TABLE c(id INTEGER PRIMARY KEY, q point, \
             g TEXT GENERATED ALWAYS AS (struct_extract(q, 'y')) VIRTUAL) STRICT",
            "c",
        ),
        (
            "CREATE TABLE c(id INTEGER PRIMARY KEY, q u, \
             g TEXT GENERATED ALWAYS AS (struct_extract(union_extract(q, 'pt'), 'y')) VIRTUAL) STRICT",
            "c",
        ),
        (
            "CREATE TABLE c(id INTEGER PRIMARY KEY, q outer_t, \
             CHECK (struct_extract(struct_extract(q, 'inner_p'), 'y') <> '')) STRICT",
            "c",
        ),
        (
            "CREATE TABLE c(id INTEGER PRIMARY KEY, q point, \
             CHECK (struct_extract(struct_set(q, 'y', 'v'), 'x') > 0)) STRICT",
            "c",
        ),
        ("CREATE VIEW v AS SELECT struct_extract(p, 'y') AS y FROM t", "view v"),
        ("CREATE VIEW v AS SELECT p.y FROM t", "view v"),
        ("CREATE VIEW v AS SELECT id FROM t AS a WHERE a.p.y = 'a'", "view v"),
        (
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             UPDATE t SET p = struct_set(p, 'y', 'z') WHERE id = new.id; END",
            "trigger tr",
        ),
    ];
    for (dependent, owner) in dependents {
        let conn = point_conn();
        run(
            &conn,
            &[
                "CREATE TYPE outer_t AS STRUCT(n INT, inner_p point)",
                "CREATE TYPE u AS UNION(a INT, pt point)",
                dependent,
            ],
        );
        for sql in [
            "ALTER TYPE point DROP FIELD y",
            "ALTER TYPE point RENAME FIELD y TO label",
        ] {
            let error = error_of(&conn, sql);
            assert!(
                error.contains("depends on it") && error.contains(owner),
                "{dependent}: {error}"
            );
        }
        // The other field has no dependent.
        run(&conn, &["ALTER TYPE point ADD FIELD z INT"]);
        if !dependent.contains("'x'") {
            run(&conn, &["ALTER TYPE point RENAME FIELD z TO zz"]);
            run(&conn, &["ALTER TYPE point DROP FIELD zz"]);
        }
        assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
    }
}

/// A field of the same name of another struct type is not the field: the
/// index, the CHECK and the generated column below stay right when `y` of
/// `point` goes away. A view and a trigger are checked by the name only, so
/// they refuse the change also when they name `y` of another type.
#[test]
fn a_field_of_the_same_name_of_another_type_is_no_dependent() {
    let conn = point_conn();
    run(
        &conn,
        &[
            "CREATE TYPE other AS STRUCT(x INT, y TEXT)",
            "CREATE TYPE u AS UNION(a INT, y other, pt point)",
            "CREATE TABLE c(id INTEGER PRIMARY KEY, p point, o other, v u, y TEXT, \
             g TEXT GENERATED ALWAYS AS (struct_extract(o, 'y')) VIRTUAL, \
             CHECK (struct_extract(o, 'y') <> ''), CHECK (c.y <> ''), \
             CHECK (struct_extract(union_extract(v, 'y'), 'y') <> '')) STRICT",
            "CREATE INDEX c_oy ON c(struct_extract(o, 'y'))",
            "CREATE INDEX c_vy ON c(struct_extract(union_extract(v, 'y'), 'x')) WHERE c.y = 'q'",
            "INSERT INTO c VALUES (1, struct_pack(1, 'a'), struct_pack(2, 'b'), \
             union_value('y', struct_pack(3, 'c')), 'q')",
            "CREATE VIEW names AS SELECT o.y FROM c",
        ],
    );
    for sql in [
        "ALTER TYPE point RENAME FIELD y TO label",
        "ALTER TYPE point DROP FIELD y",
    ] {
        assert_error(&conn, sql, "view names depends on it");
    }
    run(
        &conn,
        &[
            "DROP VIEW names",
            "ALTER TYPE point RENAME FIELD y TO label",
            "ALTER TYPE point DROP FIELD label",
        ],
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT p.x, o.y, g, struct_extract(union_extract(v, 'y'), 'y') FROM c"
        ),
        ["1|b|b|c"]
    );
    run(
        &conn,
        &["INSERT INTO c VALUES (2, struct_pack(1), struct_pack(2, 'b'), NULL, 'q')"],
    );
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
}

#[test]
fn rename_field_keeps_the_position_and_the_stored_values() {
    let conn = point_conn();
    let before = rows(&conn, BYTES_OF_T);
    let mut prepared = conn.prepare("SELECT id, p.y FROM t ORDER BY id").unwrap();
    assert_eq!(collect(&mut prepared).unwrap(), ["1|a", "2|b"]);
    prepared.reset().unwrap();
    run(&conn, &["ALTER TYPE point RENAME FIELD y TO label"]);
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, label TEXT)"]
    );
    assert_eq!(rows(&conn, BYTES_OF_T), before);
    assert_eq!(
        rows(
            &conn,
            "SELECT id, p.label, struct_extract(p, 'LABEL') FROM t ORDER BY id"
        ),
        ["1|a|a", "2|b|b"]
    );
    assert_error(&conn, "SELECT p.y FROM t", "y");
    // A statement that was compiled with the old name is compiled again,
    // and the name is gone.
    let error = collect(&mut prepared).unwrap_err().to_string();
    assert!(error.contains("y"), "{error}");

    for (sql, expected) in [
        (
            "ALTER TYPE point RENAME FIELD nosuch TO z",
            "no such field nosuch in type point",
        ),
        (
            "ALTER TYPE point RENAME FIELD label TO x",
            "field x of type point already exists",
        ),
        (
            "ALTER TYPE point RENAME FIELD label TO \"key\"",
            "the name is a keyword or needs quotes",
        ),
        (
            "ALTER TYPE point RENAME FIELD label TO \"a b\"",
            "the name is a keyword or needs quotes",
        ),
        (
            "ALTER TYPE point RENAME FIELD x TO xx",
            "index t_x depends on it",
        ),
        ("ALTER TYPE point RENAME FIELD label", "incomplete input"),
        (
            "ALTER TYPE nosuch RENAME FIELD a TO b",
            "no such type: nosuch",
        ),
    ] {
        assert_error(&conn, sql, expected);
    }
    // The case of a name can change, and a name can stay.
    run(
        &conn,
        &[
            "ALTER TYPE point RENAME FIELD label TO Label",
            "ALTER TYPE point RENAME FIELD Label TO Label",
        ],
    );
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, Label TEXT)"]
    );
}

/// CREATE TYPE takes a field whose name is a keyword. The stored statement
/// has the name in quotes, the field has the quotes in its name, and
/// `column.name` does not find it. RENAME FIELD gives it a plain name.
#[test]
fn rename_field_repairs_a_name_that_is_stored_with_quotes() {
    let conn = memory_conn();
    run(
        &conn,
        &[
            "CREATE TYPE kv AS STRUCT(\"key\" TEXT, value TEXT)",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, p kv) STRICT",
            "INSERT INTO t VALUES (1, struct_pack('k', 'v'))",
        ],
    );
    let stored = rows(
        &conn,
        "SELECT sql FROM __turso_internal_types WHERE name = 'kv'",
    );
    assert_eq!(
        stored,
        ["CREATE TYPE kv AS STRUCT(\"key\" TEXT, value TEXT)"]
    );
    assert!(try_rows(&conn, "SELECT p.\"key\" FROM t").is_err());
    run(&conn, &["ALTER TYPE kv RENAME FIELD \"key\" TO k"]);
    assert_eq!(
        rows(
            &conn,
            "SELECT sql FROM __turso_internal_types WHERE name = 'kv'"
        ),
        ["CREATE TYPE kv AS STRUCT (k TEXT, value TEXT)"]
    );
    assert_eq!(rows(&conn, "SELECT p.k, p.value FROM t"), ["k|v"]);
    // The other statements find such a field by its name without quotes.
    run(
        &conn,
        &[
            "CREATE TYPE kw AS STRUCT(\"key\" TEXT, \"order\" INT, plain INT)",
            "ALTER TYPE kw ALTER FIELD \"order\" TYPE INTEGER",
            "ALTER TYPE kw DROP FIELD \"key\"",
        ],
    );
    assert_error(
        &conn,
        "ALTER TYPE kw ADD FIELD \"order\" INT",
        "already exists",
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT sql FROM __turso_internal_types WHERE name = 'kw'"
        ),
        ["CREATE TYPE kw AS STRUCT (DROPPED, \"order\" INTEGER, plain INT)"]
    );
}

/// The engine stores and reads the value of a field as it is: the type of a
/// field changes no value. So a field can get a type that stores the same
/// kind of value, and no other.
#[test]
fn alter_field_type_changes_the_type_within_one_kind_of_value() {
    let conn = point_conn();
    run(
        &conn,
        &[
            "CREATE DOMAIN small AS INT CHECK (value < 100)",
            "CREATE DOMAIN name AS TEXT",
            "CREATE TYPE color AS ENUM('red', 'green')",
            "CREATE TYPE other AS STRUCT(a INT)",
            "CREATE TYPE u AS UNION(a INT, b TEXT)",
            "CREATE TYPE holder AS STRUCT(o other, v u, c color, a \"any\")",
        ],
    );
    let before = rows(&conn, BYTES_OF_T);
    run(
        &conn,
        &[
            "ALTER TYPE point ALTER FIELD x TYPE INTEGER",
            "ALTER TYPE point ALTER FIELD x TYPE small",
            "ALTER TYPE point ALTER FIELD x TYPE INT",
            "ALTER TYPE point ALTER FIELD y TYPE name",
            "ALTER TYPE point ALTER FIELD y TYPE text",
        ],
    );
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, y text)"]
    );
    assert_eq!(rows(&conn, BYTES_OF_T), before);
    let hint = "Add a field of the new type with ADD FIELD, copy the values with UPDATE and \
                struct_set(), then drop this field with DROP FIELD";
    for (sql, expected) in [
        ("ALTER TYPE point ALTER FIELD x TYPE TEXT", hint),
        ("ALTER TYPE point ALTER FIELD x TYPE REAL", hint),
        ("ALTER TYPE point ALTER FIELD x TYPE BLOB", hint),
        ("ALTER TYPE point ALTER FIELD x TYPE \"any\"", hint),
        ("ALTER TYPE point ALTER FIELD y TYPE INT", hint),
        ("ALTER TYPE point ALTER FIELD y TYPE small", hint),
        ("ALTER TYPE point ALTER FIELD x TYPE other", hint),
        ("ALTER TYPE point ALTER FIELD x TYPE u", hint),
        ("ALTER TYPE holder ALTER FIELD o TYPE BLOB", hint),
        ("ALTER TYPE holder ALTER FIELD o TYPE other", hint),
        ("ALTER TYPE holder ALTER FIELD v TYPE other", hint),
        ("ALTER TYPE holder ALTER FIELD a TYPE INT", hint),
        (
            "ALTER TYPE point ALTER FIELD x TYPE nosuch",
            "unknown datatype for field x of type point: \"nosuch\"",
        ),
        (
            "ALTER TYPE point ALTER FIELD nosuch TYPE INT",
            "no such field nosuch in type point",
        ),
        (
            "ALTER TYPE point ALTER FIELD x TYPE INT[]",
            "cannot be an array",
        ),
        (
            "ALTER TYPE point ALTER FIELD x TYPE NUMERIC(10)",
            "cannot have parameters",
        ),
        ("ALTER TYPE point ALTER FIELD x INT", "syntax error"),
        (
            "ALTER TYPE point ALTER FIELD x TYPE",
            "expected type after TYPE in ALTER FIELD",
        ),
        (
            "ALTER TYPE point ALTER FIELD x SET NOT NULL",
            "syntax error",
        ),
        (
            "ALTER TYPE u ALTER FIELD a TYPE INT",
            "it is a union, not a struct",
        ),
    ] {
        assert_error(&conn, sql, expected);
    }
}

#[test]
fn struct_set_replaces_one_field() {
    let conn = point_conn();
    run(
        &conn,
        &[
            "CREATE TYPE outer_t AS STRUCT(n INT, inner_p point)",
            "CREATE TYPE u AS UNION(a INT, pt point)",
            "CREATE TABLE w(id INTEGER PRIMARY KEY, o outer_t, v u, raw BLOB) STRICT",
            "INSERT INTO w VALUES (1, struct_pack(1, struct_pack(10, 'in')), \
             union_value('pt', struct_pack(20, 'un')), NULL)",
            "INSERT INTO w VALUES (2, NULL, union_value('a', 5), NULL)",
            "UPDATE t SET p = struct_set(p, 'y', 'A') WHERE id = 1",
            "UPDATE t SET p = struct_set(struct_set(p, 'x', 20), 'y', NULL) WHERE id = 2",
        ],
    );
    assert_eq!(rows(&conn, BYTES_OF_T), ["1|03090F41", "2|03010014"]);
    assert_eq!(
        rows(&conn, "SELECT id FROM t WHERE struct_extract(p, 'x') = 20"),
        ["2"]
    );
    // A nested struct, and the struct of a variant of a union.
    run(
        &conn,
        &[
            "UPDATE w SET o = struct_set(o, 'inner_p', struct_set(struct_extract(o, 'inner_p'), 'y', 'IN'))",
            "UPDATE w SET o = struct_set(o, 'inner_p', struct_set(o.inner_p, 'x', 11)) WHERE id = 1",
            "UPDATE w SET v = union_value('pt', struct_set(union_extract(v, 'pt'), 'x', 21)) \
             WHERE union_tag(v) = 'pt'",
            "UPDATE w SET v = union_value('pt', struct_set(v.pt, 'y', 'UN')) WHERE union_tag(v) = 'pt'",
        ],
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT id, o.n, o.inner_p.x, o.inner_p.y, v.pt.x, v.pt.y, v.a FROM w ORDER BY id"
        ),
        ["1|1|11|IN|21|UN|NULL", "2|NULL|NULL|NULL|NULL|NULL|5"]
    );
    // NULL stays NULL: there is no value to set a field of.
    assert_eq!(rows(&conn, "SELECT o IS NULL FROM w WHERE id = 2"), ["1"]);
    assert_eq!(
        rows(&conn, "SELECT hex(struct_set(p, 'x', 7)), struct_extract(struct_set(p, 'x', 7), 'x') FROM t WHERE id = 1"),
        ["03010F0741|7"]
    );

    // A value that is too short for the field gets NULL before it, and the
    // bytes after the last field of the type stay.
    run(
        &conn,
        &[
            "ALTER TYPE point ADD FIELD z INT",
            "ALTER TYPE point ADD FIELD w TEXT",
            "UPDATE t SET p = struct_set(p, 'w', 'W') WHERE id = 1",
        ],
    );
    assert_eq!(
        rows(&conn, "SELECT hex(p) FROM t WHERE id = 1"),
        ["05090F000F4157"]
    );
    assert_eq!(
        rows(&conn, "SELECT p.x, p.y, p.z, p.w FROM t WHERE id = 1"),
        ["1|A|NULL|W"]
    );
    run(
        &conn,
        &[
            "ALTER TYPE point DROP FIELD y",
            "UPDATE t SET p = struct_set(p, 'x', 2) WHERE id = 1",
        ],
    );
    // The bytes of the dropped field stay as they are.
    assert_eq!(
        rows(&conn, "SELECT hex(p) FROM t WHERE id = 1"),
        ["05010F000F024157"]
    );

    for (sql, expected) in [
        (
            "SELECT struct_set(p, 'nosuch', 1) FROM t",
            "cannot resolve struct field 'nosuch' for struct_set",
        ),
        (
            "SELECT struct_set(id, 'x', 1) FROM t",
            "cannot resolve struct field 'x' for struct_set",
        ),
        (
            "SELECT struct_set(p, id, 1) FROM t",
            "second argument must be a string literal",
        ),
        ("SELECT struct_set(p, 'x') FROM t", "struct_set"),
        ("SELECT struct_set(p, 'x', 1, 2) FROM t", "struct_set"),
    ] {
        assert_error(&conn, sql, expected);
    }
    // Bytes that are not a record are an error, not a wrong value.
    run(
        &conn,
        &[
            "CREATE TABLE g(id INTEGER PRIMARY KEY, p point) STRICT",
            "INSERT INTO g VALUES (1, x'FFFF'), (2, x'0514'), (3, x'')",
        ],
    );
    for id in 1..=3 {
        let sql = format!("SELECT struct_set(p, 'x', 1) FROM g WHERE id = {id}");
        assert!(try_rows(&conn, &sql).is_err(), "{sql}");
    }
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
}

/// CREATE TYPE takes the place of a dropped field, so that a new database
/// can get a type with the positions that an old database has.
#[test]
fn create_type_takes_the_place_of_a_dropped_field() {
    let conn = memory_conn();
    run(
        &conn,
        &[
            "CREATE TYPE point AS STRUCT(x INT, DROPPED, z INT, dropped)",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, p point) STRICT",
            "INSERT INTO t VALUES (1, struct_pack(1, NULL, 3))",
        ],
    );
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT(x INT, DROPPED, z INT, DROPPED)"]
    );
    assert_eq!(
        rows(&conn, "SELECT p.x, p.z, hex(p) FROM t"),
        ["1|3|0409000103"]
    );
    run(&conn, &["ALTER TYPE point ADD FIELD w INT"]);
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, DROPPED, z INT, DROPPED, w INT)"]
    );
    for (sql, expected) in [
        (
            "CREATE TYPE only AS STRUCT(DROPPED)",
            "must have a field that is not DROPPED",
        ),
        (
            "CREATE TYPE u AS UNION(a INT, DROPPED)",
            "cannot have DROPPED in the place of a variant",
        ),
        (
            "CREATE TYPE u AS UNION(DROPPED)",
            "cannot have DROPPED in the place of a variant",
        ),
    ] {
        assert_error(&conn, sql, expected);
    }
    // A field can have the name `dropped`: it has a type.
    run(
        &conn,
        &[
            "CREATE TYPE named AS STRUCT(dropped INT, x INT)",
            "CREATE TABLE n(id INTEGER PRIMARY KEY, p named) STRICT",
            "INSERT INTO n VALUES (1, struct_pack(7, 8))",
            "ALTER TYPE named DROP FIELD x",
            "ALTER TYPE named ADD FIELD y INT",
        ],
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT sql FROM __turso_internal_types WHERE name = 'named'"
        ),
        ["CREATE TYPE named AS STRUCT (dropped INT, DROPPED, y INT)"]
    );
    assert_eq!(
        rows(&conn, "SELECT struct_extract(p, 'dropped'), p.y FROM n"),
        ["7|NULL"]
    );
    assert_eq!(
        rows(&conn, "SELECT count(*) FROM __turso_internal_types"),
        ["2"]
    );
}
