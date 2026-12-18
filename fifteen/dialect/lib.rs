//! The SQLite frontend with custom types.
//!
//! [`FifteenDialect`] is [`SqliteDialect`] with one difference: its databases
//! have custom types. `CREATE TYPE ... AS STRUCT`, `AS UNION` and `AS ENUM`,
//! `CREATE DOMAIN`, array columns and the built-in types of [`types`] work as
//! they did before the SQLite frontend lost them.

mod datetime_input;
mod types;

use std::sync::Arc;
use turso_core::schema::SchemaBuilder;
use turso_core::{Dialect, Result};
use turso_sqlite::SqliteDialect;

/// The SQLite dialect with custom types.
pub struct FifteenDialect;

#[turso_macros::delegate(to = turso_sqlite::SqliteDialect)]
impl Dialect for FifteenDialect {
    /// The name is not `sqlite`, so that a database that is open with this
    /// dialect is not shared with a caller that asks for [`SqliteDialect`].
    fn name(&self) -> &'static str {
        "fifteen"
    }

    fn parse(&self, sql: &str) -> Result<(Option<turso_core::ast::Cmd>, usize)> {
        SqliteDialect.parse_internal(sql)
    }

    fn get_internal_dialect(&self) -> Arc<dyn Dialect> {
        Arc::new(FifteenDialect)
    }

    fn requires_custom_types(&self) -> bool {
        true
    }

    fn schema_builder(&self, enable_custom_types: bool) -> Result<SchemaBuilder> {
        let builder =
            turso_core::schema::builtin::schema_builder(self.ident_rules(), enable_custom_types)?;
        if !enable_custom_types {
            return Ok(builder);
        }
        types::register_builtin_types(builder)
    }
}
