//! `ALTER TYPE ... ADD FIELD`, `DROP FIELD`, `RENAME FIELD` and `ALTER FIELD
//! ... TYPE` on a struct type.
//!
//! A value of a struct type is a record, and an expression reads a field by
//! the position that the field has in the type. So each of the statements
//! stores the type again and writes no table: a new field takes the position
//! after the last one, a dropped field keeps its position without a name, and
//! a renamed field keeps its position.
//!
//! Two things can go wrong when the type changes under stored values, and
//! the statements refuse both:
//!
//! - Two values of a struct type are equal when their bytes are equal. A
//!   value that was stored before `ADD FIELD` is shorter than the same value
//!   stored after it, and a value that was stored before `DROP FIELD` holds
//!   the dropped field. A key that compares whole values would take both as
//!   different keys (see [find_whole_value_key]).
//! - An expression that the schema stores, such as the key of an index, names
//!   a field. It does not compile after the field is dropped or renamed (see
//!   [find_field_dependent]).

use super::{
    check_new_member_type, emit_schema_cookie, emit_type_definition, find_in_any_database,
    type_holds_type, TypeText,
};
use crate::schema::type_key::display_name_of_key;
use crate::schema::{type_registry_key, Column, Schema, Table, TypeDef};
use crate::sync::Arc;
use crate::translate::emitter::Resolver;
use crate::translate::expr::{FieldToDrop, WalkControl};
use crate::translate::ProgramBuilder;
use crate::util::{
    column_declared_type, dequote, quote_identifier, walk_expr_with_subqueries,
    walk_schema_expressions, SchemaExprOwner,
};
use crate::{ast, bail_parse_error, Connection, LimboError, Result, MAIN_DB_ID};
use rustc_hash::FxHashMap;

/// Whether `body` is a change of a field of a struct type.
pub(super) fn is_field_change(body: &ast::AlterTypeBody) -> bool {
    matches!(
        body,
        ast::AlterTypeBody::AddField { .. }
            | ast::AlterTypeBody::DropField { .. }
            | ast::AlterTypeBody::RenameField { .. }
            | ast::AlterTypeBody::AlterFieldType { .. }
    )
}

/// Translates a change of a field of the struct type `type_def`, whose row
/// in the catalog has the name `row_name`.
pub(super) fn translate(
    row_name: &str,
    type_def: &TypeDef,
    body: &ast::AlterTypeBody,
    resolver: &Resolver,
    connection: &Arc<Connection>,
    program: &mut ProgramBuilder,
) -> Result<()> {
    let shown = display_name_of_key(row_name);
    let Some(struct_def) = type_def.struct_def() else {
        let kind = if type_def.is_domain {
            "a domain"
        } else if type_def.is_union() {
            "a union"
        } else if type_def.enum_values().is_some() {
            "an enum"
        } else {
            "a type that is not a struct"
        };
        bail_parse_error!("cannot change a field of type {shown}: it is {kind}, not a struct");
    };
    let dialect = resolver.catalog.dialect.as_ref();
    let Some(ast::Cmd::Stmt(mut stmt)) = crate::dialect::parse_statement(dialect, &type_def.sql)?
    else {
        return Err(not_a_struct_statement(type_def));
    };
    let ast::Stmt::CreateType {
        body: ast::CreateTypeBody::Struct(fields),
        ..
    } = &mut stmt
    else {
        return Err(not_a_struct_statement(type_def));
    };
    // The schema has one field for each field of the stored statement, in
    // the same order: `TypeDef::from_create_type` makes them so.
    crate::turso_assert_eq!(fields.len(), struct_def.fields.len());
    let target = FieldTarget {
        type_key: type_registry_key(row_name),
        shown: &shown,
    };
    let is_changed = match body {
        ast::AlterTypeBody::AddField {
            field,
            if_not_exists,
        } => add_field(fields, field, *if_not_exists, row_name, &target, resolver)?,
        ast::AlterTypeBody::DropField { name, if_exists } => {
            drop_field(fields, type_def, name, *if_exists, &target, resolver)?
        }
        ast::AlterTypeBody::RenameField { from, to } => {
            rename_field(fields, type_def, from, to, &target, resolver)?
        }
        ast::AlterTypeBody::AlterFieldType { name, field_type } => {
            alter_field_type(fields, name, field_type, &target, resolver)?
        }
        _ => unreachable!("is_field_change is true for the body"),
    };
    if !is_changed {
        // IF EXISTS or IF NOT EXISTS found nothing to do in the schema that
        // this connection has. The program of each ALTER TYPE starts a
        // write transaction, which compares the schema cookie, so the
        // statement is compiled again when another connection or process
        // changed the type.
        return Ok(());
    }
    // The type is stored as the syntax tree writes it. It then reads
    // `AS STRUCT (...)`, with a space, where CREATE TYPE stores
    // `AS STRUCT(...)`.
    let sql = stmt.to_string();
    let cmd_context = super::CmdContext::new(connection, resolver, MAIN_DB_ID);
    emit_type_definition(
        program,
        &cmd_context,
        row_name,
        TypeText::Literal(sql),
        true,
    )?;
    emit_schema_cookie(resolver, program);
    Ok(())
}

fn not_a_struct_statement(type_def: &TypeDef) -> LimboError {
    LimboError::InternalError(format!(
        "the stored statement of struct type {} is not CREATE TYPE ... AS STRUCT(...): {}",
        type_def.display_name(),
        type_def.sql
    ))
}

