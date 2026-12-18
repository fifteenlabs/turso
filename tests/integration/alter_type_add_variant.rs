//! `ALTER TYPE ... ADD VARIANT` on a union type, with a dialect that has
//! custom types.

use std::sync::Arc;
use tempfile::TempDir;
use turso_core::ast::TypeParam;
use turso_core::dialect::Dialect;
use turso_core::schema::SchemaBuilder;
use turso_core::types::{Order, Type};
use turso_core::{
    ConnectOpts, Connection, Database, DatabaseOpts, MemoryIO, OpenFlags, PlatformIO, SessionRole,
    Statement, Value, IO,
};
use turso_sqlite::SqliteDialect;

pub(super) struct CustomTypesDialect;

#[turso_macros::delegate(to = turso_sqlite::SqliteDialect)]
impl Dialect for CustomTypesDialect {
    fn name(&self) -> &'static str {
        "custom-types"
    }

    fn parse(&self, sql: &str) -> turso_core::Result<(Option<turso_core::ast::Cmd>, usize)> {
        SqliteDialect.parse_internal(sql)
    }

    fn requires_custom_types(&self) -> bool {
        true
    }
}

/// [CustomTypesDialect] with the type `payload_param`.
struct ParamTypeDialect;

#[turso_macros::delegate(to = CustomTypesDialect)]
impl Dialect for ParamTypeDialect {
    fn name(&self) -> &'static str {
        "custom-types-param"
    }

    fn schema_builder(&self, enable_custom_types: bool) -> turso_core::Result<SchemaBuilder> {
        turso_core::schema::builtin::schema_builder(self.ident_rules(), enable_custom_types)?
            .builtin_type(&PayloadParam)
    }
}

/// A type that takes each value as a `payload`. CREATE TYPE cannot make a
/// type with a parameter, so the dialect adds this type.
#[derive(Debug)]
struct PayloadParam;

impl Type for PayloadParam {
    fn name(&self) -> &str {
        "payload_param"
    }

    fn params(&self) -> Vec<TypeParam> {
        vec![TypeParam {
            name: "value".to_string(),
            ty: Some("payload".to_string()),
        }]
    }

    fn base(&self) -> &str {
        "blob"
    }

    fn order(&self) -> Order {
        Order::Stored
    }
}

pub(super) fn open_dialect(
    path: &str,
    opts: DatabaseOpts,
    dialect: Arc<dyn Dialect>,
) -> Arc<Database> {
    let io: Arc<dyn IO> = if path == ":memory:" {
        Arc::new(MemoryIO::new())
    } else {
        Arc::new(PlatformIO::new().unwrap())
    };
    Database::open_file_with_flags(io, path, OpenFlags::default(), opts, None, dialect).unwrap()
}

pub(super) fn open_with(path: &str, opts: DatabaseOpts) -> Arc<Database> {
    open_dialect(path, opts, Arc::new(CustomTypesDialect))
}

pub(super) fn open(path: &str) -> Arc<Database> {
    open_with(path, DatabaseOpts::new())
}

/// A connection to a new database in memory.
pub(super) fn memory_conn() -> Arc<Connection> {
    connect(&open(":memory:"))
}

/// The path of a database file `name` in a new directory. The directory is
/// removed when the first value is dropped.
pub(super) fn temp_db(name: &str) -> (TempDir, String) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(name).to_str().unwrap().to_string();
    (dir, path)
}

pub(super) fn connect(db: &Arc<Database>) -> Arc<Connection> {
    db.connect(ConnectOpts::new(SessionRole::Superuser))
        .unwrap()
}

