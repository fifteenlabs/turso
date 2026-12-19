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
    check_new_member_type, check_plain_member_type, emit_schema_cookie, emit_type_definition,
    find_in_any_database, kind_of, plain_member_name, stored_member_type, type_def_references,
    TypeText,
};
use crate::schema::{type_registry_key, Column, Index, Schema, StructDef, Table, TypeDef};
use crate::sync::Arc;
use crate::translate::emitter::Resolver;
use crate::translate::expr::{extract_string_literal, is_null_literal, FieldToDrop, WalkControl};
use crate::translate::update::split_update_set_values;
use crate::translate::ProgramBuilder;
use crate::types::StrictType;
use crate::util::{
    column_declared_type, dequote, walk_expr_with_subqueries, walk_schema_expressions,
    SchemaExprOwner,
};
use crate::{ast, bail_parse_error, Connection, LimboError, Result, MAIN_DB_ID};
use rustc_hash::{FxHashMap, FxHashSet};

/// A change of the fields of the stored statement of a struct type, which
/// has the fields of the second argument in the schema. Returns false when
/// the statement changes nothing.
type Change<'a> = dyn Fn(&mut Vec<ast::TypeField>, &StructDef) -> Result<bool> + 'a;

/// Translates a change of a field of the struct type `type_def`, whose row
/// in the catalog has the name `row_name`. `None` when `body` is another
/// form of ALTER TYPE.
pub(super) fn translate(
    row_name: &str,
    type_def: &TypeDef,
    body: &ast::AlterTypeBody,
    resolver: &Resolver,
    connection: &Arc<Connection>,
    program: &mut ProgramBuilder,
) -> Option<Result<()>> {
    let change: Box<Change> = match body {
        ast::AlterTypeBody::AddField {
            field,
            if_not_exists,
        } => Box::new(move |fields, _| {
            add_field(fields, type_def, field, *if_not_exists, row_name, resolver)
        }),
        ast::AlterTypeBody::DropField { name, if_exists } => Box::new(move |fields, struct_def| {
            drop_field(fields, struct_def, type_def, name, *if_exists, resolver)
        }),
        ast::AlterTypeBody::RenameField { from, to } => Box::new(move |fields, struct_def| {
            rename_field(fields, struct_def, type_def, from, to, resolver)
        }),
        ast::AlterTypeBody::AlterFieldType { name, field_type } => Box::new(move |fields, _| {
            alter_field_type(fields, type_def, name, field_type, resolver)
        }),
        _ => return None,
    };
    Some(change_fields(
        row_name, type_def, &*change, resolver, connection, program,
    ))
}