/// The struct type that a statement changes.
struct FieldTarget<'a> {
    /// The key of the type in the registry of types.
    type_key: String,
    /// The name of the type for a message.
    shown: &'a str,
}

/// The position of the field `name` in `fields`. The name is compared
/// without its quotes and without its case. The place of a dropped field has
/// no name.
fn position_of(fields: &[ast::TypeField], name: &str) -> Option<usize> {
    fields
        .iter()
        .position(|field| !field.is_dropped() && field.name.as_str().eq_ignore_ascii_case(name))
}

/// `name` as a new field has it in the stored statement. Fails when the name
/// is one that is stored with quotes: the schema names a field as its name is
/// written in the stored statement (see `TypeDef::from_create_type`), so such
/// a field has the quotes in its name, and `column.name` does not find it.
/// CREATE TYPE makes such fields. These statements do not make one more.
fn plain_field_name(name: &ast::Name, target: &FieldTarget) -> Result<ast::Name> {
    let plain = ast::Name::exact_str(name.as_str());
    if name.as_str().is_empty() || plain.to_string() != name.as_str() {
        bail_parse_error!(
            "cannot name a field \"{}\" in type {}: the name is a keyword or needs quotes, and \
             the field would have the quotes in its name",
            name.as_str(),
            target.shown
        );
    }
    Ok(plain)
}

/// The type of a field as the stored statement has it: a name that the
/// statement has in quotes must not get a second pair.
fn stored_field_type(written: &ast::Type) -> ast::Type {
    ast::Type {
        name: quote_identifier(&column_declared_type(&written.name)),
        size: None,
        array_dimensions: 0,
    }
}

/// `ADD FIELD`: puts `field` after the fields of the type. Returns false
/// when the statement changes nothing.
fn add_field(
    fields: &mut Vec<ast::TypeField>,
    field: &ast::TypeField,
    if_not_exists: bool,
    row_name: &str,
    target: &FieldTarget,
    resolver: &Resolver,
) -> Result<bool> {
    let name = field.name.as_str();
    if position_of(fields, name).is_some() {
        if if_not_exists {
            return Ok(false);
        }
        bail_parse_error!("field {name} of type {} already exists", target.shown);
    }
    let stored_name = plain_field_name(&field.name, target)?;
    check_new_member_type("field", row_name, target.shown, field, resolver)?;
    if let Some(key) = find_whole_value_key(resolver, &target.type_key)? {
        bail_parse_error!(
            "cannot add a field to type {}: {key} compares whole values of the type, and a \
             value that was stored without the field is not equal to the same value with the \
             field",
            target.shown
        );
    }
    fields.push(ast::TypeField {
        name: stored_name,
        field_type: stored_field_type(&field.field_type),
    });
    Ok(true)
}

/// `DROP FIELD`: leaves the place of the field, without its name and its
/// type. A later `ADD FIELD` then takes a new position and cannot read the
/// bytes that the stored values have for the dropped field.
fn drop_field(
    fields: &mut [ast::TypeField],
    type_def: &TypeDef,
    name: &ast::Name,
    if_exists: bool,
    target: &FieldTarget,
    resolver: &Resolver,
) -> Result<bool> {
    let name = name.as_str();
    let Some(at) = position_of(fields, name) else {
        if if_exists {
            return Ok(false);
        }
        bail_parse_error!("no such field '{name}' in type {}", target.shown);
    };
    if fields.iter().filter(|field| !field.is_dropped()).count() == 1 {
        bail_parse_error!(
            "cannot drop field {name} of type {}: it is the only field of the type",
            target.shown
        );
    }
    if let Some(owner) = find_field_dependent(resolver, type_def, at)? {
        bail_parse_error!(
            "cannot drop field {name} of type {}: {owner} depends on it",
            target.shown
        );
    }
    let to_drop = FieldToDrop {
        type_key: &target.type_key,
        position: at,
    };
    if let Some(owner) = find_value_at_position(resolver, &to_drop)? {
        bail_parse_error!(
            "cannot drop field {name} of type {}: {owner} writes a struct_pack() that has a \
             value at the position of the field, and each statement that runs it would fail. \
             Write NULL at that position first, or name the fields with struct_set()",
            target.shown
        );
    }
    if let Some(key) = find_whole_value_key(resolver, &target.type_key)? {
        bail_parse_error!(
            "cannot drop field {name} of type {}: {key} compares whole values of the type, \
             and a value that was stored with the field is not equal to the same value \
             without it",
            target.shown
        );
    }
    fields[at] = ast::TypeField::dropped();
    Ok(true)
}

/// `RENAME FIELD`: the field keeps its position, so no stored value changes.
fn rename_field(
    fields: &mut [ast::TypeField],
    type_def: &TypeDef,
    from: &ast::Name,
    to: &ast::Name,
    target: &FieldTarget,
    resolver: &Resolver,
) -> Result<bool> {
    let Some(at) = position_of(fields, from.as_str()) else {
        bail_parse_error!("no such field '{}' in type {}", from.as_str(), target.shown);
    };
    if position_of(fields, to.as_str()).is_some_and(|other| other != at) {
        bail_parse_error!(
            "field {} of type {} already exists",
            to.as_str(),
            target.shown
        );
    }
    let stored_name = plain_field_name(to, target)?;
    if let Some(owner) = find_field_dependent(resolver, type_def, at)? {
        bail_parse_error!(
            "cannot rename field {} of type {}: {owner} depends on it",
            from.as_str(),
            target.shown
        );
    }
    fields[at].name = stored_name;
    Ok(true)
}

