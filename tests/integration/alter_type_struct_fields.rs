//! `ALTER TYPE ... ADD FIELD`, `DROP FIELD`, `RENAME FIELD` and `ALTER FIELD
//! ... TYPE` on a struct type, `struct_set()`, and the check of
//! `struct_pack()`, with a dialect that has custom types.

use super::alter_type_add_variant::{
    collect, connect, error_of, memory_conn, multiprocess_opts, next_row, open, open_with, rows,
    run, run_in_another_process, temp_db, try_rows, TYPES,
};
use std::sync::Arc;
use tempfile::TempDir;
use turso_core::{Connection, DatabaseOpts, Value};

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
        // An array of the type.
        (
            &["CREATE TABLE k(id INTEGER PRIMARY KEY, ps point[] UNIQUE) STRICT"],
            "key column ps of table k",
        ),
        // A generated column that gives a whole value.
        (
            &[
                "CREATE TYPE u AS UNION(a INT, pt point)",
                "CREATE TABLE k(id INTEGER PRIMARY KEY, v u, \
                 g TEXT GENERATED ALWAYS AS (hex(union_extract(v, 'pt'))) VIRTUAL) STRICT",
                "CREATE INDEX k_g ON k(g)",
            ],
            "index k_g on table k",
        ),
        (
            &["CREATE TABLE k(id INTEGER PRIMARY KEY, p point, \
               g TEXT GENERATED ALWAYS AS (hex(p)) VIRTUAL UNIQUE) STRICT"],
            "key column g of table k",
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
        "no such field 'y' in type point",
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
            "no such field 'nosuch' in type point",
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
            "ALTER TYPE point ALTER FIELD x TYPE INT",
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
        ("ALTER TYPE point ALTER FIELD x TYPE small", hint),
        ("ALTER TYPE point ALTER FIELD y TYPE name", hint),
        ("ALTER TYPE point ALTER FIELD x TYPE color", hint),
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
            "no such field 'nosuch' in type point",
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

const FIELDS_OF_T: &str = "SELECT id, p.x, p.y FROM t ORDER BY id";

#[test]
fn rollback_gives_the_fields_back() {
    let (_dir, path) = temp_db("rollback.db");
    let db = open(&path);
    let conn = connect(&db);
    let other = connect(&db);
    run(&conn, POINT);
    let before = rows(&conn, BYTES_OF_T);
    let type_before = rows(&conn, TYPE_OF_POINT);
    let mut fields = conn.prepare(FIELDS_OF_T).unwrap();
    assert_eq!(collect(&mut fields).unwrap(), ["1|1|a", "2|2|b"]);
    fields.reset().unwrap();

    run(
        &conn,
        &[
            "BEGIN",
            "ALTER TYPE point ADD FIELD z INT",
            "ALTER TYPE point DROP FIELD y",
            "ALTER TYPE point RENAME FIELD z TO zz",
            "INSERT INTO t VALUES (3, struct_pack(3, NULL, 30))",
        ],
    );
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, DROPPED, zz INT)"]
    );
    assert_eq!(rows(&conn, "SELECT p.zz FROM t WHERE id = 3"), ["30"]);
    // The other connection does not see a change that is not committed.
    assert_eq!(rows(&other, TYPE_OF_POINT), type_before);
    assert_eq!(rows(&other, FIELDS_OF_T), ["1|1|a", "2|2|b"]);
    assert_error(&other, "SELECT p.zz FROM t", "zz");
    run(&conn, &["ROLLBACK"]);

    for conn in [&conn, &other] {
        assert_eq!(rows(conn, TYPE_OF_POINT), type_before);
        assert_eq!(rows(conn, BYTES_OF_T), before);
        assert_eq!(rows(conn, FIELDS_OF_T), ["1|1|a", "2|2|b"]);
        assert_error(conn, "SELECT p.zz FROM t", "zz");
        assert_error(
            conn,
            "INSERT INTO t VALUES (3, struct_pack(3, NULL, 30))",
            "struct_pack() has 3 values, and type point has 2 fields",
        );
    }
    // The statement that was compiled before the transaction reads the
    // fields that the type has again.
    assert_eq!(collect(&mut fields).unwrap(), ["1|1|a", "2|2|b"]);

    // A savepoint gives the fields back in the same way, one level at a
    // time.
    run(
        &conn,
        &[
            "BEGIN",
            "ALTER TYPE point ADD FIELD z INT",
            "SAVEPOINT one",
            "ALTER TYPE point DROP FIELD y",
            "SAVEPOINT two",
            "ALTER TYPE point RENAME FIELD z TO zz",
            "ALTER TYPE point ADD FIELD w TEXT",
            "ROLLBACK TO two",
        ],
    );
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, DROPPED, z INT)"]
    );
    assert_error(&conn, "SELECT p.w FROM t", "w");
    run(&conn, &["ROLLBACK TO one"]);
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, y TEXT, z INT)"]
    );
    assert_eq!(
        rows(&conn, "SELECT p.y, p.z FROM t WHERE id = 1"),
        ["a|NULL"]
    );
    // A field that is added after the rollback takes the position that the
    // rolled back one had.
    run(
        &conn,
        &[
            "ALTER TYPE point ADD FIELD v INT",
            "INSERT INTO t VALUES (3, struct_pack(3, 'c', 30, 300))",
            "COMMIT",
        ],
    );
    assert_eq!(
        rows(
            &other,
            "SELECT p.x, p.y, p.z, p.v, hex(p) FROM t WHERE id = 3"
        ),
        ["3|c|30|300|0501 0F01 02 0363 1E 012C".replace(' ', "")]
    );
    assert_eq!(rows(&other, "PRAGMA integrity_check"), ["ok"]);
}

#[test]
fn the_fields_are_there_after_the_database_is_opened_again() {
    let (_dir, path) = temp_db("reopen.db");
    let path = path.as_str();
    let point = "CREATE TYPE point AS STRUCT (x INT, DROPPED, label TEXT, z INTEGER)";
    let before;
    {
        let db = open(path);
        let conn = connect(&db);
        run(&conn, POINT);
        before = rows(&conn, BYTES_OF_T);
        run(
            &conn,
            &[
                "ALTER TYPE point ADD FIELD w TEXT",
                "ALTER TYPE point ADD FIELD z INT",
                "ALTER TYPE point DROP FIELD y",
                "ALTER TYPE point RENAME FIELD w TO label",
                "ALTER TYPE point ALTER FIELD z TYPE INTEGER",
                "INSERT INTO t VALUES (3, struct_pack(3, NULL, 'three', 33))",
            ],
        );
        assert_eq!(rows(&conn, TYPE_OF_POINT), [point]);
        conn.close().unwrap();
    }
    let db = open(path);
    let conn = connect(&db);
    assert_eq!(rows(&conn, TYPE_OF_POINT), [point]);
    assert_eq!(
        rows(&conn, "SELECT count(*) FROM __turso_internal_types"),
        ["1"]
    );
    assert_eq!(
        rows(&conn, "SELECT id, hex(p) FROM t WHERE id < 3 ORDER BY id"),
        before
    );
    assert_eq!(
        rows(&conn, "SELECT id, p.x, p.label, p.z FROM t ORDER BY id"),
        ["1|1|NULL|NULL", "2|2|NULL|NULL", "3|3|three|33"]
    );
    assert_error(&conn, "SELECT p.y FROM t", "y");
    run(
        &conn,
        &[
            "UPDATE t SET p = struct_set(p, 'label', 'one') WHERE id = 1",
            "ALTER TYPE point ADD FIELD y TEXT",
        ],
    );
    // The new `y` is at a new position. The bytes of the dropped `y` of
    // row 1 are still in the value, and no name reads them.
    assert_eq!(
        rows(
            &conn,
            "SELECT p.x, p.label, p.z, p.y, hex(p) FROM t WHERE id = 1"
        ),
        ["1|one|NULL|NULL|04090F13616F6E65"]
    );
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
}

/// The catalog has one row for a type under the name that CREATE TYPE
/// stored. The statements find the type when its name is written with quotes
/// or in another case, and change that row.
#[test]
fn a_quoted_type_name_changes_the_row_of_the_type() {
    let conn = point_conn();
    run(
        &conn,
        &[
            "ALTER TYPE \"point\" ADD FIELD q1 INT",
            "ALTER TYPE `point` ADD FIELD q2 INT",
            "ALTER TYPE \"POINT\" DROP FIELD q1",
            "ALTER TYPE Point RENAME FIELD q2 TO q3",
            "ALTER TYPE POINT ALTER FIELD q3 TYPE INTEGER",
        ],
    );
    assert_eq!(
        rows(&conn, TYPES),
        ["point|CREATE TYPE point AS STRUCT (x INT, y TEXT, DROPPED, q3 INTEGER)"]
    );
    // The parser has no name in brackets or in single quotes here.
    for sql in [
        "ALTER TYPE [point] ADD FIELD q5 INT",
        "ALTER TYPE 'point' DROP FIELD x",
    ] {
        assert_error(&conn, sql, "syntax error");
    }
}