pub(super) fn run(conn: &Arc<Connection>, statements: &[&str]) {
    for sql in statements {
        conn.execute(sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

pub(super) fn error_of(conn: &Arc<Connection>, sql: &str) -> String {
    match try_rows(conn, sql) {
        Ok(rows) => panic!("{sql} did not fail: {rows:?}"),
        Err(error) => error.to_string(),
    }
}

pub(super) fn show(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Blob(bytes) => bytes.iter().map(|byte| format!("{byte:02X}")).collect(),
        other => other.to_string(),
    }
}

pub(super) fn collect(statement: &mut Statement) -> turso_core::Result<Vec<String>> {
    let mut rows = Vec::new();
    statement.run_with_row_callback(|row| {
        rows.push(row.get_values().map(show).collect::<Vec<_>>().join("|"));
        Ok(())
    })?;
    Ok(rows)
}

pub(super) fn try_rows(conn: &Arc<Connection>, sql: &str) -> turso_core::Result<Vec<String>> {
    collect(&mut conn.prepare(sql)?)
}

/// Each row of the result as one text, with `|` between the columns and a
/// blob in hexadecimal.
pub(super) fn rows(conn: &Arc<Connection>, sql: &str) -> Vec<String> {
    try_rows(conn, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
}

/// The next row of a statement that the test steps by hand.
pub(super) fn next_row(statement: &mut Statement) -> Option<String> {
    statement
        .run_one_step_blocking(|| Ok(()), || Ok(()))
        .unwrap()
        .map(|row| row.get_values().map(show).collect::<Vec<_>>().join("|"))
}

const PAYLOAD: &[&str] = &[
    "CREATE TYPE payload AS UNION(n INT, s TEXT)",
    "CREATE TABLE t(id INTEGER PRIMARY KEY, p payload) STRICT",
    "CREATE INDEX t_tag ON t(union_tag(p))",
    "INSERT INTO t VALUES (1, union_value('n', 7))",
    "INSERT INTO t VALUES (2, union_value('s', 'two'))",
];

const ROWS_OF_T: &str = "SELECT id, union_tag(p), hex(p) FROM t ORDER BY id";

const TYPE_OF_PAYLOAD: &str = "SELECT sql FROM __turso_internal_types WHERE name = 'payload'";

pub(super) const TYPES: &str = "SELECT name, sql FROM __turso_internal_types ORDER BY name";

#[test]
fn add_variant_takes_the_next_position_and_keeps_the_stored_values() {
    let conn = memory_conn();
    run(&conn, PAYLOAD);
    let before = rows(&conn, ROWS_OF_T);
    assert_eq!(before, ["1|n|00020107", "2|s|01021374776F"]);

    run(
        &conn,
        &[
            "ALTER TYPE payload ADD VARIANT b BLOB",
            "alter type PAYLOAD add variant r real",
        ],
    );
    assert_eq!(
        rows(&conn, TYPE_OF_PAYLOAD),
        ["CREATE TYPE payload AS UNION (n INT, s TEXT, b BLOB, r real)"]
    );
    assert_eq!(rows(&conn, ROWS_OF_T), before);

    run(
        &conn,
        &[
            "INSERT INTO t VALUES (3, union_value('b', x'0102'))",
            "INSERT INTO t VALUES (4, union_value('r', 1.5))",
            "INSERT INTO t VALUES (5, union_value('n', 8))",
        ],
    );
    // The first byte of a value is the position of its variant.
    assert_eq!(
        rows(&conn, ROWS_OF_T),
        [
            "1|n|00020107",
            "2|s|01021374776F",
            "3|b|0202100102",
            "4|r|0302073FF8000000000000",
            "5|n|00020108",
        ]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT id, p.n, p.s, hex(p.b), union_extract(p, 'r') FROM t ORDER BY id"
        ),
        [
            "1|7|NULL||NULL",
            "2|NULL|two||NULL",
            "3|NULL|NULL|0102|NULL",
            "4|NULL|NULL||1.5",
            "5|8|NULL||NULL",
        ]
    );
    // The index on the name of the variant has the new rows and is used.
    assert_eq!(
        rows(&conn, "SELECT id FROM t WHERE union_tag(p) = 'b'"),
        ["3"]
    );
    let plan = rows(
        &conn,
        "EXPLAIN QUERY PLAN SELECT id FROM t WHERE union_tag(p) = 'b'",
    );
    assert!(plan[0].contains("USING INDEX t_tag"), "{plan:?}");
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
}

#[test]
fn add_variant_refuses_what_it_cannot_add() {
    let conn = memory_conn();
    run(&conn, PAYLOAD);
    run(
        &conn,
        &[
            "CREATE TYPE point AS STRUCT(x INT, y INT)",
            "CREATE TYPE mood AS ENUM ('sad', 'ok')",
            "CREATE DOMAIN positive AS integer CHECK (value > 0)",
            "CREATE DOMAIN payload_domain AS payload",
            "CREATE TYPE holder AS STRUCT(id INT, p payload)",
            "CREATE TYPE outer_u AS UNION(wrapped payload, k INT)",
            "CREATE TYPE far AS STRUCT(o outer_u)",
        ],
    );
    let before = rows(&conn, TYPES);
    for (sql, expected) in [
        (
            "ALTER TYPE nosuch ADD VARIANT x INT",
            "no such type: nosuch",
        ),
        // A type of SQLite is not in the table of types.
        (
            "ALTER TYPE integer ADD VARIANT x INT",
            "no such type: integer",
        ),
        (
            "ALTER TYPE positive ADD VARIANT x INT",
            "cannot add a variant to type positive: it is a domain, not a union",
        ),
        (
            "ALTER TYPE payload_domain ADD VARIANT x INT",
            "cannot add a variant to type payload_domain: it is a domain, not a union",
        ),
        (
            "ALTER TYPE point ADD VARIANT x INT",
            "cannot add a variant to type point: it is a struct, not a union",
        ),
        (
            "ALTER TYPE mood ADD VARIANT x INT",
            "cannot add a variant to type mood: it is an enum, not a union",
        ),
        (
            "ALTER TYPE payload ADD VARIANT n TEXT",
            "variant n of type payload already exists",
        ),
        (
            "ALTER TYPE payload ADD VARIANT N INT",
            "variant N of type payload already exists",
        ),
        (
            "ALTER TYPE payload ADD VARIANT \"s\" INT",
            "variant s of type payload already exists",
        ),
        (
            "ALTER TYPE payload ADD VARIANT x nosuch",
            "unknown datatype for variant x of type payload: \"nosuch\"",
        ),
        (
            "ALTER TYPE payload ADD VARIANT x INT[]",
            "the type of variant x cannot be an array",
        ),
        (
            "ALTER TYPE payload ADD VARIANT x point[]",
            "the type of variant x cannot be an array",
        ),
        (
            "ALTER TYPE payload ADD VARIANT x VARCHAR(3)",
            "the type of variant x cannot have parameters",
        ),
        (
            "ALTER TYPE payload ADD VARIANT x payload",
            "the type of variant x cannot hold a value of type payload itself: payload",
        ),
        (
            "ALTER TYPE payload ADD VARIANT x payload_domain",
            "the type of variant x cannot hold a value of type payload itself: payload_domain",
        ),
        (
            "ALTER TYPE payload ADD VARIANT x holder",
            "the type of variant x cannot hold a value of type payload itself: holder",
        ),
        (
            "ALTER TYPE payload ADD VARIANT x far",
            "the type of variant x cannot hold a value of type payload itself: far",
        ),
        // The other statements of ALTER TYPE are for an enum type.
        (
            "ALTER TYPE payload ADD VALUE 'x'",
            "type payload is not an enum",
        ),
        (
            "ALTER TYPE payload RENAME VALUE 'n' TO 'm'",
            "type payload is not an enum",
        ),
        // A variant can only be added after the others.
        ("ALTER TYPE payload DROP VARIANT n", "syntax error"),
        ("ALTER TYPE payload RENAME VARIANT n TO m", "expected VALUE"),
        (
            "ALTER TYPE payload ADD VARIANT x INT, y INT",
            "syntax error",
        ),
        ("ALTER TYPE payload ADD VARIANT x", "expected type"),
    ] {
        let error = error_of(&conn, sql);
        assert!(error.contains(expected), "{sql}: {error}");
        assert_eq!(rows(&conn, TYPES), before, "{sql}");
    }
    assert_eq!(rows(&conn, ROWS_OF_T).len(), 2);
}

/// A type can hold the union type as the type of its parameter. No
/// statement makes such a type after the union type, so the test opens the
/// database again with a dialect that has one.
#[test]
fn add_variant_refuses_a_type_that_holds_the_union_as_a_parameter() {
    let (_dir, path) = temp_db("param.db");
    run(&connect(&open(&path)), PAYLOAD);
    let db = open_dialect(&path, DatabaseOpts::new(), Arc::new(ParamTypeDialect));
    let conn = connect(&db);
    let error = error_of(&conn, "ALTER TYPE payload ADD VARIANT x payload_param");
    assert!(
        error.contains(
            "the type of variant x cannot hold a value of type payload itself: payload_param"
        ),
        "{error}"
    );
    assert_eq!(
        rows(&conn, TYPE_OF_PAYLOAD),
        ["CREATE TYPE payload AS UNION(n INT, s TEXT)"]
    );
}

#[test]
fn if_not_exists_adds_only_a_name_that_the_type_does_not_have() {
    let conn = memory_conn();
    run(&conn, PAYLOAD);
    run(
        &conn,
        &[
            // The type of the variant is not compared: the name decides.
            "ALTER TYPE payload ADD VARIANT IF NOT EXISTS n BLOB",
            "ALTER TYPE payload ADD VARIANT IF NOT EXISTS S BLOB",
            "ALTER TYPE payload ADD VARIANT IF NOT EXISTS b BLOB",
            "ALTER TYPE payload ADD VARIANT IF NOT EXISTS b BLOB",
        ],
    );
    assert_eq!(
        rows(&conn, TYPE_OF_PAYLOAD),
        ["CREATE TYPE payload AS UNION (n INT, s TEXT, b BLOB)"]
    );
    // The type must still be a union, and the new type must still exist.
    let error = error_of(&conn, "ALTER TYPE nosuch ADD VARIANT IF NOT EXISTS n INT");
    assert!(error.contains("no such type: nosuch"), "{error}");
    let error = error_of(
        &conn,
        "ALTER TYPE payload ADD VARIANT IF NOT EXISTS x nosuch",
    );
    assert!(error.contains("unknown datatype"), "{error}");
}

/// The statement writes the stored statement of the type again from its
/// syntax tree. A name that CREATE TYPE stored with quotes keeps them, so
/// the variants that the type had keep their names.
#[test]
fn add_variant_keeps_the_stored_names_of_the_variants() {
    let conn = memory_conn();
    run(
        &conn,
        &[
            "CREATE TYPE point AS STRUCT(x INT, y INT)",
            "CREATE TYPE u AS UNION(a INT, \"b c\" TEXT, key BLOB, p \"point\")",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, c u) STRICT",
            "INSERT INTO t VALUES (1, union_value('\"b c\"', 'x'))",
            "INSERT INTO t VALUES (2, union_value('\"key\"', x'01'))",
            "ALTER TYPE u ADD VARIANT d INT",
            "ALTER TYPE u ADD VARIANT \"quoted\" \"point\"",
            "ALTER TYPE u ADD VARIANT Mixed TEXT",
            "INSERT INTO t VALUES (3, union_value('d', 5))",
            "INSERT INTO t VALUES (4, union_value('quoted', struct_pack(1, 2)))",
            "INSERT INTO t VALUES (5, union_value('mixed', 'm'))",
        ],
    );
    let stored = "CREATE TYPE u AS UNION (a INT, \"b c\" TEXT, \"key\" BLOB, p \"\"\"point\"\"\", \
                  d INT, quoted point, Mixed TEXT)";
    assert_eq!(
        rows(
            &conn,
            "SELECT sql FROM __turso_internal_types WHERE name = 'u'"
        ),
        [stored]
    );
    assert_eq!(
        rows(&conn, "SELECT id, union_tag(c) FROM t ORDER BY id"),
        ["1|\"b c\"", "2|\"key\"", "3|d", "4|quoted", "5|Mixed"]
    );
    // A name is the same name with and without quotes and in another case.
    for sql in [
        "ALTER TYPE u ADD VARIANT \"b c\" INT",
        "ALTER TYPE u ADD VARIANT key INT",
        "ALTER TYPE u ADD VARIANT \"KEY\" INT",
        "ALTER TYPE u ADD VARIANT \"D\" INT",
        "ALTER TYPE u ADD VARIANT mixed INT",
    ] {
        let error = error_of(&conn, sql);
        assert!(error.contains("already exists"), "{sql}: {error}");
    }
}

/// The schema keeps the quotes of a variant whose name is stored with
/// quotes: CREATE TYPE makes the variant `key` with the name `"key"`. A
/// variant cannot be renamed or dropped, so ADD VARIANT refuses a name that
/// would get quotes: a keyword, a name with other characters than letters,
/// digits and `_`, and the empty name.
#[test]
fn add_variant_refuses_a_name_that_is_stored_with_quotes() {
    let conn = memory_conn();
    run(&conn, PAYLOAD);
    let before = rows(&conn, TYPE_OF_PAYLOAD);
    for name in [
        "key",
        "first",
        "last",
        "action",
        "row",
        "match",
        "view",
        "filter",
        "range",
        "window",
        "query",
        "plan",
        "database",
        "column",
        "left",
        "right",
        "full",
        "offset",
        "replace",
        "like",
        "Key",
        "\"key\"",
        "`key`",
        "\"select\"",
        "\"table\"",
        "É",
        "\"b c\"",
        "\"\"",
        "\"1a\"",
        "\"a\"\"b\"",
        "\"a)\"",
        "\"a--\"",
        "\"x INT, y\"",
    ] {
        let sql = format!("ALTER TYPE payload ADD VARIANT {name} INT");
        let error = error_of(&conn, &sql);
        assert!(
            error.contains("the name is a keyword or needs quotes"),
            "{sql}: {error}"
        );
        assert_eq!(rows(&conn, TYPE_OF_PAYLOAD), before, "{sql}");
    }
    // A name that needs no quotes can be written with them.
    run(
        &conn,
        &[
            "ALTER TYPE payload ADD VARIANT \"google_contact\" TEXT",
            "ALTER TYPE payload ADD VARIANT `Other_2` TEXT",
            "INSERT INTO t VALUES (3, union_value('google_contact', 'g'))",
            "INSERT INTO t VALUES (4, union_value('other_2', 'o'))",
        ],
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT id, p.google_contact, p.other_2 FROM t WHERE union_tag(p) IN \
             ('google_contact', 'Other_2') ORDER BY id"
        ),
        ["3|g|NULL", "4|NULL|o"]
    );
}