/// Stores the struct type `type_def` again with the fields that `change`
/// gives it.
fn change_fields(
    row_name: &str,
    type_def: &TypeDef,
    change: &Change,
    resolver: &Resolver,
    connection: &Arc<Connection>,
    program: &mut ProgramBuilder,
) -> Result<()> {
    let Some(struct_def) = type_def.struct_def() else {
        let kind = kind_of(type_def).unwrap_or("a type that is not a struct");
        bail_parse_error!(
            "cannot change a field of type {}: it is {kind}, not a struct",
            type_def.display_name()
        );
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
    if !change(fields, struct_def)? {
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

/// The position of the field `name` in `fields`. The name is compared
/// without its quotes and without its case. The place of a dropped field has
/// no name.
fn position_of(fields: &[ast::TypeField], name: &str) -> Option<usize> {
    fields
        .iter()
        .position(|field| !field.is_dropped() && field.name.as_str().eq_ignore_ascii_case(name))
}

/// `name` as a new field of `type_def` has it in the stored statement. Fails
/// when the name is one that is stored with quotes: such a field has the
/// quotes in its name, and `column.name` does not find it. CREATE TYPE makes
/// such fields. These statements do not make one more.
fn plain_field_name(name: &ast::Name, type_def: &TypeDef) -> Result<ast::Name> {
    let Some(plain) = plain_member_name(name) else {
        bail_parse_error!(
            "cannot name a field \"{}\" in type {}: the name is a keyword or needs quotes, and \
             the field would have the quotes in its name",
            name.as_str(),
            type_def.display_name()
        );
    };
    Ok(plain)
}

/// `ADD FIELD`: puts `field` after the fields of the type.
fn add_field(
    fields: &mut Vec<ast::TypeField>,
    type_def: &TypeDef,
    field: &ast::TypeField,
    if_not_exists: bool,
    row_name: &str,
    resolver: &Resolver,
) -> Result<bool> {
    let name = field.name.as_str();
    let shown = type_def.display_name();
    if position_of(fields, name).is_some() {
        if if_not_exists {
            return Ok(false);
        }
        bail_parse_error!("field {name} of type {shown} already exists");
    }
    let stored_name = plain_field_name(&field.name, type_def)?;
    if let Err(error) = check_new_member_type("field", row_name, shown, field, resolver) {
        return Err(position_word_error(field, resolver.schema()).unwrap_or(error));
    }
    if let Some(key) = find_whole_value_key(resolver, &type_def.registry_key())? {
        bail_parse_error!(
            "cannot add a field to type {shown}: {key} compares whole values of the type, and a \
             value that was stored without the field is not equal to the same value with the \
             field"
        );
    }
    fields.push(ast::TypeField {
        name: stored_name,
        field_type: stored_member_type(&field.field_type),
    });
    Ok(true)
}

/// The error for `ADD FIELD name type FIRST`, `BEFORE x` or `AFTER x`. The
/// parser of a type reads each word after the name of the field as a word of
/// the type, so `INT FIRST` gets here as the name of a type. `None` when the
/// words are the name of a type that exists, or have no such word after the
/// first one: a type can have the name `first`.
fn position_word_error(field: &ast::TypeField, schema: &Schema) -> Option<LimboError> {
    let written = column_declared_type(&field.field_type.name);
    let is_type = schema.get_type_def_unchecked(&written).is_some()
        || crate::util::is_builtin_strict_type(&written);
    let has_position_word = written.split_whitespace().skip(1).any(|word| {
        ["FIRST", "BEFORE", "AFTER"]
            .iter()
            .any(|position| word.eq_ignore_ascii_case(position))
    });
    (!is_type && has_position_word).then(|| {
        LimboError::ParseError(
            "ADD FIELD puts the new field after the last field of the type: FIRST, BEFORE and \
             AFTER are not supported"
                .to_string(),
        )
    })
}

/// `DROP FIELD`: leaves the place of the field, without its name and its
/// type. A later `ADD FIELD` then takes a new position and cannot read the
/// bytes that the stored values have for the dropped field.
fn drop_field(
    fields: &mut [ast::TypeField],
    struct_def: &StructDef,
    type_def: &TypeDef,
    name: &ast::Name,
    if_exists: bool,
    resolver: &Resolver,
) -> Result<bool> {
    let name = name.as_str();
    let shown = type_def.display_name();
    let Some(at) = position_of(fields, name) else {
        if if_exists {
            return Ok(false);
        }
        bail_parse_error!("no such field '{name}' in type {shown}");
    };
    if fields.iter().filter(|field| !field.is_dropped()).count() == 1 {
        bail_parse_error!(
            "cannot drop field {name} of type {shown}: it is the only field of the type"
        );
    }
    let type_key = type_def.registry_key();
    if let Some(owner) = find_field_dependent(resolver, &type_key, &struct_def.fields[at].name)? {
        bail_parse_error!("cannot drop field {name} of type {shown}: {owner} depends on it");
    }
    let to_drop = FieldToDrop {
        type_key: &type_key,
        position: at,
    };
    if let Some(owner) = find_value_at_position(resolver, &to_drop)? {
        bail_parse_error!(
            "cannot drop field {name} of type {shown}: {owner} writes a struct_pack() that has a \
             value at the position of the field, and each statement that runs it would fail. \
             Write NULL at that position first, or name the fields with struct_set()"
        );
    }
    if let Some(key) = find_whole_value_key(resolver, &type_key)? {
        bail_parse_error!(
            "cannot drop field {name} of type {shown}: {key} compares whole values of the type, \
             and a value that was stored with the field is not equal to the same value \
             without it"
        );
    }
    fields[at] = ast::TypeField::dropped();
    Ok(true)
}

/// `RENAME FIELD`: the field keeps its position, so no stored value changes.
fn rename_field(
    fields: &mut [ast::TypeField],
    struct_def: &StructDef,
    type_def: &TypeDef,
    from: &ast::Name,
    to: &ast::Name,
    resolver: &Resolver,
) -> Result<bool> {
    let shown = type_def.display_name();
    let Some(at) = position_of(fields, from.as_str()) else {
        bail_parse_error!("no such field '{}' in type {shown}", from.as_str());
    };
    if position_of(fields, to.as_str()).is_some_and(|other| other != at) {
        bail_parse_error!("field {} of type {shown} already exists", to.as_str());
    }
    let stored_name = plain_field_name(to, type_def)?;
    let type_key = type_def.registry_key();
    if let Some(owner) = find_field_dependent(resolver, &type_key, &struct_def.fields[at].name)? {
        bail_parse_error!(
            "cannot rename field {} of type {shown}: {owner} depends on it",
            from.as_str()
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
    type_def: &TypeDef,
    name: &ast::Name,
    field_type: &ast::Type,
    resolver: &Resolver,
) -> Result<bool> {
    let name = name.as_str();
    let shown = type_def.display_name();
    let Some(at) = position_of(fields, name) else {
        bail_parse_error!("no such field '{name}' in type {shown}");
    };
    let schema = resolver.schema();
    let new_type = check_plain_member_type("field", name, shown, field_type, schema)?;
    let old_name = column_declared_type(&fields[at].field_type.name);
    let new_name = column_declared_type(&field_type.name);
    // An enum has only its labels and a domain has its CHECK, and the stored
    // values were not checked against either.
    let unchecked = new_type.filter(|new_type| !new_type.is_struct() && !new_type.is_union());
    if let Some(kind) = unchecked.and_then(|new_type| kind_of(new_type)) {
        bail_parse_error!(
            "cannot change the type of field {name} of type {shown} from {old_name} to \
             {new_name}: {new_name} is {kind}, and the stored values are not checked against \
             it. Add a field of the new type with ADD FIELD, copy the values with UPDATE and \
             struct_set(), then drop this field with DROP FIELD"
        );
    }
    let new_class = storage_class(schema, &new_name)?;
    if new_class.is_none() || storage_class(schema, &old_name)? != new_class {
        bail_parse_error!(
            "cannot change the type of field {name} of type {shown} from {old_name} to \
             {new_name}: the stored values are not changed, so both types must store the same \
             kind of value (integer, real, text, blob or any). Add a field of the new type with \
             ADD FIELD, copy the values with UPDATE and struct_set(), then drop this field with \
             DROP FIELD"
        );
    }
    fields[at].field_type = stored_member_type(field_type);
    Ok(true)
}

/// How the type with the name `declared` stores a value. `None` for a struct
/// type, a union type, a type over one of them, and a type that does not
/// exist: the bytes of such a value have a form that only its own type
/// gives.
fn storage_class(schema: &Schema, declared: &str) -> Result<Option<StrictType>> {
    // The name of a type that the registry does not have is its own base.
    let (primitive, chain) = schema.resolve_base_type_chain(declared)?;
    if chain
        .iter()
        .any(|type_def| type_def.is_struct() || type_def.is_union())
    {
        return Ok(None);
    }
    Ok(StrictType::named(&primitive))
}

/// The struct or union type that the type with the name `declared` is, when
/// the type is one, or is a domain over one.
pub(crate) fn composite_type_named<'a>(
    schema: &'a Schema,
    declared: &str,
) -> Option<&'a Arc<TypeDef>> {
    composite_type_of(schema, schema.get_type_def_unchecked(declared)?)
}

/// The struct or union type that `type_def` is, when it is one, or is a
/// domain over one.
pub(crate) fn composite_type_of<'a>(
    schema: &'a Schema,
    mut type_def: &'a Arc<TypeDef>,
) -> Option<&'a Arc<TypeDef>> {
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

/// The name of the type of the field or the variant `member` of `type_def`.
pub(crate) fn member_type_name<'a>(type_def: &'a TypeDef, member: &str) -> Option<&'a str> {
    type_def
        .find_struct_field(member)
        .map(|(_, field)| field.type_name.as_str())
        .or_else(|| {
            type_def
                .find_union_variant(member)
                .map(|(_, variant)| variant.type_name.as_str())
        })
}