#[test]
fn a_statement_in_progress_goes_on_with_the_type_it_was_compiled_with() {
    let conn = point_conn();
    let mut reading = conn
        .prepare("SELECT id, p.x, p.y FROM t ORDER BY id")
        .unwrap();
    assert_eq!(next_row(&mut reading).as_deref(), Some("1|1|a"));
    run(
        &conn,
        &[
            "ALTER TYPE point ADD FIELD z INT",
            "ALTER TYPE point RENAME FIELD y TO label",
            "INSERT INTO t VALUES (3, struct_pack(3, 'c', 30))",
        ],
    );
    // The positions of the fields did not change, so the rows that the
    // statement still reads are right.
    assert_eq!(next_row(&mut reading).as_deref(), Some("2|2|b"));
    assert_eq!(next_row(&mut reading).as_deref(), Some("3|3|c"));
    assert_eq!(next_row(&mut reading), None);
    // When it starts again, it is compiled again, and `y` is gone.
    reading.reset().unwrap();
    assert!(collect(&mut reading).is_err());

    // A statement that was compiled before ADD FIELD writes a value without
    // the field, which reads NULL.
    let mut insert = conn
        .prepare("INSERT INTO t VALUES (?, struct_pack(?, 'old'))")
        .unwrap();
    run(&conn, &["ALTER TYPE point ADD FIELD w INT"]);
    insert
        .bind_at(1.try_into().unwrap(), Value::from_i64(4))
        .unwrap();
    insert
        .bind_at(2.try_into().unwrap(), Value::from_i64(40))
        .unwrap();
    insert.run_ignore_rows().unwrap();
    assert_eq!(
        rows(&conn, "SELECT p.x, p.label, p.z, p.w FROM t WHERE id = 4"),
        ["40|old|NULL|NULL"]
    );
    // After DROP FIELD, the same statement would put 'old' at the place of
    // the dropped field: it is compiled again and refused.
    run(&conn, &["ALTER TYPE point DROP FIELD label"]);
    insert.reset().unwrap();
    insert
        .bind_at(1.try_into().unwrap(), Value::from_i64(5))
        .unwrap();
    insert
        .bind_at(2.try_into().unwrap(), Value::from_i64(50))
        .unwrap();
    let error = insert.run_ignore_rows().unwrap_err().to_string();
    assert!(error.contains("position of a dropped field"), "{error}");
}

#[test]
fn the_changes_work_with_mvcc() {
    let (_dir, path) = temp_db("mvcc.db");
    let path = path.as_str();
    {
        let db = open(path);
        let conn = connect(&db);
        rows(&conn, "PRAGMA journal_mode = 'mvcc'");
        run(&conn, POINT);
        let other = connect(&db);
        run(
            &conn,
            &[
                "ALTER TYPE point ADD FIELD z INT",
                "INSERT INTO t VALUES (3, struct_pack(3, 'c', 30))",
                "BEGIN CONCURRENT",
                "ALTER TYPE point ADD FIELD w INT",
                "ALTER TYPE point DROP FIELD y",
                "INSERT INTO t VALUES (4, struct_pack(4, NULL, 40, 400))",
            ],
        );
        assert_eq!(rows(&other, "SELECT count(*) FROM t"), ["3"]);
        assert_eq!(rows(&other, "SELECT p.y FROM t WHERE id = 3"), ["c"]);
        run(&conn, &["ROLLBACK"]);
        assert_eq!(
            rows(&conn, TYPE_OF_POINT),
            ["CREATE TYPE point AS STRUCT (x INT, y TEXT, z INT)"]
        );
        assert_error(&conn, "SELECT p.w FROM t", "w");
        run(
            &conn,
            &[
                "BEGIN CONCURRENT",
                "ALTER TYPE point DROP FIELD y",
                "ALTER TYPE point ADD FIELD w INT",
                "ALTER TYPE point RENAME FIELD z TO zz",
                "INSERT INTO t VALUES (4, struct_pack(4, NULL, 40, 400))",
                "COMMIT",
            ],
        );
        run(
            &other,
            &["INSERT INTO t VALUES (5, struct_pack(5, NULL, 50, 500))"],
        );
        assert_error(&other, "SELECT p.y FROM t", "y");

        // Two transactions change the type at the same time: one of them
        // commits, and the type has the change of that one only.
        run(
            &conn,
            &[
                "BEGIN CONCURRENT",
                "ALTER TYPE point ADD FIELD from_conn INT",
            ],
        );
        let second = try_rows(&other, "BEGIN CONCURRENT")
            .and_then(|_| try_rows(&other, "ALTER TYPE point ADD FIELD from_other INT"))
            .and_then(|_| try_rows(&other, "COMMIT"));
        let first = try_rows(&conn, "COMMIT");
        assert!(
            first.is_ok() != second.is_ok(),
            "first: {first:?}, second: {second:?}"
        );
        if first.is_err() {
            let _ = conn.execute("ROLLBACK");
        }
        if second.is_err() {
            let _ = other.execute("ROLLBACK");
        }
        let winner = if first.is_ok() {
            "from_conn"
        } else {
            "from_other"
        };
        let expected =
            format!("CREATE TYPE point AS STRUCT (x INT, DROPPED, zz INT, w INT, {winner} INT)");
        assert_eq!(rows(&conn, TYPE_OF_POINT), [expected.clone()]);
        assert_eq!(rows(&other, TYPE_OF_POINT), [expected]);
        assert_eq!(
            rows(&conn, "SELECT count(*) FROM __turso_internal_types"),
            ["1"]
        );

        rows(&conn, "PRAGMA wal_checkpoint(TRUNCATE)");
        drop(other);
        conn.close().unwrap();
    }
    let db = open(path);
    let conn = connect(&db);
    assert_eq!(
        rows(
            &conn,
            "SELECT id, p.x, p.zz, p.w, hex(p) FROM t ORDER BY id"
        ),
        [
            "1|1|NULL|NULL|03090F61",
            "2|2|NULL|NULL|03010F0262",
            "3|3|30|NULL|04010F0103631E",
            "4|4|40|400|05010001020428 0190".replace(' ', "").as_str(),
            "5|5|50|500|0501000102053201F4",
        ]
    );
}

/// This process has the schema in memory when another process changes the
/// type. The first statement that names what the other process made does
/// not compile against that schema. The connection then reads the schema
/// again and compiles the statement again.
#[test]
fn a_process_that_was_open_before_names_the_changed_fields() {
    let (_dir, path) = temp_db("open_before.db");
    let path = path.as_str();
    let db = open_with(path, multiprocess_opts());
    let conn = connect(&db);
    run(&conn, POINT);
    run(
        &conn,
        &["CREATE TABLE w(id INTEGER PRIMARY KEY, p point) STRICT"],
    );
    assert_eq!(rows(&conn, FIELDS_OF_T).len(), 2);

    // Each time, the first statement of this process after the change is
    // the one that names the new field, in each way that names a field.
    run_in_another_process(path, "ALTER TYPE point ADD FIELD a INT");
    assert_eq!(rows(&conn, "SELECT p.a FROM t WHERE id = 1"), ["NULL"]);

    run_in_another_process(path, "ALTER TYPE point ADD FIELD b INT");
    assert_eq!(
        rows(&conn, "SELECT struct_extract(p, 'b') FROM t WHERE id = 1"),
        ["NULL"]
    );

    run_in_another_process(path, "ALTER TYPE point ADD FIELD c INT");
    run(
        &conn,
        &["UPDATE t SET p = struct_set(p, 'c', 3) WHERE id = 1"],
    );

    run_in_another_process(path, "ALTER TYPE point ADD FIELD d INT");
    run(
        &conn,
        &["INSERT INTO t VALUES (3, struct_pack(3, 'c', 1, 2, 3, 4))"],
    );

    run_in_another_process(path, "ALTER TYPE point RENAME FIELD d TO dd");
    assert_eq!(rows(&conn, "SELECT p.dd FROM t WHERE id = 3"), ["4"]);

    // A type that the other process made is the type of a new field.
    run_in_another_process(path, "CREATE TYPE inner_t AS STRUCT(n INT)");
    run(&conn, &["ALTER TYPE point ADD FIELD e inner_t"]);
    run_in_another_process(path, "CREATE TYPE made AS STRUCT(n INT)");
    run(&conn, &["ALTER TYPE made ADD FIELD m INT"]);

    // This process changes the type when its schema has not the field that
    // the other process added: the field of the other process stays.
    run_in_another_process(path, "ALTER TYPE point ADD FIELD f INT");
    run(&conn, &["ALTER TYPE point ADD FIELD g INT"]);
    run_in_another_process(path, "ALTER TYPE point DROP FIELD b");
    run(&conn, &["ALTER TYPE point RENAME FIELD g TO gg"]);
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        [
            "CREATE TYPE point AS STRUCT (x INT, y TEXT, a INT, DROPPED, c INT, dd INT, \
             e inner_t, f INT, gg INT)"
        ]
    );
    // A statement of this process that writes each position is compiled
    // against the type that has the dropped field.
    run_in_another_process(path, "ALTER TYPE point DROP FIELD a");
    assert_error(
        &conn,
        "INSERT INTO t VALUES (4, struct_pack(4, 'd', 1))",
        "position of a dropped field",
    );
    // A field that the other process dropped is gone for this process.
    run_in_another_process(path, "ALTER TYPE point DROP FIELD c");
    assert_error(&conn, "SELECT p.c FROM t", "c");
    // A name that no process made is still an error.
    assert_error(&conn, "SELECT p.nosuch FROM t", "nosuch");
    assert_error(
        &conn,
        "SELECT struct_extract(p, 'nosuch') FROM t",
        "cannot resolve struct field 'nosuch'",
    );
    assert_eq!(
        rows(&conn, "SELECT id, p.x, p.dd FROM t ORDER BY id"),
        ["1|1|NULL", "2|2|NULL", "3|3|4"]
    );
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
}