/// `ALTER FIELD ... TYPE`: gives the field another type that stores its
/// values in the same way. The engine does not change a value of a field to
/// the type of the field when it stores or reads the value, so the stored
/// values stay right only when both types store the same kind of value.
fn alter_field_type(
    fields: &mut [ast::TypeField],
    name: &ast::Name,
    field_type: &ast::Type,
    target: &FieldTarget,
    resolver: &Resolver,
) -> Result<bool> {
    let name = name.as_str();
    let Some(at) = position_of(fields, name) else {
        bail_parse_error!("no such field '{name}' in type {}", target.shown);
    };
    if field_type.size.is_some() {
        bail_parse_error!(
            "the type of field {name} cannot have parameters: {}",
            field_type.name
        );
    }
    if field_type.is_array() {
        bail_parse_error!(
            "the type of field {name} cannot be an array: {}",
            field_type.name
        );
    }
    let schema = resolver.schema();
    let old_name = column_declared_type(&fields[at].field_type.name);
    let new_name = column_declared_type(&field_type.name);
    if let Some(new_type) = schema.type_registry().get(&type_registry_key(&new_name)) {
        // An enum has only its labels and a domain has its CHECK, and the
        // stored values were not checked against either.
        let kind = if new_type.is_domain {
            Some("a domain")
        } else if new_type.enum_values().is_some() {
            Some("an enum")
        } else {
            None
        };
        if let Some(kind) = kind {
            bail_parse_error!(
                "cannot change the type of field {name} of type {} from {old_name} to \
                 {new_name}: {new_name} is {kind}, and the stored values are not checked \
                 against it. Add a field of the new type with ADD FIELD, copy the values with \
                 UPDATE and struct_set(), then drop this field with DROP FIELD",
                target.shown
            );
        }
    }
    let Some(new_class) = storage_class(schema, &new_name)? else {
        if schema
            .type_registry()
            .get(&type_registry_key(&new_name))
            .is_none()
        {
            bail_parse_error!(
                "unknown datatype for field {name} of type {}: \"{new_name}\"",
                target.shown
            );
        }
        return Err(cannot_alter_field_type(name, &old_name, &new_name, target));
    };
    if storage_class(schema, &old_name)?.as_deref() != Some(new_class.as_str()) {
        return Err(cannot_alter_field_type(name, &old_name, &new_name, target));
    }
    fields[at].field_type = stored_field_type(field_type);
    Ok(true)
}

fn cannot_alter_field_type(
    name: &str,
    old_name: &str,
    new_name: &str,
    target: &FieldTarget,
) -> LimboError {
    LimboError::ParseError(format!(
        "cannot change the type of field {name} of type {} from {old_name} to {new_name}: the \
         stored values are not changed, so both types must store the same kind of value \
         (integer, real, text, blob or any). Add a field of the new type with ADD FIELD, copy \
         the values with UPDATE and struct_set(), then drop this field with DROP FIELD",
        target.shown
    ))
}

/// How the type with the name `declared` stores a value: `integer`, `real`,
/// `text`, `blob` or `any`. `None` for a struct type, a union type, a type
/// over one of them, and a type that does not exist: the bytes of such a
/// value have a form that only its own type gives.
fn storage_class(schema: &Schema, declared: &str) -> Result<Option<String>> {
    let primitive = if schema
        .type_registry()
        .get(&type_registry_key(declared))
        .is_some()
    {
        let (primitive, chain) = schema.resolve_base_type_chain(declared)?;
        if chain
            .iter()
            .any(|type_def| type_def.is_struct() || type_def.is_union())
        {
            return Ok(None);
        }
        primitive
    } else {
        declared.to_lowercase()
    };
    Ok(crate::types::StrictType::named(&primitive).map(|_| {
        if primitive == "int" {
            "integer".to_string()
        } else {
            primitive
        }
    }))
}

/// The struct or union type that the type with the name `declared` is, when
/// the type is one, or is a domain over one.
pub(crate) fn composite_type_named<'a>(
    schema: &'a Schema,
    declared: &str,
) -> Option<&'a Arc<TypeDef>> {
    let mut type_def = schema.get_type_def_unchecked(declared)?;
    // A domain over a domain is a short chain. The bound is for a chain that
    // a damaged catalog closes.
    for _ in 0..32 {
        if type_def.is_struct() || type_def.is_union() {
            return Some(type_def);
        }
        if !type_def.is_domain {
            return None;
        }
        type_def = schema.get_type_def_unchecked(type_def.base())?;
    }
    None
}

/// The type of the field or the variant `member` of `type_def`.
fn member_type<'a>(
    schema: &'a Schema,
    type_def: &TypeDef,
    member: &str,
) -> Option<&'a Arc<TypeDef>> {
    let type_name = type_def
        .find_struct_field(member)
        .map(|(_, field)| field.type_name.as_str())
        .or_else(|| {
            type_def
                .find_union_variant(member)
                .map(|(_, variant)| variant.type_name.as_str())
        })?;
    composite_type_named(schema, type_name)
}

/// The text of a string literal, without its quotes.
fn string_literal(expr: &ast::Expr) -> Option<String> {
    match expr {
        ast::Expr::Literal(ast::Literal::String(text)) => Some(dequote(text)),
        _ => None,
    }
}

/// The name and the arguments of a call of the function `expr`.
fn function_call(expr: &ast::Expr) -> Option<(&str, &[Box<ast::Expr>])> {
    match expr {
        ast::Expr::FunctionCall { name, args, .. } => Some((name.as_str(), args.as_slice())),
        _ => None,
    }
}