/// The struct or union type of the field or the variant `member` of
/// `type_def`.
pub(crate) fn member_type<'a>(
    schema: &'a Schema,
    type_def: &TypeDef,
    member: &str,
) -> Option<&'a Arc<TypeDef>> {
    composite_type_named(schema, member_type_name(type_def, member)?)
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

/// Whether `expr` is a name that the schema did not bind. Each expression
/// that a table stores is bound when the schema is read, so a table has no
/// such name. The checks give the safe answer for one.
fn is_unbound_name(expr: &ast::Expr) -> bool {
    matches!(
        expr,
        ast::Expr::Qualified(..) | ast::Expr::DoublyQualified(..)
    )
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

/// The expressions that the schema stores for one table, as the schema binds
/// them (see `Schema::bind_schema_expressions`): the keys and the WHERE
/// clause of an index, a CHECK constraint, and the expression of a generated
/// column. In a bound expression a column of the table is `Expr::Column`, and
/// `column.field` is `Expr::FieldAccess`, so the type of each part is known
/// and no name is read here.
struct TableExprs<'a> {
    /// The schema that has the types. A table of an attached database uses
    /// the types of the main database.
    types: &'a Schema,
    table: &'a Table,
}

impl<'a> TableExprs<'a> {
    fn new(types: &'a Schema, table: &'a Table) -> Self {
        Self { types, table }
    }