/// The types of a connection are the types of its main database. A table of
/// an attached database or of the temporary database that uses a type of the
/// main database gets the change with it, and its keys and its stored
/// expressions refuse a change as the ones of the main database do.
#[test]
fn tables_of_other_databases_use_the_types_of_the_main_database() {
    let dir = TempDir::new().unwrap();
    let main = dir.path().join("main.db");
    let attached = dir.path().join("attached.db");
    let db = open_with(
        main.to_str().unwrap(),
        DatabaseOpts::new().with_attach(true),
    );
    let conn = connect(&db);
    run(&conn, POINT);
    run(
        &conn,
        &[
            &format!("ATTACH '{}' AS aux", attached.display()),
            "CREATE TABLE aux.a(id INTEGER PRIMARY KEY, p point) STRICT",
            "CREATE TEMP TABLE tmp(id INTEGER PRIMARY KEY, p point) STRICT",
            "INSERT INTO aux.a VALUES (1, struct_pack(1, 'a'))",
            "INSERT INTO tmp VALUES (1, struct_pack(1, 't'))",
            "ALTER TYPE point ADD FIELD z INT",
            "INSERT INTO aux.a VALUES (2, struct_pack(2, 'b', 20))",
            "UPDATE tmp SET p = struct_set(p, 'z', 10)",
        ],
    );
    assert_eq!(
        rows(&conn, "SELECT id, p.x, p.y, p.z FROM aux.a ORDER BY id"),
        ["1|1|a|NULL", "2|2|b|20"]
    );
    assert_eq!(rows(&conn, "SELECT p.x, p.y, p.z FROM tmp"), ["1|t|10"]);

    // A stored expression of the attached database names the field.
    run(
        &conn,
        &["CREATE INDEX aux.a_y ON a(struct_extract(p, 'y'))"],
    );
    assert_error(
        &conn,
        "ALTER TYPE point DROP FIELD y",
        "index a_y depends on it",
    );
    assert_error(
        &conn,
        "ALTER TYPE point RENAME FIELD y TO yy",
        "index a_y depends on it",
    );
    run(&conn, &["DROP INDEX aux.a_y"]);
    // And one of the temporary database.
    run(
        &conn,
        &["CREATE INDEX temp.tmp_y ON tmp(struct_extract(p, 'y'))"],
    );
    assert_error(
        &conn,
        "ALTER TYPE point DROP FIELD y",
        "index tmp_y depends on it",
    );
    run(&conn, &["DROP INDEX temp.tmp_y"]);

    // A key of the attached database or of the temporary database compares
    // whole values.
    run(&conn, &["CREATE TABLE aux.k(p point PRIMARY KEY) STRICT"]);
    assert_error(
        &conn,
        "ALTER TYPE point ADD FIELD w INT",
        "key column p of table k",
    );
    assert_error(
        &conn,
        "ALTER TYPE point DROP FIELD y",
        "key column p of table k",
    );
    run(
        &conn,
        &[
            "DROP TABLE aux.k",
            "CREATE TEMP TABLE tk(id INTEGER PRIMARY KEY, p point UNIQUE) STRICT",
        ],
    );
    assert_error(
        &conn,
        "ALTER TYPE point ADD FIELD w INT",
        "key column p of table tk",
    );
    run(&conn, &["DROP TABLE tk", "ALTER TYPE point DROP FIELD y"]);
    assert_eq!(
        rows(&conn, "SELECT id, p.x, p.z FROM aux.a ORDER BY id"),
        ["1|1|NULL", "2|2|20"]
    );
    // The name of the type has no database before it.
    assert_error(
        &conn,
        "ALTER TYPE aux.point ADD FIELD c TEXT",
        "syntax error",
    );
}

/// The type is the base of a domain, the type of the elements of an array,
/// a field of a struct and a variant of a union.
#[test]
fn what_uses_the_type_gets_the_fields() {
    let conn = point_conn();
    run(
        &conn,
        &[
            "CREATE DOMAIN dpoint AS point",
            "CREATE TYPE outer_t AS STRUCT(n INT, inner_p point)",
            "CREATE TYPE u AS UNION(a INT, pt point, o outer_t)",
            "CREATE TABLE w(id INTEGER PRIMARY KEY, d dpoint, ps point[], o outer_t, v u) STRICT",
            "INSERT INTO w VALUES (1, struct_pack(1, 'd'), ARRAY[struct_pack(1, 'e')], \
             struct_pack(1, struct_pack(1, 'o')), union_value('pt', struct_pack(1, 'u')))",
            "INSERT INTO w VALUES (2, NULL, NULL, NULL, union_value('o', struct_pack(2, struct_pack(2, 'uo'))))",
        ],
    );
    let bytes = "SELECT id, hex(d), hex(ps), hex(o), hex(v) FROM w ORDER BY id";
    let before = rows(&conn, bytes);
    run(
        &conn,
        &[
            "ALTER TYPE point ADD FIELD z INT",
            "ALTER TYPE point RENAME FIELD y TO label",
        ],
    );
    assert_eq!(rows(&conn, bytes), before);
    assert_eq!(
        rows(
            &conn,
            "SELECT o.inner_p.label, o.inner_p.z, v.pt.label, v.pt.z, \
             struct_extract(struct_extract(union_extract(v, 'o'), 'inner_p'), 'label') \
             FROM w ORDER BY id"
        ),
        ["o|NULL|u|NULL|NULL", "NULL|NULL|NULL|NULL|uo"]
    );
    run(
        &conn,
        &[
            "UPDATE w SET o = struct_set(o, 'inner_p', struct_set(o.inner_p, 'z', 5)) WHERE id = 1",
            "UPDATE w SET v = union_value('pt', struct_set(v.pt, 'z', 6)) WHERE id = 1",
            "UPDATE w SET v = union_value('o', struct_set(union_extract(v, 'o'), 'inner_p', \
             struct_set(struct_extract(union_extract(v, 'o'), 'inner_p'), 'z', 7))) WHERE id = 2",
            "INSERT INTO w VALUES (3, struct_pack(3, 'd', 30), ARRAY[struct_pack(3, 'e', 31)], NULL, NULL)",
            "ALTER TYPE point DROP FIELD label",
        ],
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT id, o.inner_p.z, v.pt.z, \
             struct_extract(struct_extract(union_extract(v, 'o'), 'inner_p'), 'z') \
             FROM w ORDER BY id"
        ),
        ["1|5|6|NULL", "2|NULL|NULL|7", "3|NULL|NULL|NULL"]
    );
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
}

/// Each schema in `schemas` is made over [ARRAY_AND_POINT], and then `ADD
/// FIELD` and `DROP FIELD` must fail with `owner` in the error.
fn assert_refused_for_key(prelude: &[&str], schemas: &[(&[&str], &str)]) {
    for (schema, owner) in schemas {
        let conn = memory_conn();
        run(&conn, prelude);
        run(&conn, schema);
        for change in [
            "ALTER TYPE point ADD FIELD z INT",
            "ALTER TYPE point DROP FIELD y",
        ] {
            let error = error_of(&conn, change);
            assert!(
                error.contains(owner) && error.contains("compares whole values"),
                "{schema:?}: {change}: {error}"
            );
        }
        // The other two statements change no bytes.
        run(&conn, &["ALTER TYPE point RENAME FIELD y TO yy"]);
    }
}

/// Each schema in `schemas` is made over `prelude`, and then `ADD FIELD` and
/// `DROP FIELD` must work.
fn assert_allowed_for_key(prelude: &[&str], schemas: &[&[&str]]) {
    for schema in schemas {
        let conn = memory_conn();
        run(&conn, prelude);
        run(&conn, schema);
        run(
            &conn,
            &[
                "ALTER TYPE point ADD FIELD z INT",
                "ALTER TYPE point DROP FIELD y",
            ],
        );
    }
}

const POINT_ARRAYS: &[&str] = &[
    "CREATE TYPE point AS STRUCT(x INT, y TEXT)",
    "CREATE TYPE shape AS UNION(pt point, n INT)",
    "CREATE TABLE k(id INTEGER PRIMARY KEY, arr point[], shapes shape[]) STRICT",
    "INSERT INTO k VALUES (1, ARRAY[struct_pack(1, 'a')], ARRAY[union_value('n', 1)])",
];