fn is_function(name: &str, expected: &str) -> bool {
    name.eq_ignore_ascii_case(expected)
}

/// Whether `expr` is the literal NULL, also in parentheses.
fn is_null_literal(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Literal(ast::Literal::Null) => true,
        ast::Expr::Parenthesized(exprs) if exprs.len() == 1 => is_null_literal(&exprs[0]),
        _ => false,
    }
}

/// What an expression does with a value of a struct or union type.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Use {
    /// It uses the bytes of the value: as a key, or as the argument of a
    /// function that is not one of the two below.
    Whole,
    /// It takes a field, a variant or the name of the variant out of it.
    Member,
    /// It tests it for NULL.
    NullTest,
}

/// The expressions that the schema stores for one table, as they are written:
/// the keys and the WHERE clause of an index, a CHECK constraint, and the
/// expression of a generated column. Such an expression names only the
/// columns of its table, so the type of each part of it is known without the
/// binder.
struct TableExprs<'a> {
    /// The schema that has the types. A table of an attached database uses
    /// the types of the main database.
    types: &'a Schema,
    table: &'a Table,
}

impl<'a> TableExprs<'a> {
    fn column(&self, name: &str) -> Option<&'a Column> {
        self.table
            .columns()
            .iter()
            .find(|column| crate::schema::ident::same(self.types.ident_rules(), &column.name, name))
    }

    fn is_table_name(&self, name: &str) -> bool {
        crate::schema::ident::same(self.types.ident_rules(), self.table.name(), name)
    }

    /// The struct or union type of the values of `column`. A generated
    /// column whose own type is not one has the type of its expression. An
    /// array column has none: no expression takes a field of an element.
    fn column_type(&self, column: &Column, depth: usize) -> Option<&'a Arc<TypeDef>> {
        if column.is_array() {
            return None;
        }
        composite_type_named(self.types, &column.ty_str).or_else(|| {
            // A generated column cannot name itself, so the depth only
            // bounds a chain that a damaged schema closes.
            column
                .generated_expr()
                .filter(|_| depth < 32)
                .and_then(|expr| self.expr_type(expr, depth + 1))
        })
    }

    /// The struct or union type of the values of `expr`, when `expr` gives
    /// values of one.
    fn composite_type(&self, expr: &ast::Expr) -> Option<&'a Arc<TypeDef>> {
        self.expr_type(expr, 0)
    }

    fn expr_type(&self, expr: &ast::Expr, depth: usize) -> Option<&'a Arc<TypeDef>> {
        match expr {
            ast::Expr::Parenthesized(exprs) if exprs.len() == 1 => self.expr_type(&exprs[0], depth),
            ast::Expr::Id(name) | ast::Expr::Name(name) => self
                .column(name.as_str())
                .and_then(|column| self.column_type(column, depth)),
            ast::Expr::Qualified(..) | ast::Expr::DoublyQualified(..) => match self.named(expr)? {
                Named::Column(column, members) => {
                    let mut type_def = self.column_type(column, depth)?;
                    for member in members {
                        type_def = member_type(self.types, type_def, member)?;
                    }
                    Some(type_def)
                }
                Named::Unknown => None,
            },
            ast::Expr::FieldAccess { base, field, .. } => {
                member_type(self.types, self.expr_type(base, depth)?, field.as_str())
            }
            _ => {
                let (name, args) = function_call(expr)?;
                if (is_function(name, "struct_extract") || is_function(name, "union_extract"))
                    && args.len() == 2
                {
                    let member = string_literal(&args[1])?;
                    member_type(self.types, self.expr_type(&args[0], depth)?, &member)
                } else if is_function(name, "struct_set") && args.len() == 3 {
                    self.expr_type(&args[0], depth)
                } else {
                    None
                }
            }
        }
    }

    /// What the name `expr` names, or None when `expr` is not a name with
    /// one, two or three parts. The parts of such a name are read as the
    /// engine reads them in an expression of a table: `column`,
    /// `column.field`, `column.member.field`, `table.column`,
    /// `table.column.field` and `database.table.column`. A name with more
    /// parts does not parse. The name of the database is not checked: an
    /// expression of a table names no other table.
    fn named<'e>(&self, expr: &'e ast::Expr) -> Option<Named<'a, 'e>> {
        let parts: Vec<&'e str> = match expr {
            ast::Expr::Id(name) | ast::Expr::Name(name) => vec![name.as_str()],
            ast::Expr::Qualified(first, second) => vec![first.as_str(), second.as_str()],
            ast::Expr::DoublyQualified(first, second, third) => {
                vec![first.as_str(), second.as_str(), third.as_str()]
            }
            _ => return None,
        };
        // The number of parts before the column: none, the table, or the
        // database and the table.
        let mut readings = (0..parts.len()).filter_map(|before| {
            let is_this_table = match before {
                0 => true,
                1 => self.is_table_name(parts[0]),
                _ => self.is_table_name(parts[1]),
            };
            let column = self.column(parts[before]).filter(|_| is_this_table)?;
            Some(Named::Column(column, parts[before + 1..].to_vec()))
        });
        // `table.rowid` and `database.table.rowid`, where no column has the
        // name: the rowid is an integer.
        let is_rowid = parts.len() > 1
            && self.is_table_name(parts[parts.len() - 2])
            && crate::translate::planner::ROWID_STRS.iter().any(|name| {
                crate::schema::ident::same(self.types.ident_rules(), name, parts[parts.len() - 1])
            });
        Some(match (readings.next(), readings.next()) {
            (Some(reading), None) => reading,
            // A name without a part before it that is no column is another
            // thing than a column: a text in double quotes, or `rowid`.
            (None, _) if parts.len() == 1 || is_rowid => return None,
            // No reading, or more than one: a column that has the name of
            // its table.
            _ => Named::Unknown,
        })
    }

    /// The column that `expr` is: `column`, `table.column` or
    /// `database.table.column`.
    fn column_of(&self, expr: &ast::Expr) -> Option<&'a Column> {
        match self.named(expr)? {
            Named::Column(column, members) if members.is_empty() => Some(column),
            Named::Column(..) | Named::Unknown => None,
        }
    }

    /// Whether `expr` is a name with more than one part that
    /// [TableExprs::named] cannot read. The checks give the safe answer for
    /// such a name.
    fn is_unknown_name(&self, expr: &ast::Expr) -> bool {
        matches!(self.named(expr), Some(Named::Unknown))
    }

    /// Whether `expr` uses a whole value of a type for which `holds` is true
    /// of the name of the type: it does something else with the value than
    /// to take a field, a variant or the name of the variant out of it, or
    /// to test it for NULL. Those give the same answer for each stored form
    /// of a value. Each other use, as a key or as the argument of a
    /// function, can see the bytes of the value.
    ///
    /// A column of arrays whose elements hold the type is used whole
    /// wherever it is named, but in a test for NULL: no expression takes a
    /// field out of an element without the bytes of the element. A generated
    /// column is what its expression is, so a name of one is checked as its
    /// expression.
    fn uses_whole_value(&self, expr: &ast::Expr, holds: &dyn Fn(&str) -> bool) -> Result<bool> {
        self.uses_whole_value_as(expr, holds, Use::Whole, 0)
    }

    fn uses_whole_value_as(
        &self,
        root: &ast::Expr,
        holds: &dyn Fn(&str) -> bool,
        use_of_root: Use,
        depth: usize,
    ) -> Result<bool> {
        // A generated column cannot name itself, so only a damaged schema
        // has a chain this long. Such a schema gets the safe answer.
        if depth > 32 {
            return Ok(true);
        }
        // What the expression does with each value that it only looks into.
        let mut uses: FxHashMap<*const ast::Expr, Use> = FxHashMap::default();
        if use_of_root != Use::Whole {
            uses.insert(root as *const ast::Expr, use_of_root);
        }
        // The walk visits an expression before its parts, so the use of an
        // expression is known when its parts get theirs.
        walk_expr_with_subqueries(root, &mut |expr| {
            let own_use = uses.get(&(expr as *const ast::Expr)).copied();
            match expr {
                ast::Expr::IsNull(operand) | ast::Expr::NotNull(operand) => {
                    uses.insert(&**operand as *const ast::Expr, Use::NullTest);
                }
                // `v IS NULL` and `v IS NOT NULL` are written with a literal.
                ast::Expr::Binary(lhs, ast::Operator::Is | ast::Operator::IsNot, rhs) => {
                    if is_null_literal(rhs) {
                        uses.insert(&**lhs as *const ast::Expr, Use::NullTest);
                    }
                    if is_null_literal(lhs) {
                        uses.insert(&**rhs as *const ast::Expr, Use::NullTest);
                    }
                }
                ast::Expr::FieldAccess { base, .. } => {
                    uses.insert(&**base as *const ast::Expr, Use::Member);
                }
                ast::Expr::Parenthesized(exprs) if exprs.len() == 1 => {
                    // The parentheses are the value.
                    if let Some(own_use) = own_use {
                        uses.insert(&*exprs[0] as *const ast::Expr, own_use);
                    }
                }
                _ => {
                    if let Some((name, args)) = function_call(expr) {
                        let looks_into = ["struct_extract", "union_extract", "union_tag"]
                            .iter()
                            .any(|function| is_function(name, function));
                        if looks_into && !args.is_empty() {
                            uses.insert(&*args[0] as *const ast::Expr, Use::Member);
                        }
                        // struct_set() copies the value that it changes. When
                        // only a field of the copy is read, only a field of
                        // that value is.
                        if is_function(name, "struct_set") && args.len() == 3 {
                            if let Some(own_use) = own_use {
                                uses.insert(&*args[0] as *const ast::Expr, own_use);
                            }
                        }
                        // hex() of a value is NULL when the value is, and
                        // only then. A test of it for NULL tests the value.
                        if is_function(name, "hex")
                            && args.len() == 1
                            && own_use == Some(Use::NullTest)
                        {
                            uses.insert(&*args[0] as *const ast::Expr, Use::NullTest);
                        }
                    }
                }
            }
            Ok(WalkControl::Continue)
        })?;
        let mut is_used = false;
        let mut generated: Vec<(&'a ast::Expr, Use)> = Vec::new();
        walk_expr_with_subqueries(root, &mut |expr| {
            let is_parentheses =
                matches!(expr, ast::Expr::Parenthesized(exprs) if exprs.len() == 1);
            if is_parentheses {
                return Ok(WalkControl::Continue);
            }
            let own_use = uses
                .get(&(expr as *const ast::Expr))
                .copied()
                .unwrap_or(Use::Whole);
            if own_use == Use::Whole
                && self
                    .composite_type(expr)
                    .is_some_and(|type_def| holds(type_def.stored_name()))
            {
                is_used = true;
            }
            if self.is_unknown_name(expr) {
                is_used = true;
            }
            if let Some(column) = self.column_of(expr) {
                if column.is_array() && own_use != Use::NullTest && holds(&column.ty_str) {
                    is_used = true;
                }
                if let Some(generated_expr) = column.generated_expr() {
                    generated.push((generated_expr, own_use));
                }
            }
            Ok(WalkControl::Continue)
        })?;
        for (generated_expr, use_of_column) in generated {
            if is_used {
                break;
            }
            is_used = self.uses_whole_value_as(generated_expr, holds, use_of_column, depth + 1)?;
        }
        Ok(is_used)
    }

    /// Whether a key on `column` compares whole values of a type for which
    /// `holds` is true: the column has such a type, or it is a generated
    /// column whose expression uses such a value.
    fn key_column_holds(&self, column: &Column, holds: &dyn Fn(&str) -> bool) -> Result<bool> {
        if holds(&column.ty_str) {
            return Ok(true);
        }
        match column.generated_expr() {
            Some(expr) => self.uses_whole_value(expr, holds),
            None => Ok(false),
        }
    }

    /// Whether `expr` itself, and not a part of it, names the field `field`
    /// of the struct type `type_key`.
    fn names_field_at(&self, expr: &ast::Expr, type_key: &str, field: &FieldNames) -> bool {
        let is_the_type = |type_def: Option<&Arc<TypeDef>>| {
            type_def.is_some_and(|type_def| type_def.registry_key() == type_key)
        };
        match expr {
            ast::Expr::Qualified(..) | ast::Expr::DoublyQualified(..) => match self.named(expr) {
                // Each member of the path is a field of the type before it.
                Some(Named::Column(column, members)) => {
                    let mut type_def = self.column_type(column, 0);
                    members.into_iter().any(|member| {
                        let is_named = is_the_type(type_def) && field.is(member);
                        type_def =
                            type_def.and_then(|type_def| member_type(self.types, type_def, member));
                        is_named
                    })
                }
                Some(Named::Unknown) | None => field.is_named_in(expr),
            },
            ast::Expr::FieldAccess {
                base, field: name, ..
            } => {
                field.is(name.as_str())
                    && (is_the_type(self.composite_type(base)) || self.is_unknown_name(base))
            }
            _ => function_call(expr).is_some_and(|(name, args)| {
                (is_function(name, "struct_extract") || is_function(name, "struct_set"))
                    && args.len() >= 2
                    && string_literal(&args[1]).is_some_and(|literal| field.is(&literal))
                    && (is_the_type(self.composite_type(&args[0]))
                        || self.is_unknown_name(&args[0]))
            }),
        }
    }
}