/// The row of a type has the name that CREATE TYPE stored. The statement
/// finds the type when its name is written with quotes or in another case,
/// and it must then change the row of the type and not add a second row.
#[test]
fn a_quoted_type_name_changes_the_row_of_the_type() {
    let (_dir, path) = temp_db("quoted.db");
    let path = path.as_str();
    let payload =
        "payload|CREATE TYPE payload AS UNION (n INT, s TEXT, q1 INT, q2 INT, q3 INT, q4 INT)";
    {
        let db = open(path);
        let conn = connect(&db);
        run(&conn, PAYLOAD);
        run(
            &conn,
            &[
                "CREATE TYPE Mood AS ENUM ('sad', 'ok')",
                "ALTER TYPE \"payload\" ADD VARIANT q1 INT",
                "ALTER TYPE `payload` ADD VARIANT q2 INT",
                "ALTER TYPE \"PAYLOAD\" ADD VARIANT q3 INT",
                "ALTER TYPE Payload ADD VARIANT q4 INT",
                "ALTER TYPE \"mood\" ADD VALUE 'good'",
                "ALTER TYPE `MOOD` ADD VALUE 'great'",
                "ALTER TYPE \"Mood\" RENAME VALUE 'sad' TO 'bad'",
                "INSERT INTO t VALUES (3, union_value('q4', 4))",
            ],
        );
        // The parser has no name in brackets or in single quotes here.
        for sql in [
            "ALTER TYPE [payload] ADD VARIANT q5 INT",
            "ALTER TYPE 'payload' ADD VARIANT q5 INT",
            "ALTER TYPE [mood] ADD VALUE 'x'",
        ] {
            let error = error_of(&conn, sql);
            assert!(error.contains("syntax error"), "{sql}: {error}");
        }
        let stored = rows(&conn, TYPES);
        assert_eq!(stored.len(), 2, "{stored:?}");
        assert!(
            stored[0].starts_with(
                "mood|CREATE TYPE Mood AS ENUM ('bad' = 1, 'ok' = 2, 'good' = 3, 'great' = 4)"
            ),
            "{stored:?}"
        );
        assert_eq!(stored[1], payload);
        conn.close().unwrap();
    }
    let db = open(path);
    let conn = connect(&db);
    let stored = rows(&conn, TYPES);
    assert_eq!(stored.len(), 2, "{stored:?}");
    assert_eq!(stored[1], payload);
    assert_eq!(
        rows(&conn, "SELECT id, union_tag(p) FROM t ORDER BY id"),
        ["1|n", "2|s", "3|q4"]
    );
    run(&conn, &["INSERT INTO t VALUES (4, union_value('q1', 1))"]);
}