/// No expression takes a field out of an element of an array without the
/// bytes of the element. So each key that names a column of arrays of the
/// type is a key that compares whole values.
#[test]
fn a_key_that_names_an_array_column_refuses_add_and_drop() {
    assert_refused_for_key(
        POINT_ARRAYS,
        &[
            (
                &["CREATE UNIQUE INDEX c ON k(array_element(arr, 1))"],
                "index c on table k",
            ),
            (
                &["CREATE UNIQUE INDEX c ON k(hex(arr))"],
                "index c on table k",
            ),
            (&["CREATE INDEX c ON k(arr[1])"], "index c on table k"),
            (
                &["CREATE INDEX c ON k(array_to_string(arr, ','))"],
                "index c on table k",
            ),
            (
                &["CREATE INDEX c ON k(array_length(arr))"],
                "index c on table k",
            ),
            (
                &["CREATE INDEX c ON k(id) WHERE arr = arr"],
                "index c on table k",
            ),
            (
                &["CREATE INDEX c ON k(id) WHERE k.arr = k.arr"],
                "index c on table k",
            ),
            (
                &["CREATE INDEX c ON k(id) WHERE array_length((arr)) > 0"],
                "index c on table k",
            ),
            // An array of a union that holds the type.
            (
                &["CREATE UNIQUE INDEX c ON k(hex(shapes))"],
                "index c on table k",
            ),
            (
                &["CREATE INDEX c ON k(id) WHERE array_length(shapes) > 0"],
                "index c on table k",
            ),
        ],
    );
    // A test for NULL reads no bytes of an element.
    assert_allowed_for_key(
        POINT_ARRAYS,
        &[
            &["CREATE INDEX c ON k(id) WHERE arr IS NOT NULL"],
            &["CREATE INDEX c ON k(id) WHERE (shapes) IS NULL"],
            &["CREATE INDEX c ON k(arr IS NULL)"],
        ],
    );
}

const POINT_ONLY: &[&str] = &["CREATE TYPE point AS STRUCT(x INT, y TEXT)"];

/// A generated column is what its expression is. A key that names one
/// compares whole values when the expression uses one, also when the column
/// itself has the type TEXT, and through a second generated column.
#[test]
fn a_key_that_names_a_generated_column_refuses_add_and_drop() {
    const BYTES: &str =
        "CREATE TABLE k(id INTEGER PRIMARY KEY, p point, g TEXT AS (hex(p))) STRICT";
    assert_refused_for_key(
        POINT_ONLY,
        &[
            (&[BYTES, "CREATE INDEX c ON k(g)"], "index c on table k"),
            (
                &[BYTES, "CREATE UNIQUE INDEX c ON k(lower(g))"],
                "index c on table k",
            ),
            (
                &[BYTES, "CREATE UNIQUE INDEX c ON k(id) WHERE g > 'x'"],
                "index c on table k",
            ),
            (
                &[
                    BYTES,
                    "CREATE INDEX c ON k(id) WHERE nullif(k.g, '') IS NOT NULL",
                ],
                "index c on table k",
            ),
            (
                &[
                    "CREATE TABLE k(id INTEGER PRIMARY KEY, p point, g TEXT AS (hex(p)), \
                   h TEXT AS (lower(g)) UNIQUE) STRICT",
                ],
                "key column h of table k",
            ),
            (
                &[
                    "CREATE TABLE k(id INTEGER PRIMARY KEY, p point, g TEXT AS (hex(p)), \
                     h TEXT AS (lower(g)), i TEXT AS (h || 'x')) STRICT",
                    "CREATE INDEX c ON k(id) WHERE length(i) > 3",
                ],
                "index c on table k",
            ),
        ],
    );
    // A generated column that takes a field out of the value, and one that
    // is the value where the key takes a field out of it.
    assert_allowed_for_key(
        POINT_ONLY,
        &[
            &[
                "CREATE TABLE k(id INTEGER PRIMARY KEY, p point, \
                 g INT AS (struct_extract(p, 'x'))) STRICT",
                "CREATE UNIQUE INDEX c ON k(g + 1)",
                "CREATE INDEX d ON k(id) WHERE g > 0",
            ],
            &[
                "CREATE TABLE k(id INTEGER PRIMARY KEY, p point, g point AS (p)) STRICT",
                "CREATE INDEX c ON k(struct_extract(g, 'x'))",
                "CREATE INDEX d ON k(id) WHERE g IS NOT NULL",
            ],
            // hex() of a value is NULL when the value is, so a test of it
            // for NULL does not see the bytes.
            &[
                "CREATE TABLE k(id INTEGER PRIMARY KEY, p point, g TEXT AS (hex(p)), \
                 h INT AS (g IS NULL)) STRICT",
                "CREATE INDEX c ON k(h)",
                "CREATE INDEX d ON k(id) WHERE hex(p) IS NOT NULL",
                "CREATE INDEX e ON k(id) WHERE k.g IS NOT NULL",
            ],
        ],
    );
    // struct_set() gives the whole value when its result is used whole.
    assert_refused_for_key(
        POINT_ONLY,
        &[
            (
                &[
                    "CREATE TABLE k(id INTEGER PRIMARY KEY, p point) STRICT",
                    "CREATE INDEX c ON k(hex(struct_set(p, 'x', 0)))",
                ],
                "index c on table k",
            ),
            (
                &[
                    "CREATE TABLE k(id INTEGER PRIMARY KEY, p point, \
                     g point AS (struct_set(p, 'x', 0))) STRICT",
                    "CREATE INDEX c ON k(hex(g))",
                ],
                "index c on table k",
            ),
        ],
    );
}

/// A key that only looks into the value is not refused, in each way that an
/// expression has to look into it. `p IS p` is not a test for NULL.
#[test]
fn a_key_that_looks_into_the_value_allows_add_and_drop() {
    const TABLE: &str = "CREATE TABLE k(id INTEGER PRIMARY KEY, p point) STRICT";
    assert_allowed_for_key(
        POINT_ONLY,
        &[
            &[
                TABLE,
                "CREATE INDEX c ON k(struct_extract(struct_set(p, 'x', 0), 'x'))",
            ],
            &[TABLE, "CREATE INDEX c ON k(id) WHERE p IS (NULL)"],
            &[TABLE, "CREATE INDEX c ON k(id) WHERE (NULL) IS NOT (p)"],
            &[TABLE, "CREATE INDEX c ON k(id) WHERE (p) IS NOT NULL"],
            &[
                TABLE,
                "CREATE INDEX c ON k(struct_extract((struct_set((p), 'x', 0)), 'x'))",
            ],
        ],
    );
    assert_refused_for_key(
        POINT_ONLY,
        &[
            (
                &[TABLE, "CREATE INDEX c ON k(id) WHERE p IS p"],
                "index c on table k",
            ),
            (
                &[TABLE, "CREATE INDEX c ON k(id) WHERE p IS NOT k.p"],
                "index c on table k",
            ),
            (
                &[TABLE, "CREATE INDEX c ON k(hex(struct_set(p, 'x', 0)))"],
                "index c on table k",
            ),
            // IS with something else than the word NULL compares the bytes.
            (
                &[TABLE, "CREATE INDEX c ON k(id) WHERE p IS x'03090F61'"],
                "index c on table k",
            ),
            (
                &[TABLE, "CREATE INDEX c ON k(id) WHERE x'03090F61' IS NOT p"],
                "index c on table k",
            ),
            (
                &[TABLE, "CREATE INDEX c ON k(id) WHERE p IS id"],
                "index c on table k",
            ),
        ],
    );
}

/// A trigger or a DEFAULT whose `struct_pack()` has a value at the position
/// of the field would fail each time it runs after the field is dropped, and
/// the table of the trigger would take no write. So `DROP FIELD` is refused
/// for it, with the check that a statement gets when it is compiled.
#[test]
fn drop_field_refuses_a_stored_struct_pack_with_a_value_at_the_position() {
    const TABLES: &[&str] = &[
        "CREATE TYPE point AS STRUCT(x INT, y TEXT)",
        "CREATE TYPE shape AS UNION(pt point, n INT)",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, q INT) STRICT",
        "CREATE TABLE lg(id INTEGER PRIMARY KEY, p point, s shape, n INT) STRICT",
        "CREATE TABLE gen(id INTEGER PRIMARY KEY, p point, g INT AS (id + 1)) STRICT",
    ];
    let refused: &[(&str, &str, &str)] = &[
        (
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             INSERT INTO lg(p) VALUES (struct_pack(1, 'a')); END",
            "x",
            "trigger tr",
        ),
        (
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             INSERT INTO lg VALUES (new.id, struct_pack(NULL, 'a'), NULL, 1); END",
            "y",
            "trigger tr",
        ),
        // An INSERT without a list of columns has no value for a generated
        // column.
        (
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             INSERT INTO gen VALUES (new.id, struct_pack(NULL, 'a')); END",
            "y",
            "trigger tr",
        ),
        (
            "CREATE TRIGGER tr AFTER UPDATE OF q ON t BEGIN \
             UPDATE lg SET n = 1, p = struct_pack(1) WHERE id = new.id; END",
            "x",
            "trigger tr",
        ),
        (
            "CREATE TRIGGER tr AFTER UPDATE OF q ON t BEGIN \
             UPDATE lg SET (n, p) = (1, struct_pack(1)) WHERE id = new.id; END",
            "x",
            "trigger tr",
        ),
        // UPDATE takes the list of values in one more pair of parentheses.
        (
            "CREATE TRIGGER tr AFTER UPDATE OF q ON t BEGIN \
             UPDATE lg SET (n, p) = ((1, struct_pack(1))) WHERE id = new.id; END",
            "x",
            "trigger tr",
        ),
        (
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             INSERT INTO lg(id, n) VALUES (1, 1) \
             ON CONFLICT(id) DO UPDATE SET p = coalesce(p, struct_pack(1, 'a')); END",
            "y",
            "trigger tr",
        ),
        (
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             INSERT INTO lg(s) VALUES (union_value('pt', struct_pack(1, 'a'))); END",
            "x",
            "trigger tr",
        ),
        (
            "CREATE TABLE df(id INTEGER PRIMARY KEY, p point DEFAULT (struct_pack(1, 'a'))) \
             STRICT",
            "x",
            "the DEFAULT of column p of table df",
        ),
    ];
    for (statement, field, owner) in refused {
        let conn = memory_conn();
        run(&conn, TABLES);
        run(&conn, &[statement]);
        let error = error_of(&conn, &format!("ALTER TYPE point DROP FIELD {field}"));
        assert!(
            error.contains(owner) && error.contains("writes a struct_pack()"),
            "{statement}: {error}"
        );
        // The type still has the field, and the stored statement still runs.
        run(
            &conn,
            &[
                "INSERT INTO t VALUES (1, 0)",
                "UPDATE t SET q = 1",
                "ALTER TYPE point RENAME FIELD x TO xx",
                "ALTER TYPE point ADD FIELD z INT",
            ],
        );
    }

    // NULL at the position, no value at the position, and a write that names
    // its fields are not refused, and they run after the drop.
    let conn = memory_conn();
    run(&conn, TABLES);
    run(
        &conn,
        &[
            "CREATE TABLE df(id INTEGER PRIMARY KEY, p point DEFAULT (struct_pack(NULL, 'd'))) \
             STRICT",
            "CREATE TRIGGER a AFTER INSERT ON t BEGIN \
             INSERT INTO lg(id, p) VALUES (new.id, struct_pack(NULL, 'a')); END",
            "CREATE TRIGGER b AFTER UPDATE OF q ON t BEGIN \
             UPDATE lg SET p = struct_set(p, 'y', 'b') WHERE id = new.id; END",
            // A struct_pack() for a column of another type, and one that
            // writes no column.
            "CREATE TRIGGER c AFTER INSERT ON t BEGIN \
             UPDATE lg SET n = 1 WHERE struct_pack(1, 2) IS NULL; END",
            "ALTER TYPE point DROP FIELD x",
            "INSERT INTO t VALUES (1, 0)",
            "UPDATE t SET q = 1",
            "INSERT INTO df(id) VALUES (1)",
            "INSERT INTO df DEFAULT VALUES",
        ],
    );
    assert_eq!(rows(&conn, "SELECT id, p.y FROM lg"), ["1|b"]);
    assert_eq!(
        rows(&conn, "SELECT id, hex(p), p.y FROM df ORDER BY id"),
        ["1|03000F64|d", "2|03000F64|d"]
    );
}