    /// The column of the table that `expr` is.
    fn column_of(&self, expr: &ast::Expr) -> Option<&'a Column> {
        match expr {
            ast::Expr::Column { column, .. } => self.table.columns().get(*column),
            _ => None,
        }
    }

    /// The struct or union type of the values of `column`. A generated
    /// column whose own type is not one has the type of its expression. An
    /// array column has none: no expression takes a field of an element.
    fn column_type(&self, column: &'a Column, depth: usize) -> Option<&'a Arc<TypeDef>> {
        if column.is_array() {
            return None;
        }
        composite_type_named(self.types, &column.ty_str).or_else(|| {
            // A generated column cannot name itself, so the depth only
            // bounds a chain that a damaged schema closes.
            column
                .bound_generated_expr()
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
            ast::Expr::Column { .. } => self
                .column_of(expr)
                .and_then(|column| self.column_type(column, depth)),
            ast::Expr::FieldAccess { base, field, .. } => {
                member_type(self.types, self.expr_type(base, depth)?, field.as_str())
            }
            _ => {
                let (name, args) = function_call(expr)?;
                if (is_function(name, "struct_extract") || is_function(name, "union_extract"))
                    && args.len() == 2
                {
                    let member = extract_string_literal(&args[1]).ok()?;
                    member_type(self.types, self.expr_type(&args[0], depth)?, &member)
                } else if is_function(name, "struct_set") && args.len() == 3 {
                    self.expr_type(&args[0], depth)
                } else {
                    None
                }
            }
        }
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
            if is_unbound_name(expr) {
                is_used = true;
            }
            if let Some(column) = self.column_of(expr) {
                if column.is_array() && own_use != Use::NullTest && holds(&column.ty_str) {
                    is_used = true;
                }
                if let Some(generated_expr) = column.bound_generated_expr() {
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
    fn key_column_holds(&self, column: &'a Column, holds: &dyn Fn(&str) -> bool) -> Result<bool> {
        if holds(&column.ty_str) {
            return Ok(true);
        }
        match column.bound_generated_expr() {
            Some(expr) => self.uses_whole_value(expr, holds),
            None => Ok(false),
        }
    }

    /// The first of the columns `names` on which a key compares whole values
    /// (see [TableExprs::key_column_holds]).
    fn first_key_column(
        &self,
        names: &[String],
        holds: &dyn Fn(&str) -> bool,
    ) -> Result<Option<&'a Column>> {
        for name in names {
            if let Some((_, column)) = self.table.get_column_by_name(name) {
                if self.key_column_holds(column, holds)? {
                    return Ok(Some(column));
                }
            }
        }
        Ok(None)
    }

    /// Whether `expr` itself, and not a part of it, names the field `field`
    /// of the struct type `type_key`. A value whose type is not known here
    /// can be a value of the type, so a field of this name of it counts.
    /// Only a value of another struct or union type has another field.
    fn names_field_at(&self, expr: &ast::Expr, type_key: &str, field: &FieldNames) -> bool {
        match field.value_named_in(expr) {
            Some(value) => match self.composite_type(value) {
                Some(type_def) => type_def.registry_key() == type_key,
                None => true,
            },
            None => is_unbound_name(expr) && field.is_named_in(expr),
        }
    }

    /// Whether a part of `expr` names the field (see
    /// [TableExprs::names_field_at]).
    fn names_field(&self, expr: &ast::Expr, type_key: &str, field: &FieldNames) -> Result<bool> {
        let mut is_named = false;
        walk_expr_with_subqueries(expr, &mut |part| {
            is_named = is_named || self.names_field_at(part, type_key, field);
            Ok(if is_named {
                WalkControl::SkipChildren
            } else {
                WalkControl::Continue
            })
        })?;
        Ok(is_named)
    }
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

    /// The value that `expr` takes a field with one of the names out of, or
    /// sets it in: the `v` of `v.name`, of `struct_extract(v, 'name')` and of
    /// `struct_set(v, 'name', ...)`.
    fn value_named_in<'e>(&self, expr: &'e ast::Expr) -> Option<&'e ast::Expr> {
        if let ast::Expr::FieldAccess { base, field, .. } = expr {
            return self.is(field.as_str()).then_some(&**base);
        }
        let (name, args) = function_call(expr)?;
        let is_named = (is_function(name, "struct_extract") || is_function(name, "struct_set"))
            && args.len() >= 2
            && extract_string_literal(&args[1]).is_ok_and(|literal| self.is(&literal));
        is_named.then(|| &*args[0])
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
            _ => self.value_named_in(expr).is_some(),
        }
    }
}