/// DROP TYPE finds the type when its name is written with quotes or in
/// another case, and it must then remove the row of the type. A row that
/// stays brings the type back when the database is opened again.
#[test]
fn drop_type_with_a_quoted_name_removes_the_row_of_the_type() {
    let (_dir, path) = temp_db("dropped.db");
    let path = path.as_str();
    {
        let db = open(path);
        let conn = connect(&db);
        run(
            &conn,
            &[
                "CREATE TYPE payload AS UNION(n INT, s TEXT)",
                "CREATE TYPE Mood AS ENUM ('sad', 'ok')",
                "CREATE TYPE point AS STRUCT(x INT, y INT)",
                "CREATE DOMAIN positive AS integer CHECK (value > 0)",
                "DROP TYPE \"PAYLOAD\"",
                "DROP TYPE `mood`",
                "DROP TYPE \"point\"",
                "DROP DOMAIN \"Positive\"",
            ],
        );
        assert_eq!(rows(&conn, TYPES), Vec::<String>::new());
        conn.close().unwrap();
    }
    // A type that was dropped does not come back.
    let db = open(path);
    let conn = connect(&db);
    assert_eq!(rows(&conn, TYPES), Vec::<String>::new());
    run(&conn, &["CREATE TYPE payload AS UNION(z INT)"]);
    assert_eq!(
        rows(&conn, TYPES),
        ["payload|CREATE TYPE payload AS UNION(z INT)"]
    );
}

/// CREATE TYPE stores a quoted name with a second pair of quotes, so the
/// type `"my u"` has the name `"my u"` with the quotes in it. ALTER TYPE
/// and DROP TYPE find it by this name, as they did before ADD VARIANT.
#[test]
fn a_type_that_was_created_with_a_quoted_name_has_the_quotes_in_its_name() {
    let conn = memory_conn();
    run(&conn, &["CREATE TYPE \"my u\" AS UNION(a INT)"]);
    for sql in [
        "ALTER TYPE \"my u\" ADD VARIANT b INT",
        "DROP TYPE \"my u\"",
    ] {
        let error = error_of(&conn, sql);
        assert!(error.contains("my u"), "{sql}: {error}");
    }
    run(&conn, &["ALTER TYPE \"\"\"my u\"\"\" ADD VARIANT b INT"]);
    assert_eq!(
        rows(&conn, TYPES),
        ["\"my u\"|CREATE TYPE \"\"\"my u\"\"\" AS UNION (a INT, b INT)"]
    );
    run(&conn, &["DROP TYPE \"\"\"my u\"\"\""]);
    assert_eq!(rows(&conn, TYPES), Vec::<String>::new());
}

#[test]
fn sqlite_dialect_refuses_add_variant() {
    let db = open_dialect(":memory:", DatabaseOpts::new(), Arc::new(SqliteDialect));
    let conn = connect(&db);
    let error = error_of(&conn, "ALTER TYPE payload ADD VARIANT b BLOB");
    assert!(error.contains("not supported in SQLite mode"), "{error}");
}

/// A statement that was compiled before the type got a variant has the old
/// names of the variants. The schema cookie changes, so the statement is
/// compiled again when it next starts.
#[test]
fn a_statement_compiled_before_add_variant_knows_the_new_variant() {
    let (_dir, path) = temp_db("statements.db");
    let db = open(&path);
    let conn = connect(&db);
    let other = connect(&db);
    run(&conn, PAYLOAD);

    let tags_sql = "SELECT id, union_tag(p), p.n FROM t ORDER BY id";
    let mut tags = conn.prepare(tags_sql).unwrap();
    let mut insert = conn
        .prepare("INSERT INTO t VALUES (?, union_value('n', ?))")
        .unwrap();
    let mut other_tags = other.prepare(tags_sql).unwrap();
    let mut other_insert = other
        .prepare("INSERT INTO t VALUES (?, union_value('s', ?))")
        .unwrap();
    assert_eq!(collect(&mut tags).unwrap(), ["1|n|7", "2|s|NULL"]);
    assert_eq!(collect(&mut other_tags).unwrap(), ["1|n|7", "2|s|NULL"]);
    tags.reset().unwrap();
    other_tags.reset().unwrap();

    run(
        &conn,
        &[
            "ALTER TYPE payload ADD VARIANT b BLOB",
            "INSERT INTO t VALUES (3, union_value('b', x'01'))",
        ],
    );

    let expected = ["1|n|7", "2|s|NULL", "3|b|NULL"];
    assert_eq!(collect(&mut tags).unwrap(), expected);
    assert_eq!(collect(&mut other_tags).unwrap(), expected);
    insert
        .bind_at(1.try_into().unwrap(), Value::from_i64(4))
        .unwrap();
    insert
        .bind_at(2.try_into().unwrap(), Value::from_i64(40))
        .unwrap();
    insert.run_ignore_rows().unwrap();
    other_insert
        .bind_at(1.try_into().unwrap(), Value::from_i64(5))
        .unwrap();
    other_insert
        .bind_at(2.try_into().unwrap(), Value::build_text("five"))
        .unwrap();
    other_insert.run_ignore_rows().unwrap();
    // The other connection writes the new variant too.
    run(
        &other,
        &["INSERT INTO t VALUES (6, union_value('b', x'02'))"],
    );
    assert_eq!(
        rows(&conn, ROWS_OF_T),
        [
            "1|n|00020107",
            "2|s|01021374776F",
            "3|b|02020E01",
            "4|n|00020128",
            "5|s|01021566697665",
            "6|b|02020E02",
        ]
    );
    assert_eq!(rows(&other, ROWS_OF_T), rows(&conn, ROWS_OF_T));
}