/// The DEFAULT of a column is checked as a value that the statement writes,
/// in each way that a statement takes the DEFAULT.
#[test]
fn a_default_is_checked_as_a_written_value() {
    let conn = memory_conn();
    run(
        &conn,
        &[
            "CREATE TYPE point AS STRUCT(x INT, y TEXT)",
            "ALTER TYPE point DROP FIELD x",
            "CREATE TABLE df(id INTEGER PRIMARY KEY, n INT, \
             p point DEFAULT (struct_pack(1, 'a'))) STRICT",
        ],
    );
    for sql in [
        "INSERT INTO df(id) VALUES (1)",
        "INSERT INTO df DEFAULT VALUES",
        "INSERT INTO df(id, n) VALUES (1, 1), (2, 2)",
        "INSERT INTO df(id) SELECT 3",
    ] {
        assert_error(&conn, sql, "position of a dropped field");
    }
    assert_eq!(rows(&conn, "SELECT count(*) FROM df"), ["0"]);
}

#[test]
fn struct_pack_is_checked_in_iif_nullif_and_parentheses() {
    let conn = memory_conn();
    run(
        &conn,
        &[
            "CREATE TYPE point AS STRUCT(x INT, y TEXT)",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, p point) STRICT",
            "ALTER TYPE point DROP FIELD x",
            // NULL in parentheses is NULL.
            "INSERT INTO t VALUES (1, struct_pack((NULL), 'a'))",
            "INSERT INTO t VALUES (2, struct_pack(((NULL)), 'a'))",
            "INSERT INTO t VALUES (3, iif(1, struct_pack(NULL, 'a'), NULL))",
            "INSERT INTO t VALUES (4, nullif(struct_pack(NULL, 'a'), 1))",
        ],
    );
    for sql in [
        "INSERT INTO t VALUES (5, iif(1, struct_pack(1, 'a'), NULL))",
        "INSERT INTO t VALUES (5, iif(0, NULL, struct_pack(1, 'a')))",
        "INSERT INTO t VALUES (5, iif(0, NULL, 1, struct_pack(1, 'a')))",
        "INSERT INTO t VALUES (5, nullif(struct_pack(1, 'a'), 1))",
        "INSERT INTO t VALUES (5, struct_pack((1), 'a'))",
    ] {
        assert_error(&conn, sql, "position of a dropped field");
    }
    assert_eq!(
        rows(&conn, "SELECT id, hex(p) FROM t ORDER BY id"),
        ["1|03000F61", "2|03000F61", "3|03000F61", "4|03000F61"]
    );
}

#[test]
fn struct_set_takes_a_value_in_parentheses_and_one_with_its_table() {
    let conn = point_conn();
    assert_eq!(
        rows(
            &conn,
            "SELECT hex(struct_set((p), 'x', 5)), hex(struct_set(t.p, 'x', 6)), \
             hex(struct_set((t.p), 'x', 7)), struct_extract((p), 'y') FROM t WHERE id = 1"
        ),
        ["03010F0561|03010F0661|03010F0761|a"]
    );
    run(
        &conn,
        &[
            "UPDATE t SET p = struct_set((p), 'x', 8) WHERE id = 1",
            "UPDATE t SET p = struct_set(t.p, 'y', 'z') WHERE id = 1",
        ],
    );
    assert_eq!(rows(&conn, "SELECT p.x, p.y FROM t WHERE id = 1"), ["8|z"]);
}

/// The stored values of the field were not checked against the labels of an
/// enum or the CHECK of a domain.
#[test]
fn alter_field_type_refuses_an_enum_and_a_domain() {
    let conn = point_conn();
    run(
        &conn,
        &[
            "CREATE TYPE mood AS ENUM('sad', 'ok')",
            "CREATE DOMAIN positive AS INT CHECK (value > 0)",
        ],
    );
    assert_error(
        &conn,
        "ALTER TYPE point ALTER FIELD x TYPE mood",
        "mood is an enum, and the stored values are not checked against it",
    );
    assert_error(
        &conn,
        "ALTER TYPE point ALTER FIELD x TYPE positive",
        "positive is a domain, and the stored values are not checked against it",
    );
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT(x INT, y TEXT)"]
    );
    // A field that has a domain can lose it.
    run(
        &conn,
        &[
            "CREATE TYPE priced AS STRUCT(cents positive)",
            "ALTER TYPE priced ALTER FIELD cents TYPE INTEGER",
        ],
    );
}

/// Bytes that a client bound for the column and that are no record are a
/// wrong value, not a damaged file.
#[test]
fn struct_set_says_that_bytes_are_not_a_struct_value() {
    let conn = point_conn();
    run(
        &conn,
        &[
            "CREATE TABLE raw(id INTEGER PRIMARY KEY, p point)",
            "INSERT INTO raw VALUES (1, x'FFFF'), (2, x'0501'), (3, x'0364')",
        ],
    );
    for id in 1..=3 {
        let error = error_of(
            &conn,
            &format!("SELECT struct_set(p, 'x', 1) FROM raw WHERE id = {id}"),
        );
        assert!(
            error.contains("the value is not a stored value of a struct type")
                && !error.contains("Corrupt"),
            "{id}: {error}"
        );
    }
}

/// The CHECK of a domain is checked by the name of the field.
#[test]
fn a_domain_check_that_names_the_field_refuses_drop_and_rename() {
    let conn = point_conn();
    run(
        &conn,
        &["CREATE DOMAIN east AS point CHECK (struct_extract(value, 'x') > 0)"],
    );
    assert_error(
        &conn,
        "ALTER TYPE point DROP FIELD x",
        "cannot drop field x of type point: domain east depends on it",
    );
    assert_error(
        &conn,
        "ALTER TYPE point RENAME FIELD x TO xx",
        "cannot rename field x of type point: domain east depends on it",
    );
    run(&conn, &["ALTER TYPE point RENAME FIELD y TO yy"]);
}

/// A field whose name is a keyword has the quotes in its name. What names
/// it, with the quotes or without them, is a dependent.
#[test]
fn a_field_with_quotes_in_its_name_has_dependents() {
    const KEYED: &[&str] = &[
        "CREATE TYPE keyed AS STRUCT(\"key\" INT, b INT)",
        "CREATE TABLE kt(id INTEGER PRIMARY KEY, c keyed) STRICT",
        "INSERT INTO kt VALUES (1, struct_pack(1, 2))",
    ];
    let dependents: &[(&str, &str)] = &[
        (
            "CREATE INDEX i ON kt(struct_extract(c, '\"key\"'))",
            "index i",
        ),
        (
            "CREATE VIEW v AS SELECT struct_extract(c, '\"key\"') FROM kt",
            "view v",
        ),
        // The view names the field without the quotes that its name has.
        ("CREATE VIEW v AS SELECT c.\"key\" FROM kt", "view v"),
        ("CREATE VIEW v AS SELECT kt.c.key FROM kt", "view v"),
        (
            "CREATE TRIGGER tr AFTER INSERT ON kt BEGIN \
             SELECT struct_extract(new.c, 'KEY'); END",
            "trigger tr",
        ),
    ];
    for (dependent, owner) in dependents {
        let conn = memory_conn();
        run(&conn, KEYED);
        run(&conn, &[dependent]);
        for change in [
            "ALTER TYPE keyed RENAME FIELD \"key\" TO k",
            "ALTER TYPE keyed DROP FIELD \"key\"",
            "ALTER TYPE keyed DROP FIELD key",
        ] {
            let error = error_of(&conn, change);
            assert!(
                error.contains(owner) && error.contains("depends on it"),
                "{dependent}: {change}: {error}"
            );
        }
        run(&conn, &["ALTER TYPE keyed RENAME FIELD b TO bb"]);
    }
}

