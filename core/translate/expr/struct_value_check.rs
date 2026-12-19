//! A check, when a statement is compiled, of `struct_pack()` that writes a
//! column of a struct type.
//!
//! `struct_pack()` puts its values at the positions 0, 1, 2 and so on. It
//! does not know the type that the value is for. The type of the column
//! gives it here, and two mistakes that no later step finds are refused:
//!
//! - More values than the type has positions. A later `ALTER TYPE ... ADD
//!   FIELD` would read the extra value as the value of the new field.
//! - A value other than NULL at the position of a field that `ALTER TYPE
//!   ... DROP FIELD` dropped. A writer that packs only the fields that the
//!   type still has puts each value after the dropped field one position too
//!   early.
//!
//! Fewer values than positions are accepted: the fields that have no value
//! read NULL, and this is what the statements that were written before an
//! `ADD FIELD` do.
//!
//! The check reads only what the statement writes. It does not see a value
//! that a parameter binds, that a SELECT gives, or that one of several rows
//! of a VALUES clause has.
//!
//! `ALTER TYPE ... DROP FIELD` runs the same check on the statements that
//! the schema stores, against the type as it is after the field is dropped
//! (see [is_refused_after_drop]): a trigger or a DEFAULT that the check
//! refuses after the change would stop each write that runs it.

use crate::schema::{Column, Schema, TypeDef};
use crate::sync::Arc;
use crate::translate::emitter::Resolver;
use crate::translate::schema::{composite_type_named, member_type};
use crate::translate::ProgramBuilder;
use crate::{ast, bail_parse_error, Result};

/// A field of a struct type that `ALTER TYPE ... DROP FIELD` is about to
/// drop. The check reads the type as it is after that.
pub(crate) struct FieldToDrop<'a> {
    /// The key of the type in the registry of types.
    pub(crate) type_key: &'a str,
    pub(crate) position: usize,
}

struct Check<'a> {
    schema: &'a Schema,
    to_drop: Option<&'a FieldToDrop<'a>>,
}

impl Check<'_> {
    /// Whether the field at `position` of `target` has no name: it is
    /// dropped, or the statement at hand drops it.
    fn is_dropped(&self, target: &TypeDef, position: usize, dropped: bool) -> bool {
        dropped
            || self.to_drop.is_some_and(|to_drop| {
                to_drop.position == position && target.registry_key() == to_drop.type_key
            })
    }
}

/// Checks `expr` when it is the value that a statement writes to a column,
/// and the column has a struct or union type. `ProgramBuilder::
/// with_target_column` says that the next expression is such a value.
pub(super) fn check_value_of_target_column(
    program: &mut ProgramBuilder,
    expr: &ast::Expr,
    resolver: &Resolver,
) -> Result<()> {
    let check = Check {
        schema: resolver.schema(),
        to_drop: None,
    };
    match program.take_value_target_type() {
        Some(target) => check_value(expr, &target, &check),
        None => Ok(()),
    }
}

/// Whether `expr`, a value that a stored statement writes to `column`, is
/// accepted now and is refused after `to_drop` is dropped. `schema` has the
/// types.
pub(crate) fn is_refused_after_drop(
    expr: &ast::Expr,
    column: &Column,
    schema: &Schema,
    to_drop: &FieldToDrop,
) -> bool {
    if column.is_array() {
        return false;
    }
    let Some(target) = composite_type_named(schema, &column.ty_str) else {
        return false;
    };
    let now = Check {
        schema,
        to_drop: None,
    };
    let after = Check {
        schema,
        to_drop: Some(to_drop),
    };
    check_value(expr, target, &now).is_ok() && check_value(expr, target, &after).is_err()
}

/// Whether `expr` is the literal NULL, also in parentheses.
pub(crate) fn is_null_literal(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Literal(ast::Literal::Null) => true,
        ast::Expr::Parenthesized(exprs) if exprs.len() == 1 => is_null_literal(&exprs[0]),
        _ => false,
    }
}

