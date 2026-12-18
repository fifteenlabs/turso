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

use crate::schema::{Schema, TypeDef};
use crate::sync::Arc;
use crate::translate::emitter::Resolver;
use crate::translate::schema::composite_type_named;
use crate::translate::ProgramBuilder;
use crate::util::dequote;
use crate::{ast, bail_parse_error, Result};

/// Checks `expr` when it is the value that a statement writes to a column,
/// and the column has a struct or union type. `ProgramBuilder::
/// with_target_column` says that the next expression is such a value.
pub(super) fn check_value_of_target_column(
    program: &mut ProgramBuilder,
    expr: &ast::Expr,
    resolver: &Resolver,
) -> Result<()> {
    match program.take_value_target_type() {
        Some(target) => check_value(expr, &target, resolver.schema()),
        None => Ok(()),
    }
}

/// Checks each `struct_pack()` in `expr` that gives the value of `expr`, or
/// a field of it, when `expr` is a value of the type `target`.
fn check_value(expr: &ast::Expr, target: &Arc<TypeDef>, schema: &Schema) -> Result<()> {
    match expr {
        ast::Expr::Parenthesized(exprs) if exprs.len() == 1 => {
            check_value(&exprs[0], target, schema)
        }
        ast::Expr::Case {
            when_then_pairs,
            else_expr,
            ..
        } => {
            for (_, then) in when_then_pairs {
                check_value(then, target, schema)?;
            }
            match else_expr {
                Some(else_expr) => check_value(else_expr, target, schema),
                None => Ok(()),
            }
        }
        ast::Expr::FunctionCall { name, args, .. } => {
            let is = |function: &str| name.as_str().eq_ignore_ascii_case(function);
            if is("coalesce") || is("ifnull") {
                for arg in args {
                    check_value(arg, target, schema)?;
                }
            } else if is("struct_pack") && target.is_struct() {
                check_struct_pack(args, target, schema)?;
            } else if is("struct_set") && target.is_struct() && args.len() == 3 {
                check_value(&args[0], target, schema)?;
                if let Some(member) = member_type(&args[1], target, schema) {
                    check_value(&args[2], member, schema)?;
                }
            } else if is("union_value") && target.is_union() && args.len() == 2 {
                if let Some(member) = member_type(&args[0], target, schema) {
                    check_value(&args[1], member, schema)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn check_struct_pack(
    args: &[Box<ast::Expr>],
    target: &Arc<TypeDef>,
    schema: &Schema,
) -> Result<()> {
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
        if field.dropped {
            if !matches!(&**arg, ast::Expr::Literal(ast::Literal::Null)) {
                bail_parse_error!(
                    "value {} of struct_pack() is at the position of a dropped field of type \
                     {}: write NULL there, so that each value after it is at the position of \
                     its field",
                    position + 1,
                    target.display_name()
                );
            }
        } else if let Some(member) = composite_type_named(schema, &field.type_name) {
            check_value(arg, member, schema)?;
        }
    }
    Ok(())
}

/// The struct or union type of the field or the variant of `target` that
/// the string literal `name` names.
fn member_type<'a>(
    name: &ast::Expr,
    target: &TypeDef,
    schema: &'a Schema,
) -> Option<&'a Arc<TypeDef>> {
    let ast::Expr::Literal(ast::Literal::String(name)) = name else {
        return None;
    };
    let name = dequote(name);
    let type_name = target
        .find_struct_field(&name)
        .map(|(_, field)| field.type_name.as_str())
        .or_else(|| {
            target
                .find_union_variant(&name)
                .map(|(_, variant)| variant.type_name.as_str())
        })?;
    composite_type_named(schema, type_name)
}