/// A statement that has returned some of its rows cannot be compiled again.
/// On the connection that changes the type, such a statement can come to a
/// value of the new variant, for which it has no name. It fails there. It
/// does not return a wrong name.
#[test]
fn a_statement_in_progress_fails_at_a_value_of_the_new_variant() {
    let (_dir, path) = temp_db("in_progress.db");
    let db = open(&path);
    let conn = connect(&db);
    let other = connect(&db);
    run(&conn, PAYLOAD);

    let tags_sql = "SELECT id, union_tag(p) FROM t ORDER BY id";
    let mut same = conn.prepare(tags_sql).unwrap();
    let mut snapshot = other.prepare(tags_sql).unwrap();
    assert_eq!(next_row(&mut same).as_deref(), Some("1|n"));
    assert_eq!(next_row(&mut snapshot).as_deref(), Some("1|n"));

    run(
        &conn,
        &[
            "ALTER TYPE payload ADD VARIANT b BLOB",
            "INSERT INTO t VALUES (3, union_value('b', x'01'))",
        ],
    );

    assert_eq!(next_row(&mut same).as_deref(), Some("2|s"));
    let error = same
        .run_one_step_blocking(|| Ok(()), || Ok(()))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("union value has variant number 2, but the statement knows only 2 variants"),
        "{error}"
    );
    drop(same);
    // The statement of the other connection reads the rows of the time when
    // it started, which have no value of the new variant.
    assert_eq!(next_row(&mut snapshot).as_deref(), Some("2|s"));
    assert_eq!(next_row(&mut snapshot), None);
    drop(snapshot);

    let expected = ["1|n", "2|s", "3|b"];
    assert_eq!(rows(&conn, tags_sql), expected);
    assert_eq!(rows(&other, tags_sql), expected);
}

#[test]
fn rollback_removes_the_variant() {
    let (_dir, path) = temp_db("rollback.db");
    let db = open(&path);
    let conn = connect(&db);
    let other = connect(&db);
    run(&conn, PAYLOAD);
    let before = rows(&conn, ROWS_OF_T);
    let type_before = rows(&conn, TYPE_OF_PAYLOAD);
    let tags_sql = "SELECT id, union_tag(p) FROM t ORDER BY id";
    let mut tags = conn.prepare(tags_sql).unwrap();
    let mut insert = conn
        .prepare("INSERT INTO t VALUES (?, union_value('n', ?))")
        .unwrap();
    assert_eq!(collect(&mut tags).unwrap(), ["1|n", "2|s"]);
    tags.reset().unwrap();

    run(
        &conn,
        &[
            "BEGIN",
            "ALTER TYPE payload ADD VARIANT b BLOB",
            "INSERT INTO t VALUES (3, union_value('b', x'01'))",
        ],
    );
    // In the transaction, the statement that was compiled before it reads
    // the new variant.
    assert_eq!(collect(&mut tags).unwrap(), ["1|n", "2|s", "3|b"]);
    tags.reset().unwrap();
    assert_eq!(
        rows(&conn, TYPE_OF_PAYLOAD),
        ["CREATE TYPE payload AS UNION (n INT, s TEXT, b BLOB)"]
    );
    // The other connection does not see a change that is not committed.
    assert_eq!(rows(&other, ROWS_OF_T), before);
    let error = error_of(&other, "SELECT p.b FROM t");
    assert!(error.contains("no such variant 'b'"), "{error}");
    run(&conn, &["ROLLBACK"]);

    for conn in [&conn, &other] {
        assert_eq!(rows(conn, TYPE_OF_PAYLOAD), type_before);
        assert_eq!(rows(conn, ROWS_OF_T), before);
        let error = error_of(conn, "INSERT INTO t VALUES (3, union_value('b', x'01'))");
        assert!(error.contains("unknown variant 'b'"), "{error}");
        let error = error_of(conn, "SELECT p.b FROM t");
        assert!(error.contains("no such variant 'b'"), "{error}");
    }
    assert_eq!(collect(&mut tags).unwrap(), ["1|n", "2|s"]);
    insert
        .bind_at(1.try_into().unwrap(), Value::from_i64(3))
        .unwrap();
    insert
        .bind_at(2.try_into().unwrap(), Value::from_i64(30))
        .unwrap();
    insert.run_ignore_rows().unwrap();
    assert_eq!(
        rows(&conn, ROWS_OF_T),
        ["1|n|00020107", "2|s|01021374776F", "3|n|0002011E"]
    );

    // A savepoint gives the variant back in the same way.
    run(
        &conn,
        &[
            "SAVEPOINT before_variant",
            "ALTER TYPE payload ADD VARIANT b BLOB",
            "INSERT INTO t VALUES (4, union_value('b', x'01'))",
            "ROLLBACK TO before_variant",
        ],
    );
    assert_eq!(rows(&conn, TYPE_OF_PAYLOAD), type_before);
    let error = error_of(&conn, "INSERT INTO t VALUES (4, union_value('b', x'01'))");
    assert!(error.contains("unknown variant 'b'"), "{error}");
    run(&conn, &["RELEASE before_variant"]);

    // After the rollback, the same variant can be added again, and it takes
    // the position that the rolled back one had.
    run(
        &conn,
        &[
            "BEGIN",
            "ALTER TYPE payload ADD VARIANT c TEXT",
            "INSERT INTO t VALUES (4, union_value('c', 'x'))",
            "COMMIT",
        ],
    );
    assert_eq!(
        rows(
            &other,
            "SELECT id, union_tag(p), hex(p) FROM t WHERE id = 4"
        ),
        ["4|c|02020F78"]
    );
}

#[test]
fn the_variant_is_there_after_the_database_is_opened_again() {
    let (_dir, path) = temp_db("reopen.db");
    let path = path.as_str();
    let expected = ["1|n|00020107", "2|s|01021374776F", "3|b|02020E01"];
    {
        let db = open(path);
        let conn = connect(&db);
        run(&conn, PAYLOAD);
        run(
            &conn,
            &[
                "ALTER TYPE payload ADD VARIANT b BLOB",
                "INSERT INTO t VALUES (3, union_value('b', x'01'))",
            ],
        );
        assert_eq!(rows(&conn, ROWS_OF_T), expected);
        conn.close().unwrap();
    }
    let db = open(path);
    let conn = connect(&db);
    assert_eq!(rows(&conn, ROWS_OF_T), expected);
    assert_eq!(
        rows(&conn, TYPE_OF_PAYLOAD),
        ["CREATE TYPE payload AS UNION (n INT, s TEXT, b BLOB)"]
    );
    run(
        &conn,
        &[
            "INSERT INTO t VALUES (4, union_value('b', x'02'))",
            "ALTER TYPE payload ADD VARIANT c TEXT",
            "INSERT INTO t VALUES (5, union_value('c', 'x'))",
        ],
    );
    assert_eq!(
        rows(&conn, "SELECT id FROM t WHERE union_tag(p) IN ('b', 'c')"),
        ["3", "4", "5"]
    );
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
}