/// What a name in an expression of a table names (see [TableExprs::named]).
enum Named<'a, 'e> {
    /// A column of the table, and the fields or variants that the name takes
    /// out of its value, from the outside in.
    Column(&'a Column, Vec<&'e str>),
    /// The parts of the name have no reading, or more than one.
    Unknown,
}

/// The names that an expression can have for one field of a struct type.
struct FieldNames<'a> {
    /// The name as the schema has it. A name that the stored statement has
    /// in quotes has the quotes in it, and `struct_extract()` finds the field
    /// by this name.
    stored: &'a str,
    /// The name without quotes.
    plain: String,
}

impl<'a> FieldNames<'a> {
    fn new(stored: &'a str) -> Self {
        Self {
            stored,
            plain: dequote(stored),
        }
    }

    fn is(&self, name: &str) -> bool {
        name.eq_ignore_ascii_case(self.stored) || name.eq_ignore_ascii_case(&self.plain)
    }

    /// Whether `expr` names a field with one of the names, of any type. This
    /// is for the expressions whose parts have types that only the binder
    /// knows: the body of a view or of a trigger reads several tables, under
    /// other names. It is also true for a field of this name of another
    /// struct type, and for a column of this name that is written with its
    /// table.
    fn is_named_in(&self, expr: &ast::Expr) -> bool {
        match expr {
            ast::Expr::Qualified(_, name) => self.is(name.as_str()),
            ast::Expr::DoublyQualified(_, second, third) => {
                self.is(second.as_str()) || self.is(third.as_str())
            }
            ast::Expr::FieldAccess { field, .. } => self.is(field.as_str()),
            _ => function_call(expr).is_some_and(|(name, args)| {
                (is_function(name, "struct_extract") || is_function(name, "struct_set"))
                    && args.len() >= 2
                    && string_literal(&args[1]).is_some_and(|literal| self.is(&literal))
            }),
        }
    }
}