/// An expression that an index stores, as the walk of the schema gives it.
enum IndexExpr<'a> {
    /// A key that is an expression, or the WHERE clause, as the schema
    /// binds it.
    Bound(&'a ast::Expr),
    /// The expression of a generated column that is a key. It is checked as
    /// the expression of the column.
    OfGeneratedColumn,
    /// The schema did not bind it.
    Unbound,
}

impl<'a> IndexExpr<'a> {
    /// `expr` is a key or the WHERE clause of `index` as the index stores
    /// it, and not a part of one.
    fn of(index: &'a Index, expr: &ast::Expr) -> Self {
        let key = index.columns.iter().position(|column| {
            column
                .expr
                .as_deref()
                .is_some_and(|key| std::ptr::eq(key, expr))
        });
        let bound = index.bound.as_ref();
        let bound = match key {
            Some(position) if index.columns[position].expression().is_none() => {
                return Self::OfGeneratedColumn;
            }
            Some(position) => bound.and_then(|bound| bound.keys.get(position)?.as_ref()),
            None => bound.and_then(|bound| bound.where_clause.as_ref()),
        };
        bound.map_or(Self::Unbound, Self::Bound)
    }
}

/// Describes the first stored expression, in any database, that names the
/// field `field` of the struct type `type_key`. `field` is the name as the
/// schema has it. The expressions of a table, other than a DEFAULT, are
/// checked as the schema binds them, with the types of their parts, so a
/// field of the same name of another struct type is not found. The DEFAULT
/// of a column, the body of a view, of a trigger and of a policy, and the
/// CHECK of a domain, are checked by the name of the field only (see
/// [FieldNames::is_named_in]). A DEFAULT names no column, so the name is all
/// that it has.
fn find_field_dependent(
    resolver: &Resolver,
    type_key: &str,
    field: &str,
) -> Result<Option<String>> {
    let types = resolver.schema();
    let field = FieldNames::new(field);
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
                // The bound form of an expression of a table is checked as
                // a whole when the walk gets to the expression as it is
                // written, and the walk then goes on after it. The walk
                // calls this for each part of every other expression, so
                // only the part at hand is checked.
                let index_table = match owner {
                    SchemaExprOwner::Index(index) => schema.get_table(namespace, &index.table_name),
                    _ => None,
                };
                let bound = match owner {
                    SchemaExprOwner::GeneratedColumn { table, column } => {
                        column.bound_generated_expr().map(|bound| (table, bound))
                    }
                    SchemaExprOwner::CheckConstraint { table, constraint } => {
                        constraint.bound.as_ref().map(|bound| (table, bound))
                    }
                    SchemaExprOwner::Index(index) => match IndexExpr::of(index, expr) {
                        IndexExpr::Bound(bound) => index_table.as_deref().zip(Some(bound)),
                        IndexExpr::OfGeneratedColumn => return Ok(WalkControl::SkipChildren),
                        IndexExpr::Unbound => None,
                    },
                    SchemaExprOwner::ColumnDefault { .. }
                    | SchemaExprOwner::Policy { .. }
                    | SchemaExprOwner::View(_)
                    | SchemaExprOwner::MaterializedView(_)
                    | SchemaExprOwner::Trigger(_) => None,
                };
                let (is_named, control) = match bound {
                    Some((table, bound)) => (
                        TableExprs::new(types, table).names_field(bound, type_key, &field)?,
                        WalkControl::SkipChildren,
                    ),
                    None => (field.is_named_in(expr), WalkControl::Continue),
                };
                if is_named {
                    dependent = Some(owner.to_string());
                }
                Ok(control)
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
                    sets.iter().any(|set| {
                        written_values(set).into_iter().any(|(name, value)| {
                            table
                                .get_column_by_name(name)
                                .is_some_and(|(_, column)| is_refused(&value, column))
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

/// The column names and the values of one assignment of `SET`, as UPDATE
/// maps them. `(a, b) = (1, 2)` has a value for each of its names. An
/// assignment that UPDATE refuses writes nothing.
fn written_values(set: &ast::Set) -> Vec<(&str, Box<ast::Expr>)> {
    let Ok(values) = split_update_set_values(set.expr.clone(), set.col_names.len()) else {
        return Vec::new();
    };
    set.col_names
        .iter()
        .map(ast::Name::as_str)
        .zip(values)
        .collect()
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

/// The keys of the types that are the type `type_key` or hold a value of
/// it: as a field, as a variant, as the base of a domain, or through a type
/// that holds it.
fn types_holding(types: &Schema, type_key: &str) -> FxHashSet<String> {
    let mut holding = FxHashSet::default();
    holding.insert(type_key.to_string());
    loop {
        let found: Vec<String> = types
            .type_registry()
            .iter()
            .filter(|(key, type_def)| {
                !holding.contains(*key)
                    && type_def_references(type_def)
                        .0
                        .into_iter()
                        .any(|name| holding.contains(&type_registry_key(name)))
            })
            .map(|(key, _)| key.clone())
            .collect();
        if found.is_empty() {
            return holding;
        }
        holding.extend(found);
    }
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
    let holding = types_holding(types, type_key);
    let holds = |declared: &str| holding.contains(&type_registry_key(declared));
    find_in_any_database(resolver, |schema| {
        for namespace in schema.namespace_ids() {
            for table in schema.tables(namespace) {
                let exprs = TableExprs::new(types, table.as_ref());
                for column in table.columns() {
                    let is_unique = || {
                        table.btree().is_some_and(|btree| {
                            btree.unique_sets.iter().any(|set| {
                                set.columns.iter().any(|key| {
                                    crate::schema::ident::same(
                                        types.ident_rules(),
                                        &key.name,
                                        &column.name,
                                    )
                                })
                            })
                        })
                    };
                    if exprs.key_column_holds(column, &holds)?
                        && (column.primary_key() || is_unique())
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
                let exprs = TableExprs::new(types, table.as_ref());
                // An expression that the schema did not bind gets the safe
                // answer.
                let uses_whole_value = |bound: Option<&ast::Expr>| match bound {
                    Some(bound) => exprs.uses_whole_value(bound, &holds),
                    None => Ok(true),
                };
                let bound = index.bound.as_ref();
                let mut is_whole_value_key = false;
                for (position, key) in index.columns.iter().enumerate() {
                    let bound_key = bound.and_then(|bound| bound.keys.get(position)?.as_ref());
                    // A key that is a generated column is checked as the
                    // column.
                    let column = table.columns().get(key.pos_in_table);
                    is_whole_value_key |= match (key.expression(), column) {
                        (Some(_), _) => uses_whole_value(bound_key)?,
                        (None, Some(column)) => exprs.key_column_holds(column, &holds)?,
                        (None, None) => false,
                    };
                }
                if index.where_clause.is_some() {
                    is_whole_value_key |=
                        uses_whole_value(bound.and_then(|bound| bound.where_clause.as_ref()))?;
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
                // A foreign key compares the whole value of each of its
                // columns with the key of the other table, which need not
                // be a PRIMARY KEY or UNIQUE column of a type that holds
                // the struct: the parent key of a struct column can be a
                // BLOB.
                let btree = table.btree();
                let foreign_keys = btree.iter().flat_map(|btree| btree.foreign_keys.iter());
                for foreign_key in foreign_keys {
                    let child = TableExprs::new(types, table.as_ref());
                    if let Some(column) =
                        child.first_key_column(&foreign_key.child_columns, &holds)?
                    {
                        return Ok(Some(format!(
                            "foreign key column {} of table {}",
                            column.name.as_str(),
                            table.legacy_name()
                        )));
                    }
                    let Some(parent) = schema.get_table(
                        foreign_key.parent_namespace,
                        foreign_key.parent_table.as_str(),
                    ) else {
                        continue;
                    };
                    let parent_exprs = TableExprs::new(types, parent.as_ref());
                    if let Some(column) =
                        parent_exprs.first_key_column(&foreign_key.parent_columns, &holds)?
                    {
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
        Ok(None)
    })
}