/// `DROP FIELD`, `RENAME FIELD` and `ALTER FIELD` of a field that another
/// process added, as the first statement of this process after the change.
/// And `IF EXISTS` and `IF NOT EXISTS`, which find nothing to do in the
/// schema that this process has and must still see the one of the file.
#[test]
fn a_process_that_was_open_before_changes_the_fields_of_another_process() {
    let (_dir, path) = temp_db("open_before_changes.db");
    let path = path.as_str();
    let db = open_with(path, multiprocess_opts());
    let conn = connect(&db);
    run(&conn, POINT);
    assert_eq!(rows(&conn, "SELECT count(*) FROM t"), ["2"]);

    run_in_another_process(path, "ALTER TYPE point ADD FIELD a INT");
    run(&conn, &["ALTER TYPE point DROP FIELD a"]);

    run_in_another_process(path, "ALTER TYPE point ADD FIELD b INT");
    run(&conn, &["ALTER TYPE point RENAME FIELD b TO bb"]);

    run_in_another_process(path, "ALTER TYPE point ADD FIELD c INT");
    run(&conn, &["ALTER TYPE point ALTER FIELD c TYPE INTEGER"]);

    run_in_another_process(path, "ALTER TYPE point ADD FIELD d INT");
    run(&conn, &["ALTER TYPE point DROP FIELD IF EXISTS d"]);

    run_in_another_process(path, "ALTER TYPE point DROP FIELD y");
    run(&conn, &["ALTER TYPE point ADD FIELD IF NOT EXISTS y TEXT"]);

    // The other process has the field already: nothing is added twice.
    run_in_another_process(path, "ALTER TYPE point ADD FIELD e INT");
    run(&conn, &["ALTER TYPE point ADD FIELD IF NOT EXISTS e TEXT"]);

    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        [
            "CREATE TYPE point AS STRUCT (x INT, DROPPED, DROPPED, bb INT, c INTEGER, DROPPED, \
          y TEXT, e INT)"
        ]
    );
    // A name that no process made is still an error, each time.
    for _ in 0..2 {
        assert_error(
            &conn,
            "ALTER TYPE point DROP FIELD nosuch",
            "no such field 'nosuch' in type point",
        );
    }
}

/// The limit that the README states: the checks of `ADD FIELD` and `DROP
/// FIELD` read the main database, the temporary database of the connection
/// that runs the statement, and the databases that it has attached. A key
/// in the temporary database of another connection is not seen, and then
/// holds a value in both forms.
#[test]
fn a_key_in_the_temporary_database_of_another_connection_is_not_seen() {
    let (_dir, path) = temp_db("temp_key.db");
    let db = open(&path);
    let altering = connect(&db);
    let other = connect(&db);
    run(&altering, POINT_ONLY);
    run(
        &other,
        &[
            "CREATE TEMP TABLE k(id INTEGER PRIMARY KEY, p point UNIQUE) STRICT",
            "INSERT INTO k VALUES (1, struct_pack(1, 'a'))",
        ],
    );
    // The connection that has the key is refused.
    assert_error(
        &other,
        "ALTER TYPE point ADD FIELD z INT",
        "key column p of table k compares whole values",
    );
    run(&altering, &["ALTER TYPE point ADD FIELD z INT"]);
    run(
        &other,
        &["INSERT INTO k VALUES (2, struct_pack(1, 'a', NULL))"],
    );
    assert_eq!(
        rows(&other, "SELECT id, hex(p) FROM k ORDER BY id"),
        ["1|03090F61", "2|04090F0061"]
    );
}

/// The other limit that the README states: a key that is made after `ADD
/// FIELD` takes the rows of both forms. The rows are written again first.
#[test]
fn a_key_that_is_made_after_a_change_needs_the_rows_written_again() {
    let conn = memory_conn();
    run(&conn, POINT_ONLY);
    run(
        &conn,
        &[
            "CREATE TABLE k(id INTEGER PRIMARY KEY, p point) STRICT",
            "INSERT INTO k VALUES (1, struct_pack(1, 'a'))",
            "ALTER TYPE point ADD FIELD z INT",
            "INSERT INTO k VALUES (2, struct_pack(1, 'a', NULL))",
            "CREATE UNIQUE INDEX both ON k(hex(p))",
        ],
    );
    assert_eq!(rows(&conn, "SELECT count(DISTINCT hex(p)) FROM k"), ["2"]);
    run(
        &conn,
        &[
            "DROP INDEX both",
            // struct_set() gives each row a value at each position up to the
            // field, so the rows of the old form get the new one.
            "UPDATE k SET p = struct_set(p, 'z', p.z)",
        ],
    );
    assert_eq!(rows(&conn, "SELECT count(DISTINCT hex(p)) FROM k"), ["1"]);
    assert_error(
        &conn,
        "CREATE UNIQUE INDEX one ON k(hex(p))",
        "UNIQUE constraint failed",
    );
}

/// A name of a column can have its table and its database before it. Such a
/// name is the column for the key check, in a key, in the WHERE of a partial
/// index and through a generated column.
#[test]
fn a_column_named_with_its_database_is_a_key() {
    const TABLE: &str = "CREATE TABLE k(id INTEGER PRIMARY KEY, p point, q point, n INT) STRICT";
    assert_refused_for_key(
        POINT_ONLY,
        &[
            (
                &[TABLE, "CREATE INDEX c ON k(n) WHERE main.k.p = main.k.q"],
                "index c on table k",
            ),
            (
                &[
                    TABLE,
                    "CREATE UNIQUE INDEX c ON k(n) WHERE main.k.p = struct_pack(1, 'a')",
                ],
                "index c on table k",
            ),
            (
                &[
                    TABLE,
                    "CREATE INDEX c ON k(n) WHERE hex(\"main\".\"K\".\"P\") > 'a'",
                ],
                "index c on table k",
            ),
            (
                &[
                    "CREATE TABLE k(id INTEGER PRIMARY KEY, arr point[], n INT) STRICT",
                    "CREATE INDEX c ON k(n) WHERE main.k.arr = main.k.arr",
                ],
                "index c on table k",
            ),
            (
                &[
                    "CREATE TABLE k(id INTEGER PRIMARY KEY, p point, \
                     g TEXT AS (hex(p)), n INT) STRICT",
                    "CREATE INDEX c ON k(n) WHERE main.k.g > 'a'",
                ],
                "index c on table k",
            ),
            // A column that has the name of its table: `k.k` is the column
            // `k` of the table, or the field `k` of the column. Such a name
            // counts as a use of the whole value.
            (
                &[
                    "CREATE TABLE k(k point, n INT) STRICT",
                    "CREATE INDEX c ON k(n) WHERE hex(k.k) > 'a'",
                ],
                "index c on table k",
            ),
        ],
    );
    // A field of such a name is a field, and the rowid is an integer.
    assert_allowed_for_key(
        POINT_ONLY,
        &[
            &[
                TABLE,
                "CREATE INDEX c ON k(n) WHERE struct_extract(main.k.p, 'x') > 0",
            ],
            &[TABLE, "CREATE INDEX c ON k(n) WHERE main.k.p IS NOT NULL"],
            &[
                "CREATE TABLE k(p point, n INT) STRICT",
                "CREATE INDEX c ON k(n) WHERE k.rowid > 0 AND main.k._rowid_ > 0 AND \"k\".\"OID\" > 0",
            ],
        ],
    );
}

/// A stored expression that names the field through a name with the table
/// and the database of the column depends on the field. When the change
/// were accepted, the table would take no write.
#[test]
fn a_field_of_a_column_named_with_its_database_has_dependents() {
    let schemas: &[(&[&str], &str)] = &[
        (
            &[
                "CREATE TABLE k(id INTEGER PRIMARY KEY, p point, n INT) STRICT",
                "CREATE INDEX c ON k(n) WHERE struct_extract(main.k.p, 'y') IS NOT NULL",
            ],
            "index c depends on it",
        ),
        (
            &["CREATE TABLE k(id INTEGER PRIMARY KEY, p point, n INT, \
                 CHECK (struct_extract(main.k.p, 'y') IS NOT NULL)) STRICT"],
            "a CHECK constraint in table k depends on it",
        ),
        (
            &["CREATE TABLE k(id INTEGER PRIMARY KEY, p point, n INT, \
                 CHECK (STRUCT_EXTRACT((\"main\".\"K\".\"P\"), 'Y') IS NOT NULL)) STRICT"],
            "a CHECK constraint in table k depends on it",
        ),
        (
            &["CREATE TABLE k(id INTEGER PRIMARY KEY, p point, n INT, \
                 CHECK (k.p.y IS NOT NULL)) STRICT"],
            "a CHECK constraint in table k depends on it",
        ),
    ];
    for (schema, owner) in schemas {
        let conn = memory_conn();
        run(&conn, POINT_ONLY);
        run(&conn, schema);
        for change in [
            "ALTER TYPE point RENAME FIELD y TO yy",
            "ALTER TYPE point DROP FIELD y",
        ] {
            let error = error_of(&conn, change);
            assert!(error.contains(owner), "{schema:?}: {change}: {error}");
        }
        run(
            &conn,
            &[
                "INSERT INTO k(id, p, n) VALUES (1, struct_pack(1, 'a'), 1)",
                // The other field has no dependent.
                "ALTER TYPE point RENAME FIELD x TO xx",
                "INSERT INTO k(id, p, n) VALUES (2, struct_pack(2, 'b'), 2)",
            ],
        );
        assert_eq!(rows(&conn, "SELECT count(*) FROM k"), ["2"]);
    }
}