/// Describes the first stored expression, in any database, that names the
/// field at `position` of the struct type `type_def`. The expressions of a
/// table are checked with the types of their parts, so a field of the same
/// name of another struct type is not found. The body of a view, of a
/// trigger and of a policy, and the CHECK of a domain, are checked by the
/// name of the field only (see [FieldNames::is_named_in]).
fn find_field_dependent(
    resolver: &Resolver,
    type_def: &TypeDef,
    position: usize,
) -> Result<Option<String>> {
    let types = resolver.schema();
    let Some(struct_def) = type_def.struct_def() else {
        return Ok(None);
    };
    let field = FieldNames::new(&struct_def.fields[position].name);
    let type_key = type_def.registry_key();
    for domain in types
        .type_registry()
        .values()
        .filter(|domain| domain.is_domain)
    {
        for check in &domain.domain_checks {
            let mut is_named = false;
            walk_expr_with_subqueries(&check.check, &mut |expr| {
                is_named |= field.is_named_in(expr);
                Ok(WalkControl::Continue)
            })?;
            if is_named {
                return Ok(Some(format!("domain {}", domain.display_name())));
            }
        }
    }
    find_in_any_database(resolver, |schema| {
        let mut dependent = None;
        walk_schema_expressions(
            schema,
            resolver.catalog.dialect.as_ref(),
            &mut |namespace, owner, expr| {
                if dependent.is_some() {
                    return Ok(WalkControl::SkipChildren);
                }
                // The walk calls this for each part of an expression, so only
                // the part at hand is checked here.
                let is_named = match owner {
                    SchemaExprOwner::ColumnDefault { table, .. }
                    | SchemaExprOwner::GeneratedColumn { table, .. }
                    | SchemaExprOwner::CheckConstraint { table, .. } => {
                        TableExprs { types, table }.names_field_at(expr, &type_key, &field)
                    }
                    SchemaExprOwner::Index(index) => {
                        match schema.get_table(namespace, &index.table_name) {
                            Some(table) => TableExprs {
                                types,
                                table: &table,
                            }
                            .names_field_at(expr, &type_key, &field),
                            None => field.is_named_in(expr),
                        }
                    }
                    SchemaExprOwner::Policy { .. }
                    | SchemaExprOwner::View(_)
                    | SchemaExprOwner::MaterializedView(_)
                    | SchemaExprOwner::Trigger(_) => field.is_named_in(expr),
                };
                if is_named {
                    dependent = Some(owner.to_string());
                }
                Ok(WalkControl::Continue)
            },
        )?;
        Ok(dependent)
    })
}