#[test]
fn add_variant_works_with_mvcc() {
    let (_dir, path) = temp_db("mvcc.db");
    let path = path.as_str();
    {
        let db = open(path);
        let conn = connect(&db);
        rows(&conn, "PRAGMA journal_mode = 'mvcc'");
        run(&conn, PAYLOAD);
        let other = connect(&db);
        let before = rows(&other, ROWS_OF_T);
        run(
            &conn,
            &[
                "ALTER TYPE payload ADD VARIANT b BLOB",
                "INSERT INTO t VALUES (3, union_value('b', x'01'))",
                "BEGIN CONCURRENT",
                "ALTER TYPE payload ADD VARIANT c TEXT",
                "INSERT INTO t VALUES (4, union_value('c', 'x'))",
            ],
        );
        assert_eq!(rows(&other, ROWS_OF_T).len(), before.len() + 1);
        run(&conn, &["ROLLBACK"]);
        assert_eq!(
            rows(&conn, TYPE_OF_PAYLOAD),
            ["CREATE TYPE payload AS UNION (n INT, s TEXT, b BLOB)"]
        );
        let error = error_of(&conn, "INSERT INTO t VALUES (4, union_value('c', 'x'))");
        assert!(error.contains("unknown variant 'c'"), "{error}");
        run(
            &conn,
            &[
                "BEGIN",
                "ALTER TYPE payload ADD VARIANT c TEXT",
                "INSERT INTO t VALUES (4, union_value('c', 'x'))",
                "COMMIT",
            ],
        );
        run(&other, &["INSERT INTO t VALUES (5, union_value('c', 'y'))"]);
        rows(&conn, "PRAGMA wal_checkpoint(TRUNCATE)");
        assert_eq!(rows(&other, ROWS_OF_T), rows(&conn, ROWS_OF_T));
        drop(other);
        conn.close().unwrap();
    }
    let db = open(path);
    let conn = connect(&db);
    assert_eq!(
        rows(&conn, ROWS_OF_T),
        [
            "1|n|00020107",
            "2|s|01021374776F",
            "3|b|02020E01",
            "4|c|03020F78",
            "5|c|03020F79",
        ]
    );
}

const CHILD_TEST: &str = "alter_type_add_variant::run_statements_child_process";
const CHILD_PATH: &str = "TURSO_ADD_VARIANT_DB_PATH";
const CHILD_STATEMENTS: &str = "TURSO_ADD_VARIANT_STATEMENTS";

pub(super) fn multiprocess_opts() -> DatabaseOpts {
    DatabaseOpts::new().with_multiprocess_wal(true)
}

/// Runs `statements`, which have `;` between them, in another process.
pub(super) fn run_in_another_process(path: &str, statements: &str) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg(CHILD_TEST)
        .arg("--exact")
        .arg("--nocapture")
        .env(CHILD_PATH, path)
        .env(CHILD_STATEMENTS, statements)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "child process failed: stdout={}; stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// What [run_in_another_process] runs. It does nothing as a test of its own.