/// The same for a table of an attached database, which an expression names
/// with the name of that database.
#[test]
fn a_column_named_with_an_attached_database_is_a_key_and_has_dependents() {
    let dir = TempDir::new().unwrap();
    let main = dir.path().join("main.db");
    let attached = dir.path().join("attached.db");
    let db = open_with(
        main.to_str().unwrap(),
        DatabaseOpts::new().with_attach(true),
    );
    let conn = connect(&db);
    run(&conn, POINT_ONLY);
    run(
        &conn,
        &[
            &format!("ATTACH '{}' AS aux", attached.display()),
            "CREATE TABLE aux.a(id INTEGER PRIMARY KEY, p point, n INT) STRICT",
            "CREATE INDEX aux.a_whole ON a(n) WHERE aux.a.p = aux.a.p",
        ],
    );
    assert_error(
        &conn,
        "ALTER TYPE point ADD FIELD z INT",
        "index a_whole on table a compares whole values",
    );
    run(
        &conn,
        &[
            "DROP INDEX aux.a_whole",
            "CREATE INDEX aux.a_y ON a(n) WHERE struct_extract(aux.a.p, 'y') IS NOT NULL",
        ],
    );
    assert_error(
        &conn,
        "ALTER TYPE point RENAME FIELD y TO yy",
        "index a_y depends on it",
    );
    run(
        &conn,
        &[
            "ALTER TYPE point ADD FIELD z INT",
            "INSERT INTO aux.a VALUES (1, struct_pack(1, 'a', 2), 1)",
        ],
    );
}

/// A temporary trigger can write a table of each database. `DROP FIELD`
/// finds the table as the trigger does: in the temporary database, then in
/// the main database, then in the attached ones.
#[test]
fn a_temp_trigger_that_writes_a_table_of_an_attached_database_is_checked() {
    let dir = TempDir::new().unwrap();
    let main = dir.path().join("main.db");
    let attached = dir.path().join("attached.db");
    let db = open_with(
        main.to_str().unwrap(),
        DatabaseOpts::new().with_attach(true),
    );
    let conn = connect(&db);
    run(&conn, POINT_ONLY);
    run(
        &conn,
        &[
            &format!("ATTACH '{}' AS aux", attached.display()),
            "CREATE TABLE src(id INTEGER PRIMARY KEY, n INT) STRICT",
            "CREATE TABLE aux.a(id INTEGER PRIMARY KEY, p point) STRICT",
            "CREATE TEMP TRIGGER tr AFTER INSERT ON src BEGIN \
             INSERT INTO a(p) VALUES (struct_pack(1, 'a')); END",
            "INSERT INTO src VALUES (1, 1)",
        ],
    );
    assert_error(
        &conn,
        "ALTER TYPE point DROP FIELD y",
        "trigger tr writes a struct_pack() that has a value at the position of the field",
    );
    run(&conn, &["INSERT INTO src VALUES (2, 2)"]);
    assert_eq!(rows(&conn, "SELECT count(*) FROM aux.a"), ["2"]);
    run(
        &conn,
        &[
            "DROP TRIGGER tr",
            "CREATE TEMP TRIGGER tr AFTER INSERT ON src BEGIN \
             INSERT INTO a(p) VALUES (struct_pack(1, NULL)); END",
            "ALTER TYPE point DROP FIELD y",
            "INSERT INTO src VALUES (3, 3)",
        ],
    );
    assert_eq!(rows(&conn, "SELECT count(*) FROM aux.a"), ["3"]);
}

/// The list of columns of an INSERT can name the rowid, which is no column
/// of the table. The values after it still belong to their columns.
#[test]
fn drop_field_checks_a_trigger_insert_that_names_the_rowid() {
    const TABLES: &[&str] = &[
        "CREATE TYPE point AS STRUCT(x INT, y TEXT)",
        "CREATE TABLE src(id INTEGER PRIMARY KEY, n INT) STRICT",
        "CREATE TABLE alias(id INTEGER PRIMARY KEY, p point) STRICT",
        "CREATE TABLE plain(k TEXT, p point) STRICT",
    ];
    for insert in [
        "INSERT INTO plain(_rowid_, p) VALUES (new.id, struct_pack(1, 'a'))",
        "INSERT INTO plain(p, rowid) VALUES (struct_pack(1, 'a'), new.id)",
        "INSERT INTO plain(OID, k, p) VALUES (new.id, 'k', struct_pack(1, 'a'))",
        "INSERT INTO alias(oid, p) VALUES (new.id, struct_pack(1, 'a'))",
        "INSERT INTO alias(\"rowid\", p) VALUES (new.id, struct_pack(1, 'a'))",
    ] {
        let conn = memory_conn();
        run(&conn, TABLES);
        run(
            &conn,
            &[
                &format!("CREATE TRIGGER tr AFTER INSERT ON src BEGIN {insert}; END"),
                "INSERT INTO src VALUES (1, 1)",
            ],
        );
        let error = error_of(&conn, "ALTER TYPE point DROP FIELD y");
        assert!(
            error.contains("trigger tr writes a struct_pack()"),
            "{insert}: {error}"
        );
        // The trigger still runs.
        run(&conn, &["INSERT INTO src VALUES (2, 2)"]);
        // The value at the other position is not at the position of y.
        run(&conn, &["ALTER TYPE point ADD FIELD z INT"]);
    }
    // A value that is NULL at the position refuses nothing.
    let conn = memory_conn();
    run(&conn, TABLES);
    run(
        &conn,
        &[
            "CREATE TRIGGER tr AFTER INSERT ON src BEGIN \
             INSERT INTO plain(_rowid_, p) VALUES (new.id, struct_pack(1, NULL)); END",
            "ALTER TYPE point DROP FIELD y",
            "INSERT INTO src VALUES (1, 1)",
        ],
    );
    assert_eq!(rows(&conn, "SELECT rowid, hex(p) FROM plain"), ["1|030900"]);
}

/// A foreign key compares the whole value of each of its columns with the
/// key of the other table. The parent key of a struct column can be a BLOB,
/// which no other check sees: after `ADD FIELD`, the child row that is
/// written again would not find its parent row.
#[test]
fn a_foreign_key_column_is_a_key_that_compares_whole_values() {
    assert_refused_for_key(
        &[
            "CREATE TYPE point AS STRUCT(x INT, y TEXT)",
            "CREATE TYPE line AS STRUCT(a point, n INT)",
            "CREATE TYPE shape AS UNION(pt point, n INT)",
            "CREATE DOMAIN place AS point",
        ],
        &[
            (
                &[
                    "CREATE TABLE parent(id BLOB PRIMARY KEY) STRICT",
                    "CREATE TABLE child(k INTEGER PRIMARY KEY, \
                     p point REFERENCES parent(id) ON DELETE CASCADE) STRICT",
                ],
                "foreign key column p of table child",
            ),
            (
                &[
                    "CREATE TABLE parent(a INT, id BLOB, PRIMARY KEY (a, id)) STRICT",
                    "CREATE TABLE child(k INTEGER PRIMARY KEY, a INT, p line, \
                     FOREIGN KEY (a, p) REFERENCES parent(a, id)) STRICT",
                ],
                "foreign key column p of table child",
            ),
            (
                &[
                    "CREATE TABLE parent(id BLOB PRIMARY KEY) STRICT",
                    "CREATE TABLE child(k INTEGER PRIMARY KEY, p shape REFERENCES parent) STRICT",
                ],
                "foreign key column p of table child",
            ),
            (
                &[
                    "CREATE TABLE parent(id BLOB PRIMARY KEY) STRICT",
                    "CREATE TABLE child(k INTEGER PRIMARY KEY, p place REFERENCES parent) STRICT",
                ],
                "foreign key column p of table child",
            ),
            // The parent column is no PRIMARY KEY and not UNIQUE.
            (
                &[
                    "CREATE TABLE parent(id INTEGER PRIMARY KEY, q point) STRICT",
                    "CREATE TABLE child(k INTEGER PRIMARY KEY, p BLOB REFERENCES parent(q)) STRICT",
                ],
                "column q of table parent, which a foreign key of table child references,",
            ),
            // The table references itself.
            (
                &["CREATE TABLE child(k BLOB PRIMARY KEY, p point REFERENCES child(k)) STRICT"],
                "foreign key column p of table child",
            ),
        ],
    );
    // A foreign key on other columns of the table refuses nothing.
    assert_allowed_for_key(
        POINT_ONLY,
        &[&[
            "CREATE TABLE parent(id BLOB PRIMARY KEY) STRICT",
            "CREATE TABLE child(k INTEGER PRIMARY KEY, p point, \
             b BLOB REFERENCES parent(id)) STRICT",
        ]],
    );
}