/// Checks each `struct_pack()` in `expr` that gives the value of `expr`, or
/// a field of it, when `expr` is a value of the type `target`.
fn check_value(expr: &ast::Expr, target: &Arc<TypeDef>, check: &Check) -> Result<()> {
    match expr {
        ast::Expr::Parenthesized(exprs) if exprs.len() == 1 => {
            check_value(&exprs[0], target, check)
        }
        ast::Expr::Case {
            when_then_pairs,
            else_expr,
            ..
        } => {
            for (_, then) in when_then_pairs {
                check_value(then, target, check)?;
            }
            match else_expr {
                Some(else_expr) => check_value(else_expr, target, check),
                None => Ok(()),
            }
        }
        ast::Expr::FunctionCall { name, args, .. } => {
            let is = |function: &str| name.as_str().eq_ignore_ascii_case(function);
            if is("coalesce") || is("ifnull") {
                for arg in args {
                    check_value(arg, target, check)?;
                }
            } else if (is("iif") || is("if")) && args.len() >= 2 {
                // iif(condition, value, condition, value, ..., else): each
                // argument at an odd position is a value, and so is the last
                // one of an odd number of arguments.
                for (position, arg) in args.iter().enumerate() {
                    if position % 2 == 1 || position + 1 == args.len() {
                        check_value(arg, target, check)?;
                    }
                }
            } else if is("nullif") && args.len() == 2 {
                check_value(&args[0], target, check)?;
            } else if is("struct_pack") && target.is_struct() {
                check_struct_pack(args, target, check)?;
            } else if is("struct_set") && target.is_struct() && args.len() == 3 {
                check_value(&args[0], target, check)?;
                if let Some(member) = named_member_type(&args[1], target, check.schema) {
                    check_value(&args[2], member, check)?;
                }
            } else if is("union_value") && target.is_union() && args.len() == 2 {
                if let Some(member) = named_member_type(&args[0], target, check.schema) {
                    check_value(&args[1], member, check)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn check_struct_pack(args: &[Box<ast::Expr>], target: &Arc<TypeDef>, check: &Check) -> Result<()> {
    let Some(struct_def) = target.struct_def() else {
        return Ok(());
    };
    let fields = &struct_def.fields;
    if args.len() > fields.len() {
        let dropped = fields.iter().filter(|field| field.dropped).count();
        let places = if dropped == 0 {
            format!("{} fields", fields.len())
        } else {
            format!(
                "{} positions ({dropped} of them of a dropped field)",
                fields.len()
            )
        };
        bail_parse_error!(
            "struct_pack() has {} values, and type {} has {places}",
            args.len(),
            target.display_name()
        );
    }
    for (position, (arg, field)) in args.iter().zip(fields).enumerate() {
        if check.is_dropped(target, position, field.dropped) {
            if !is_null_literal(arg) {
                bail_parse_error!(
                    "value {} of struct_pack() is at the position of a dropped field of type \
                     {}: write NULL there, so that each value after it is at the position of \
                     its field",
                    position + 1,
                    target.display_name()
                );
            }
        } else if looks_into(arg) {
            // Only such a value has a `struct_pack()` to check, so the type
            // of the field is looked up for it alone.
            if let Some(member) = composite_type_named(check.schema, &field.type_name) {
                check_value(arg, member, check)?;
            }
        }
    }
    Ok(())
}

/// Whether [check_value] looks into `expr`: each other expression is
/// accepted as it is.
fn looks_into(expr: &ast::Expr) -> bool {
    matches!(
        expr,
        ast::Expr::Parenthesized(_) | ast::Expr::Case { .. } | ast::Expr::FunctionCall { .. }
    )
}

/// The struct or union type of the field or the variant of `target` that
/// the string literal `name` names.
fn named_member_type<'a>(
    name: &ast::Expr,
    target: &TypeDef,
    schema: &'a Schema,
) -> Option<&'a Arc<TypeDef>> {
    member_type(schema, target, &super::extract_string_literal(name).ok()?)
}