#[test]
fn run_statements_child_process() {
    let (Some(path), Ok(statements)) = (
        std::env::var_os(CHILD_PATH),
        std::env::var(CHILD_STATEMENTS),
    ) else {
        return;
    };
    let db = open_with(path.to_str().unwrap(), multiprocess_opts());
    let conn = connect(&db);
    for sql in statements.split(';') {
        conn.execute(sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

/// A second process reads a variant that this process added, and this
/// process reads a variant that the second process added.
#[test]
fn another_process_reads_and_adds_a_variant() {
    let (_dir, path) = temp_db("processes.db");
    let path = path.as_str();
    let db = open_with(path, multiprocess_opts());
    let conn = connect(&db);
    run(&conn, PAYLOAD);
    let tags_sql = "SELECT id, union_tag(p) FROM t ORDER BY id";
    let mut tags = conn.prepare(tags_sql).unwrap();
    assert_eq!(collect(&mut tags).unwrap(), ["1|n", "2|s"]);
    tags.reset().unwrap();
    run(
        &conn,
        &[
            "ALTER TYPE payload ADD VARIANT b BLOB",
            "INSERT INTO t VALUES (3, union_value('b', x'01'))",
            "CREATE TABLE seen(id, tag, bytes)",
        ],
    );

    run_in_another_process(
        path,
        "INSERT INTO seen SELECT id, union_tag(p), hex(p) FROM t; \
         INSERT INTO t VALUES (4, union_value('b', x'02')); \
         ALTER TYPE payload ADD VARIANT c TEXT; \
         INSERT INTO t VALUES (5, union_value('c', 'y'))",
    );

    // What the other process read before it changed the type.
    assert_eq!(
        rows(&conn, "SELECT id, tag, bytes FROM seen ORDER BY id"),
        ["1|n|00020107", "2|s|01021374776F", "3|b|02020E01"]
    );
    // The statement was compiled before both changes of the type.
    let expected = ["1|n", "2|s", "3|b", "4|b", "5|c"];
    assert_eq!(collect(&mut tags).unwrap(), expected);
    assert_eq!(rows(&conn, tags_sql), expected);
    assert_eq!(
        rows(&conn, TYPE_OF_PAYLOAD),
        ["CREATE TYPE payload AS UNION (n INT, s TEXT, b BLOB, c TEXT)"]
    );
    run(&conn, &["INSERT INTO t VALUES (6, union_value('c', 'z'))"]);
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
}

/// This process has the schema in memory when another process adds a
/// variant. A statement that names the new variant does not compile against
/// that schema, so it fails before it reads the schema cookie. The
/// connection then reads the schema again and compiles the statement again,
/// as it does for a table that another process made.
#[test]
fn a_process_that_was_open_before_names_the_new_variant() {
    let (_dir, path) = temp_db("open_before.db");
    let path = path.as_str();
    let db = open_with(path, multiprocess_opts());
    let conn = connect(&db);
    run(&conn, PAYLOAD);
    assert_eq!(rows(&conn, ROWS_OF_T).len(), 2);

    // Each time, the first statement of this process after the change is
    // the one that names what the other process made.
    run_in_another_process(
        path,
        "ALTER TYPE payload ADD VARIANT c TEXT; INSERT INTO t VALUES (3, union_value('c', 'x'))",
    );
    run(&conn, &["INSERT INTO t VALUES (4, union_value('c', 'y'))"]);

    run_in_another_process(
        path,
        "ALTER TYPE payload ADD VARIANT d INT; INSERT INTO t VALUES (5, union_value('d', 5))",
    );
    assert_eq!(rows(&conn, "SELECT id, p.d FROM t WHERE id = 5"), ["5|5"]);

    run_in_another_process(
        path,
        "ALTER TYPE payload ADD VARIANT e INT; INSERT INTO t VALUES (6, union_value('e', 6))",
    );
    assert_eq!(
        rows(&conn, "SELECT id FROM t WHERE union_extract(p, 'e') = 6"),
        ["6"]
    );

    // A type that the other process made is the type of a new variant, and
    // gets a variant.
    run_in_another_process(
        path,
        "CREATE TYPE point AS STRUCT(x INT, y INT); CREATE TYPE other AS UNION(a INT)",
    );
    run(&conn, &["ALTER TYPE payload ADD VARIANT pt point"]);
    run_in_another_process(path, "CREATE TYPE third AS UNION(a INT)");
    run(&conn, &["ALTER TYPE third ADD VARIANT b TEXT"]);
    // DROP TYPE finds a type that the other process made.
    run_in_another_process(path, "CREATE TYPE fourth AS UNION(a INT)");
    run(&conn, &["DROP TYPE fourth"]);

    // This process adds a variant when its schema has not the variant that
    // the other process added: the variant of the other process stays.
    run_in_another_process(path, "ALTER TYPE payload ADD VARIANT f INT");
    run(&conn, &["ALTER TYPE payload ADD VARIANT g INT"]);
    assert_eq!(
        rows(&conn, TYPE_OF_PAYLOAD),
        [
            "CREATE TYPE payload AS UNION (n INT, s TEXT, c TEXT, d INT, e INT, pt point, f INT, \
          g INT)"
        ]
    );
    assert_eq!(
        rows(&conn, "SELECT id, union_tag(p) FROM t ORDER BY id"),
        ["1|n", "2|s", "3|c", "4|c", "5|d", "6|e"]
    );
    // A name that no process made is still an error.
    let error = error_of(&conn, "INSERT INTO t VALUES (9, union_value('nosuch', 1))");
    assert!(error.contains("unknown variant 'nosuch'"), "{error}");
    // In a transaction that has read, the connection does not read the
    // schema again: the statement fails until the transaction ends, as a
    // statement that names a table of another process does.
    run(&conn, &["BEGIN"]);
    assert_eq!(rows(&conn, "SELECT count(*) FROM t"), ["6"]);
    run_in_another_process(path, "ALTER TYPE payload ADD VARIANT h INT");
    let error = error_of(&conn, "INSERT INTO t VALUES (9, union_value('h', 1))");
    assert!(error.contains("unknown variant 'h'"), "{error}");
    run(
        &conn,
        &["COMMIT", "INSERT INTO t VALUES (9, union_value('h', 1))"],
    );
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
}

/// The types of a connection are the types of its main database. A table of
/// an attached database or of the temporary database that uses a type of the
/// main database gets the new variant with it. The file of the attached
/// database has no types of its own for these columns: the statement does
/// not write to it, and the rows are read with the types of the database
/// that the file is attached to.
#[test]
fn tables_of_other_databases_use_the_types_of_the_main_database() {
    let dir = TempDir::new().unwrap();
    let main = dir.path().join("main.db");
    let attached = dir.path().join("attached.db");
    {
        let db = open_with(
            main.to_str().unwrap(),
            DatabaseOpts::new().with_attach(true),
        );
        let conn = connect(&db);
        run(&conn, PAYLOAD);
        run(
            &conn,
            &[
                &format!("ATTACH '{}' AS aux", attached.display()),
                "CREATE TABLE aux.a(id INTEGER PRIMARY KEY, p payload) STRICT",
                "CREATE INDEX aux.a_tag ON a(union_tag(p))",
                "CREATE TEMP TABLE tmp(id INTEGER PRIMARY KEY, p payload) STRICT",
                "INSERT INTO aux.a VALUES (1, union_value('n', 1))",
                "INSERT INTO tmp VALUES (1, union_value('s', 'x'))",
                "ALTER TYPE payload ADD VARIANT b BLOB",
                "INSERT INTO aux.a VALUES (2, union_value('b', x'01'))",
                "INSERT INTO tmp VALUES (2, union_value('b', x'02'))",
            ],
        );
        assert_eq!(
            rows(
                &conn,
                "SELECT id, union_tag(p), hex(p) FROM aux.a ORDER BY id"
            ),
            ["1|n|000209", "2|b|02020E01"]
        );
        assert_eq!(
            rows(&conn, "SELECT id FROM aux.a WHERE union_tag(p) = 'b'"),
            ["2"]
        );
        assert_eq!(
            rows(
                &conn,
                "SELECT id, union_tag(p), hex(p) FROM tmp ORDER BY id"
            ),
            ["1|s|01020F78", "2|b|02020E02"]
        );
        // The name of the type has no database before it.
        let error = error_of(&conn, "ALTER TYPE aux.payload ADD VARIANT c TEXT");
        assert!(error.contains("syntax error"), "{error}");
        // The attached file has no table of types.
        let error = error_of(&conn, "SELECT count(*) FROM aux.__turso_internal_types");
        assert!(error.contains("no such table"), "{error}");
        conn.close().unwrap();
    }
    // The attached file alone has not the type of its column: the values
    // are bytes without a variant there.
    let db = open(attached.to_str().unwrap());
    let alone = db
        .connect(ConnectOpts::new(SessionRole::Superuser))
        .and_then(|conn| try_rows(&conn, "SELECT id, union_tag(p) FROM a ORDER BY id"));
    assert_eq!(alone.unwrap(), ["1|NULL", "2|NULL"]);
}

/// What is built on a union type takes the new variant: a union and a struct
/// that hold it, a domain and an array of it, and the expressions of indexes,
/// generated columns, CHECK constraints, views and triggers.
#[test]
fn what_uses_the_type_gets_the_variant() {
    let conn = memory_conn();
    run(
        &conn,
        &[
            "CREATE TYPE point AS STRUCT(x INT, y INT)",
            "CREATE TYPE payload AS UNION(n INT, s TEXT)",
            "CREATE TYPE outer_u AS UNION(wrapped payload, k INT)",
            "CREATE TYPE holder AS STRUCT(id INT, p payload)",
            "CREATE DOMAIN payload_domain AS payload",
            "CREATE TABLE t(\
                id INTEGER PRIMARY KEY, \
                p payload CHECK (union_tag(p) IN ('n', 's', 'pt')), \
                tag TEXT GENERATED ALWAYS AS (union_tag(p)) VIRTUAL, \
                o outer_u, \
                h holder, \
                d payload_domain, \
                arr payload[]\
             ) STRICT",
            "CREATE INDEX t_tag ON t(union_tag(p))",
            "CREATE INDEX t_n ON t(union_extract(p, 'n'))",
            "CREATE INDEX t_generated ON t(tag)",
            "CREATE INDEX t_partial ON t(id) WHERE union_tag(p) = 's'",
            "CREATE VIEW v AS SELECT id, union_tag(p) AS tag FROM t",
            "CREATE TABLE log(id INTEGER PRIMARY KEY, tag TEXT)",
            "CREATE TRIGGER t_log AFTER INSERT ON t BEGIN \
                INSERT INTO log(tag) VALUES (union_tag(new.p)); \
             END",
            "INSERT INTO t(id, p) VALUES (1, union_value('n', 7))",
            "INSERT INTO t(id, p, o) VALUES \
                (2, union_value('s', 'two'), union_value('wrapped', union_value('s', 'in')))",
        ],
    );
    let columns = "SELECT id, hex(p), tag, hex(o), hex(h), hex(d), arr FROM t WHERE id <= 2 \
                   ORDER BY id";
    let before = rows(&conn, columns);

    run(
        &conn,
        &[
            "ALTER TYPE payload ADD VARIANT pt point",
            "INSERT INTO t(id, p, o) VALUES \
                (3, union_value('pt', struct_pack(1, 2)), \
                 union_value('wrapped', union_value('pt', struct_pack(3, 4))))",
            "UPDATE t SET \
                h = struct_pack(9, (SELECT p FROM t WHERE id = 3)), \
                d = (SELECT p FROM t WHERE id = 3), \
                arr = ARRAY[p, (SELECT p FROM t WHERE id = 1)] \
             WHERE id = 3",
        ],
    );
    assert_eq!(rows(&conn, columns), before);
    assert_eq!(
        rows(
            &conn,
            "SELECT hex(p), tag, p.pt.x, p.pt.y, hex(o), hex(h), hex(d), arr FROM t WHERE id = 3"
        ),
        [
            "02021403090102|pt|1|2|00021C0202160301010304|03011A0902021403090102|02021403090102|\
             {\"X'02021403090102'\",\"X'00020107'\"}"
        ]
    );
    // The union in a union and in a struct: the value in them starts with
    // the position of the new variant. The engine does not resolve the
    // variants of a value that it takes out of another value, so the test
    // reads the bytes.
    assert_eq!(
        rows(
            &conn,
            "SELECT union_tag(o), hex(o.wrapped), hex(h.p), hex(arr[1]) FROM t WHERE id = 3"
        ),
        ["wrapped|0202160301010304|02021403090102|02021403090102"]
    );
    assert_eq!(rows(&conn, "SELECT id FROM t WHERE tag = 'pt'"), ["3"]);
    assert_eq!(
        rows(&conn, "SELECT id FROM t WHERE union_tag(p) = 'pt'"),
        ["3"]
    );
    assert_eq!(
        rows(&conn, "SELECT tag FROM v ORDER BY id"),
        ["n", "s", "pt"]
    );
    assert_eq!(
        rows(&conn, "SELECT tag FROM log ORDER BY id"),
        ["n", "s", "pt"]
    );
    // A CHECK constraint that names the variants is not changed with the
    // type: it refuses a variant that it does not name.
    run(&conn, &["ALTER TYPE payload ADD VARIANT extra INT"]);
    let error = error_of(
        &conn,
        "INSERT INTO t(id, p) VALUES (4, union_value('extra', 1))",
    );
    assert!(error.contains("CHECK constraint failed"), "{error}");
    // The type that the new variant has cannot be dropped any more.
    let error = error_of(&conn, "DROP TYPE point");
    assert!(error.contains("type payload depends on it"), "{error}");
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
}

/// A stored value has one byte for the position of its variant, so a type
/// has at most 256 variants.
#[test]
fn a_type_takes_256_variants_and_no_more() {
    let conn = memory_conn();
    let variants: Vec<String> = (0..254).map(|i| format!("v{i} INT")).collect();
    run(
        &conn,
        &[
            &format!("CREATE TYPE wide AS UNION({})", variants.join(", ")),
            "CREATE TABLE t(id INTEGER PRIMARY KEY, w wide) STRICT",
            "INSERT INTO t VALUES (1, union_value('v253', 1))",
            "ALTER TYPE wide ADD VARIANT v254 INT",
            "ALTER TYPE wide ADD VARIANT v255 TEXT",
            "INSERT INTO t VALUES (2, union_value('v255', 'last'))",
        ],
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT id, union_tag(w), hex(w), w.v255 FROM t ORDER BY id"
        ),
        ["1|v253|FD0209|NULL", "2|v255|FF02156C617374|last"]
    );
    for sql in [
        "ALTER TYPE wide ADD VARIANT v256 INT",
        "ALTER TYPE wide ADD VARIANT IF NOT EXISTS v256 INT",
    ] {
        let error = error_of(&conn, sql);
        assert!(
            error.contains("UNION type cannot have more than 256 variants: type wide has 256"),
            "{sql}: {error}"
        );
    }
    // A name that the type has is not added, so the limit does not apply.
    run(
        &conn,
        &["ALTER TYPE wide ADD VARIANT IF NOT EXISTS v255 INT"],
    );
    assert_eq!(
        rows(&conn, "SELECT union_tag(w) FROM t ORDER BY id"),
        ["v253", "v255"]
    );
}

#[test]
fn each_table_that_uses_the_type_gets_the_variant() {
    let conn = memory_conn();
    run(&conn, &["CREATE TYPE payload AS UNION(n INT, s TEXT)"]);
    let tables = 24;
    for i in 0..tables {
        run(
            &conn,
            &[
                &format!("CREATE TABLE t{i}(id INTEGER PRIMARY KEY, p payload) STRICT"),
                &format!("CREATE INDEX t{i}_tag ON t{i}(union_tag(p))"),
                &format!("INSERT INTO t{i} VALUES (1, union_value('n', {i}))"),
            ],
        );
    }
    run(&conn, &["ALTER TYPE payload ADD VARIANT b BLOB"]);
    for i in 0..tables {
        run(
            &conn,
            &[&format!(
                "INSERT INTO t{i} VALUES (2, union_value('b', x'{i:02X}'))"
            )],
        );
        assert_eq!(
            rows(
                &conn,
                &format!("SELECT id, union_tag(p), p.n, hex(p.b) FROM t{i} ORDER BY id")
            ),
            [format!("1|n|{i}|"), format!("2|b|NULL|{i:02X}")]
        );
        assert_eq!(
            rows(
                &conn,
                &format!("SELECT id FROM t{i} WHERE union_tag(p) = 'b'")
            ),
            ["2"]
        );
    }
    assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
}