/// What the check prevents: with the field added, the row that the README
/// tells to write again has no parent row.
#[test]
fn a_struct_child_key_of_a_blob_parent_key_takes_no_field() {
    let conn = memory_conn();
    run(
        &conn,
        &[
            "PRAGMA foreign_keys = ON",
            "CREATE TYPE point AS STRUCT(x INT, y TEXT)",
            "CREATE TABLE parent(id BLOB PRIMARY KEY) STRICT",
            "CREATE TABLE child(k INTEGER PRIMARY KEY, \
             p point REFERENCES parent(id) ON DELETE CASCADE) STRICT",
            "INSERT INTO parent VALUES (struct_pack(1, 'a'))",
            "INSERT INTO child VALUES (1, struct_pack(1, 'a'))",
        ],
    );
    assert_error(
        &conn,
        "ALTER TYPE point ADD FIELD z INT",
        "foreign key column p of table child compares whole values",
    );
    assert_error(
        &conn,
        "ALTER TYPE point DROP FIELD y",
        "foreign key column p of table child compares whole values",
    );
    // The value of the child row is still the key of its parent row.
    run(&conn, &["UPDATE child SET p = struct_pack(p.x, p.y)"]);
    assert_eq!(rows(&conn, "PRAGMA foreign_key_check"), [] as [&str; 0]);
    run(&conn, &["DELETE FROM parent"]);
    assert_eq!(rows(&conn, "SELECT count(*) FROM child"), ["0"]);
}

/// A statement with `IF EXISTS` or `IF NOT EXISTS` that found nothing to do
/// when it was compiled still starts a transaction when it runs. So it is
/// compiled again when another process changed the type in between, and
/// then does its work, also in a transaction that has not read yet.
#[test]
fn a_prepared_statement_that_had_nothing_to_do_sees_a_change_of_another_process() {
    let (_dir, path) = temp_db("prepared_noop.db");
    let path = path.as_str();
    let db = open_with(path, multiprocess_opts());
    let conn = connect(&db);
    run(&conn, POINT);

    let mut add = conn
        .prepare("ALTER TYPE point ADD FIELD IF NOT EXISTS y TEXT")
        .unwrap();
    let mut drop = conn
        .prepare("ALTER TYPE point DROP FIELD IF EXISTS z")
        .unwrap();
    run_in_another_process(
        path,
        "ALTER TYPE point DROP FIELD y;ALTER TYPE point ADD FIELD z INT",
    );
    run(&conn, &["BEGIN"]);
    collect(&mut add).unwrap();
    run(&conn, &["COMMIT"]);
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, DROPPED, z INT, y TEXT)"]
    );
    collect(&mut drop).unwrap();
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, DROPPED, DROPPED, y TEXT)"]
    );
}

/// The same with a second connection of this process.
#[test]
fn a_prepared_statement_that_had_nothing_to_do_sees_a_later_change() {
    let (_dir, path) = temp_db("prepared_noop.db");
    let db = open(&path);
    let conn = connect(&db);
    let other = connect(&db);
    run(&conn, POINT);

    let mut add = conn
        .prepare("ALTER TYPE point ADD FIELD IF NOT EXISTS y TEXT")
        .unwrap();
    let mut drop = conn
        .prepare("ALTER TYPE point DROP FIELD IF EXISTS z")
        .unwrap();
    run(
        &other,
        &[
            "ALTER TYPE point DROP FIELD y",
            "ALTER TYPE point ADD FIELD z INT",
        ],
    );
    assert_eq!(
        rows(&other, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, DROPPED, z INT)"]
    );
    run(&conn, &["BEGIN"]);
    collect(&mut add).unwrap();
    run(&conn, &["COMMIT"]);
    assert_eq!(
        rows(&other, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, DROPPED, z INT, y TEXT)"]
    );
    collect(&mut drop).unwrap();
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT (x INT, DROPPED, DROPPED, y TEXT)"]
    );
}

/// A value whose type the check does not know can be a value of the type, so
/// a field of the name of such a value is a dependent. Only a value of
/// another struct or union type has another field of the name.
#[test]
fn a_field_of_a_value_of_an_unknown_type_is_a_dependent() {
    let conn = memory_conn();
    run(
        &conn,
        &[
            "CREATE TYPE point AS STRUCT(x INT, y TEXT)",
            "CREATE TYPE other AS STRUCT(x INT, y TEXT, w INT)",
            "CREATE TABLE k(id INTEGER PRIMARY KEY, p point, q point, o other, \
             CHECK (struct_extract(coalesce(p, q), 'y') IS NULL), \
             CHECK (struct_extract(o, 'x') IS NULL)) STRICT",
        ],
    );
    for change in [
        "ALTER TYPE point RENAME FIELD y TO yy",
        "ALTER TYPE point DROP FIELD y",
        // The value can also be one of this type.
        "ALTER TYPE other RENAME FIELD y TO yy",
    ] {
        assert_error(&conn, change, "a CHECK constraint in table k depends on it");
    }
    run(
        &conn,
        &[
            // `o` is a value of the other type, so its field is another one.
            "ALTER TYPE point RENAME FIELD x TO xx",
            "ALTER TYPE other RENAME FIELD w TO ww",
        ],
    );
    assert_error(
        &conn,
        "ALTER TYPE other RENAME FIELD x TO xx",
        "a CHECK constraint in table k depends on it",
    );
}

/// A word that gives a position in other dialects is refused as one only
/// after the type of the field. Alone it is the name of a type, and the
/// statement says that there is no such type.
#[test]
fn a_position_word_alone_is_the_name_of_a_type() {
    let conn = point_conn();
    for word in ["first", "FIRST", "before", "after"] {
        assert_error(
            &conn,
            &format!("ALTER TYPE point ADD FIELD f {word}"),
            &format!("unknown datatype for field f of type point: \"{word}\""),
        );
    }
    for statement in [
        "ALTER TYPE point ADD FIELD g INT FIRST",
        "ALTER TYPE point ADD FIELD g first FIRST",
        "ALTER TYPE point ADD FIELD g DOUBLE PRECISION after x",
    ] {
        assert_error(
            &conn,
            statement,
            "FIRST, BEFORE and AFTER are not supported",
        );
    }
    // The checks of the field come first.
    assert_error(
        &conn,
        "ALTER TYPE point ADD FIELD x INT FIRST",
        "field x of type point already exists",
    );
    assert_eq!(
        rows(&conn, TYPE_OF_POINT),
        ["CREATE TYPE point AS STRUCT(x INT, y TEXT)"]
    );
}

/// The expressions of a table of the temporary database and of an attached
/// database are checked as the expressions of a table of the main database
/// are: with the types of their columns.
#[test]
fn the_expressions_of_a_temporary_and_of_an_attached_table_are_checked() {
    let dir = TempDir::new().unwrap();
    let main = dir.path().join("main.db");
    let attached = dir.path().join("attached.db");
    for (create, database) in [
        ("CREATE TEMP TABLE k", "temp"),
        ("CREATE TABLE aux.k", "aux"),
    ] {
        let _ = std::fs::remove_file(&main);
        let db = open_with(
            main.to_str().unwrap(),
            DatabaseOpts::new().with_attach(true),
        );
        let conn = connect(&db);
        run(
            &conn,
            &[
                "CREATE TYPE point AS STRUCT(x INT, y TEXT)",
                "CREATE TYPE other AS STRUCT(x INT, y TEXT)",
                &format!("ATTACH '{}' AS aux", attached.display()),
                &format!(
                    "{create}(id INTEGER PRIMARY KEY, p point, o other, n INT, \
                     g TEXT AS (hex(struct_extract(p, 'x'))), \
                     CHECK (struct_extract(k.p, 'y') IS NOT NULL), \
                     CHECK (struct_extract(o, 'y') IS NOT NULL)) STRICT"
                ),
            ],
        );
        assert_error(
            &conn,
            "ALTER TYPE point RENAME FIELD y TO yy",
            "a CHECK constraint in table k depends on it",
        );
        assert_error(
            &conn,
            "ALTER TYPE point DROP FIELD x",
            "generated column g in table k depends on it",
        );
        // The field of this name of the other type has no dependent.
        run(&conn, &["ALTER TYPE other RENAME FIELD x TO xx"]);
        run(
            &conn,
            &[&format!(
                "CREATE INDEX {database}.k_whole ON k(n) WHERE {database}.k.p = k.p"
            )],
        );
        assert_error(
            &conn,
            "ALTER TYPE point ADD FIELD z INT",
            "index k_whole on table k compares whole values",
        );
        run(
            &conn,
            &[
                &format!("DROP INDEX {database}.k_whole"),
                &format!(
                    "CREATE INDEX {database}.k_null ON k(n) WHERE k.rowid > 0 AND k.g IS NOT NULL"
                ),
                "ALTER TYPE point ADD FIELD z INT",
                &format!(
                    "INSERT INTO {database}.k(id, p, o, n) \
                     VALUES (1, struct_pack(1, 'a', 2), struct_pack(1, 'b'), 1)"
                ),
                &format!("DROP TABLE {database}.k"),
            ],
        );
    }
}