/// Describes the first statement that the schema stores, in any database,
/// which writes a `struct_pack()` that is accepted now and is refused after
/// the field `to_drop` is dropped: it has a value other than NULL at the
/// position of the field. Such a statement is the DEFAULT of a column, and an
/// INSERT or an UPDATE in the body of a trigger. The check is the one that a
/// statement gets when it is compiled (see
/// `translate::expr::struct_value_check`), so it sees what that one sees.
fn find_value_at_position(resolver: &Resolver, to_drop: &FieldToDrop) -> Result<Option<String>> {
    let types = resolver.schema();
    let is_refused = |expr: &ast::Expr, column: &Column| {
        crate::translate::expr::is_refused_after_drop(expr, column, types, to_drop)
    };
    find_in_any_database(resolver, |schema| {
        // The table that a statement in the body of a trigger writes: one
        // of the database of the trigger, or the one that the name finds in
        // the databases of the connection, in the order in which a statement
        // looks for a table without the name of its database. A TEMP trigger
        // writes a table of the main or of an attached database so.
        let table_named = |name: &str| -> Option<Arc<Table>> {
            let table_of = |schema: &Schema, name: &str| {
                schema
                    .namespace_ids()
                    .find_map(|namespace| schema.get_table(namespace, name))
            };
            table_of(schema, name).or_else(|| {
                let found = resolver
                    .resolve_unqualified_existing(name, |schema, namespace, name| {
                        schema.get_table(namespace, name).is_some()
                    })
                    .ok()?;
                resolver.with_schema(found.database_id, |schema| schema.get_table(found.id, name))
            })
        };
        for namespace in schema.namespace_ids() {
            for table in schema.tables(namespace) {
                for column in table.columns() {
                    if column
                        .default
                        .as_deref()
                        .is_some_and(|default| is_refused(default, column))
                    {
                        return Ok(Some(format!(
                            "the DEFAULT of column {} of table {}",
                            column.name.as_str(),
                            table.legacy_name()
                        )));
                    }
                }
            }
            for trigger in schema.triggers(namespace) {
                let is_refused_in = |table_name: &str, sets: &[ast::Set]| {
                    let Some(table) = table_named(table_name) else {
                        return false;
                    };
                    let exprs = TableExprs {
                        types,
                        table: table.as_ref(),
                    };
                    sets.iter().any(|set| {
                        written_values(set).into_iter().any(|(name, value)| {
                            exprs
                                .column(name)
                                .is_some_and(|column| is_refused(value, column))
                        })
                    })
                };
                let is_refused = trigger.commands.iter().any(|command| match command {
                    ast::TriggerCmd::Update { tbl_name, sets, .. } => {
                        is_refused_in(tbl_name.as_str(), sets)
                    }
                    ast::TriggerCmd::Insert {
                        tbl_name,
                        col_names,
                        select,
                        upsert,
                        ..
                    } => {
                        let mut upserts = std::iter::successors(upsert.as_deref(), |upsert| {
                            upsert.next.as_deref()
                        });
                        let is_refused_in_upsert = upserts.any(|upsert| match &upsert.do_clause {
                            ast::UpsertDo::Set { sets, .. } => {
                                is_refused_in(tbl_name.as_str(), sets)
                            }
                            ast::UpsertDo::Nothing => false,
                        });
                        is_refused_in_upsert
                            || table_named(tbl_name.as_str()).is_some_and(|table| {
                                inserted_values(table.as_ref(), col_names, select)
                                    .into_iter()
                                    .any(|(column, value)| is_refused(value, column))
                            })
                    }
                    ast::TriggerCmd::Delete { .. } | ast::TriggerCmd::Select(_) => false,
                });
                if is_refused {
                    return Ok(Some(format!("trigger {}", trigger.name)));
                }
            }
        }
        Ok(None)
    })
}

/// The column names and the values of one assignment of `SET`. `(a, b) =
/// (1, 2)` has a value for each of its names.
fn written_values(set: &ast::Set) -> Vec<(&str, &ast::Expr)> {
    match (set.col_names.as_slice(), &*set.expr) {
        ([name], value) => vec![(name.as_str(), value)],
        (names, ast::Expr::Parenthesized(values)) if names.len() == values.len() => names
            .iter()
            .zip(values)
            .map(|(name, value)| (name.as_str(), &**value))
            .collect(),
        _ => Vec::new(),
    }
}

