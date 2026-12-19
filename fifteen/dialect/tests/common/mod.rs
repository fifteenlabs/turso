//! What the tests of the dialect share: how they open a database through
//! the Rust SDK, and how they read rows.
#![allow(dead_code)]

use tempfile::TempDir;
use turso::{Builder, Connection, Database, Statement, Value};

/// A database that the commit d2eda7d8cc wrote, before the SQLite frontend
/// lost custom types. It has STRUCT and UNION types, a STRICT table with
/// columns of them and of BIGINT, BOOLEAN, DATE and SMALLINT, indexes on
/// `union_tag`, `union_extract` and `struct_extract`, 300 rows, and a table
/// with an FTS index.
pub const OLD_DATABASE: &[u8] = include_bytes!("../fixtures/custom_types_d2eda7d8cc.db");

/// A database that is opened as the application opens it: with custom
/// types, which selects the dialect.
pub async fn open_database(path: &str) -> turso::Result<Database> {
    Builder::new_local(path)
        .experimental_custom_types(true)
        .experimental_index_method(true)
        .build()
        .await
}

pub async fn open(path: &str) -> turso::Result<Connection> {
    open_database(path).await?.connect()
}

/// A connection to a database that more than one process opens.
pub async fn open_for_processes(path: &str) -> Connection {
    Builder::new_local(path)
        .experimental_custom_types(true)
        .experimental_multiprocess_wal(true)
        .build()
        .await
        .unwrap()
        .connect()
        .unwrap()
}

pub fn show(value: &Value) -> String {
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
pub async fn rows(conn: &Connection, sql: &str) -> Vec<String> {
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

/// The rows of a prepared statement, each as its values joined with `|`.
pub async fn rows_of(statement: &mut Statement) -> Vec<String> {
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

/// Runs the statements of `sql`, each of which must succeed.
pub async fn batch(conn: &Connection, sql: &str) {
    conn.execute_batch(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

pub async fn error(conn: &Connection, sql: &str) -> String {
    match conn.execute(sql, ()).await {
        Ok(_) => panic!("{sql}: expected an error"),
        Err(e) => e.to_string(),
    }
}

pub fn old_database() -> (TempDir, String) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("old.db");
    std::fs::write(&path, OLD_DATABASE).unwrap();
    let path = path.to_str().unwrap().to_string();
    (dir, path)
}