/// The columns and the values of an INSERT that has one row of `VALUES`, as
/// the INSERT maps them: without a list of columns it writes the columns of
/// the table in their order, without the hidden and the generated ones, and
/// a name in the list can be a name of the rowid, which is no column.
fn inserted_values<'a>(
    table: &'a Table,
    col_names: &[ast::Name],
    select: &'a ast::Select,
) -> Vec<(&'a Column, &'a ast::Expr)> {
    let ast::OneSelect::Values(rows) = &select.body.select else {
        return Vec::new();
    };
    let ([row], true) = (rows.as_slice(), select.body.compounds.is_empty()) else {
        return Vec::new();
    };
    // A list that the INSERT refuses writes nothing.
    let Ok(targets) =
        crate::translate::insert::bind_insert_columns(table, col_names.to_vec(), row.len())
    else {
        return Vec::new();
    };
    targets
        .iter()
        .zip(row)
        .filter_map(|(target, value)| Some((target.column(table)?, &**value)))
        .collect()
}

/// Describes the first key, in any database, that compares whole values of
/// the struct type `type_key`, or of a type that holds a value of it: a
/// PRIMARY KEY or UNIQUE column, a column of a foreign key on either side of
/// it, a column of an index, an index key that is an expression which gives
/// or uses such a value, and the WHERE clause of a partial index which uses
/// one.
///
/// The engine compares two values of a struct or union type by their bytes.
/// A key that takes a field out of the value (`struct_extract(c, 'f')`) is
/// not found: it has the same key for each stored form of a value.
fn find_whole_value_key(resolver: &Resolver, type_key: &str) -> Result<Option<String>> {
    let types = resolver.schema();
    let holds_named = |declared: &str| type_holds_type(types, declared, type_key);
    let holds = |declared: &str| holds_named(declared);
    find_in_any_database(resolver, |schema| {
        for namespace in schema.namespace_ids() {
            for table in schema.tables(namespace) {
                let exprs = TableExprs {
                    types,
                    table: table.as_ref(),
                };
                for column in table.columns() {
                    let is_unique = table.btree().is_some_and(|btree| {
                        btree.unique_sets.iter().any(|set| {
                            set.columns.iter().any(|key| {
                                crate::schema::ident::same(
                                    types.ident_rules(),
                                    &key.name,
                                    &column.name,
                                )
                            })
                        })
                    });
                    if (column.primary_key() || is_unique)
                        && exprs.key_column_holds(column, &holds)?
                    {
                        return Ok(Some(format!(
                            "key column {} of table {}",
                            column.name.as_str(),
                            table.legacy_name()
                        )));
                    }
                }
            }
            for index in schema.indexes(namespace) {
                let Some(table) = schema.get_table(namespace, &index.table_name) else {
                    continue;
                };
                let exprs = TableExprs {
                    types,
                    table: table.as_ref(),
                };
                let mut is_whole_value_key = false;
                for key in &index.columns {
                    is_whole_value_key |= match (&key.expr, table.columns().get(key.pos_in_table)) {
                        (Some(expr), _) => exprs.uses_whole_value(expr, &holds)?,
                        (None, Some(column)) => exprs.key_column_holds(column, &holds)?,
                        (None, None) => false,
                    };
                }
                if let Some(where_clause) = &index.where_clause {
                    is_whole_value_key |= exprs.uses_whole_value(where_clause, &holds)?;
                }
                if is_whole_value_key {
                    return Ok(Some(format!(
                        "index {} on table {}",
                        index.name.as_str(),
                        table.legacy_name()
                    )));
                }
            }
        }
        // The foreign keys come after the keys of each table, so that the
        // error names the PRIMARY KEY of a parent table where it has one.
        for namespace in schema.namespace_ids() {
            for table in schema.tables(namespace) {
                let exprs = TableExprs {
                    types,
                    table: table.as_ref(),
                };
                // A foreign key compares the whole value of each of its
                // columns with the key of the other table, which need not
                // be a PRIMARY KEY or UNIQUE column of a type that holds
                // the struct: the parent key of a struct column can be a
                // BLOB.
                let btree = table.btree();
                let foreign_keys = btree.iter().flat_map(|btree| btree.foreign_keys.iter());
                for foreign_key in foreign_keys {
                    for name in &foreign_key.child_columns {
                        let Some(column) = exprs.column(name) else {
                            continue;
                        };
                        if exprs.key_column_holds(column, &holds)? {
                            return Ok(Some(format!(
                                "foreign key column {} of table {}",
                                column.name.as_str(),
                                table.legacy_name()
                            )));
                        }
                    }
                    let Some(parent) = schema.get_table(
                        foreign_key.parent_namespace,
                        foreign_key.parent_table.as_str(),
                    ) else {
                        continue;
                    };
                    let parent_exprs = TableExprs {
                        types,
                        table: parent.as_ref(),
                    };
                    for name in &foreign_key.parent_columns {
                        let Some(column) = parent_exprs.column(name) else {
                            continue;
                        };
                        if parent_exprs.key_column_holds(column, &holds)? {
                            return Ok(Some(format!(
                                "column {} of table {}, which a foreign key of table {} references,",
                                column.name.as_str(),
                                parent.legacy_name(),
                                table.legacy_name()
                            )));
                        }
                    }
                }
            }
        }
        Ok(None)
    })
}
