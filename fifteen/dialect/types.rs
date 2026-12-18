//! The built-in types of [`crate::FifteenDialect`]: the types that the SQLite
//! frontend registered when custom types were on.

use crate::datetime_input::exec_temporal_encode;
use turso_core::ast;
use turso_core::schema::{
    OperatorArg, OperatorSignature, RangeOffsets, SchemaBuilder, BINARY_OPERATORS, PREFIX_OPERATORS,
};
use turso_core::types::{Conversion, ConversionFn, Order, Type};
use turso_core::{LimboError, Numeric, Result, Value};

/// Adds the built-in types to `builder`.
pub(crate) fn register_builtin_types(builder: SchemaBuilder) -> Result<SchemaBuilder> {
    let types: [&dyn Type; 13] = [
        &Uuid,
        &Boolean,
        &Json,
        &Jsonb,
        &Smallint,
        &Bigint,
        &Bytea,
        &Varchar,
        &Date,
        &DateTime {
            name: "time",
            encode: time_encode,
        },
        &DateTime {
            name: "timestamp",
            encode: timestamp_encode,
        },
        &DateTime {
            name: "timestamptz",
            encode: timestamptz_encode,
        },
        &Inet,
    ];
    types
        .into_iter()
        .try_fold(builder, |builder, ty| builder.builtin_type(ty))
}

/// A universally unique identifier, stored as 16 bytes. Text such as
/// `a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11` is read as one. A query reads the
/// 16 bytes: the engine has no DECODE that would give the text.
#[derive(Debug)]
struct Uuid;

impl Type for Uuid {
    fn name(&self) -> &str {
        "uuid"
    }

    fn params(&self) -> Vec<ast::TypeParam> {
        vec![value_param("any")]
    }

    fn base(&self) -> &str {
        "blob"
    }

    fn encode(&self) -> Option<Conversion> {
        Some(Conversion::Function(uuid_encode))
    }

    fn order(&self) -> Order {
        Order::Stored
    }
}

/// A blob of 16 bytes is a UUID already. Text is read as a UUID: 32
/// hexadecimal digits, with or without the four hyphens.
fn uuid_encode(value: &Value, _params: &[Value]) -> Result<Value> {
    let invalid = || raise_abort("invalid UUID value");
    match value {
        Value::Blob(blob) if blob.len() == 16 => Ok(value.clone()),
        Value::Text(text) => {
            let text = text.as_str();
            let hyphens_fit = text.len() == 32
                || (text.len() == 36
                    && [8, 13, 18, 23]
                        .iter()
                        .all(|at| text.as_bytes()[*at] == b'-'));
            let digits: Vec<u8> = text.bytes().filter(|byte| *byte != b'-').collect();
            if !hyphens_fit || digits.len() != 32 {
                return Err(invalid());
            }
            let mut bytes = [0u8; 16];
            for (byte, pair) in bytes.iter_mut().zip(digits.chunks(2)) {
                let pair = std::str::from_utf8(pair).map_err(|_| invalid())?;
                *byte = u8::from_str_radix(pair, 16).map_err(|_| invalid())?;
            }
            Ok(Value::from_slice(&bytes)?)
        }
        _ => Err(invalid()),
    }
}

/// JSON, stored as the text that the SQL function `json()` gives.
#[derive(Debug)]
struct Json;

impl Type for Json {
    fn name(&self) -> &str {
        "json"
    }

    fn params(&self) -> Vec<ast::TypeParam> {
        vec![value_param("text")]
    }

    fn base(&self) -> &str {
        "text"
    }

    fn encode(&self) -> Option<Conversion> {
        Some(Conversion::Expr(call_on_value("json")))
    }

    fn order(&self) -> Order {
        Order::Unordered
    }
}

/// JSON, stored in the binary form of SQLite's `jsonb()`. A query reads the
/// binary form: the engine has no DECODE that would give the text.
#[derive(Debug)]
struct Jsonb;

impl Type for Jsonb {
    fn name(&self) -> &str {
        "jsonb"
    }

    fn params(&self) -> Vec<ast::TypeParam> {
        vec![value_param("text")]
    }

    fn base(&self) -> &str {
        "blob"
    }

    fn encode(&self) -> Option<Conversion> {
        Some(Conversion::Expr(call_on_value("jsonb")))
    }

    fn order(&self) -> Order {
        Order::Unordered
    }
}

/// The expression `function(value)`.
fn call_on_value(function: &str) -> Box<ast::Expr> {
    Box::new(ast::Expr::FunctionCall {
        name: ast::Name::exact(function.to_string()),
        distinctness: None,
        args: vec![Box::new(ast::Expr::Id(ast::Name::exact(
            "value".to_string(),
        )))],
        order_by: Vec::new(),
        within_group: Vec::new(),
        filter_over: ast::FunctionTail {
            filter_clause: None,
            over_clause: None,
        },
        schema_expr: ast::SchemaExprCall::default(),
    })
}

/// An IPv4 or IPv6 address, stored as the text that was written.
#[derive(Debug)]
struct Inet;

impl Type for Inet {
    fn name(&self) -> &str {
        "inet"
    }

    fn params(&self) -> Vec<ast::TypeParam> {
        vec![value_param("text")]
    }

    fn base(&self) -> &str {
        "text"
    }

    fn encode(&self) -> Option<Conversion> {
        Some(Conversion::Function(inet_encode))
    }

    fn order(&self) -> Order {
        Order::Unordered
    }
}

fn inet_encode(value: &Value, _params: &[Value]) -> Result<Value> {
    match value {
        Value::Text(text) if text.as_str().parse::<std::net::IpAddr>().is_ok() => Ok(value.clone()),
        other => Err(LimboError::Constraint(format!(
            "invalid input for type inet: \"{other}\""
        ))),
    }
}

/// True or false, stored as the integer 1 or 0.
#[derive(Debug)]
struct Boolean;

impl Type for Boolean {
    fn name(&self) -> &str {
        "boolean"
    }

    fn aliases(&self) -> &[&str] {
        &["bool"]
    }

    fn params(&self) -> Vec<ast::TypeParam> {
        vec![value_param("any")]
    }

    fn base(&self) -> &str {
        "integer"
    }

    fn encode(&self) -> Option<Conversion> {
        Some(Conversion::Function(boolean_encode))
    }

    fn order(&self) -> Order {
        Order::Stored
    }
}

/// The stored form of a boolean: 1 or 0 for the integers 1 and 0 and for a
/// text that is a boolean, and an error for another value.
fn boolean_encode(value: &Value, _params: &[Value]) -> Result<Value> {
    let invalid = |shown: &dyn std::fmt::Display| {
        LimboError::Constraint(format!("invalid input for type boolean: \"{shown}\""))
    };
    match value {
        Value::Null => Ok(Value::Null),
        Value::Numeric(Numeric::Integer(integer @ (0 | 1))) => Ok(Value::from_i64(*integer)),
        Value::Text(text) => match text.as_str().to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "on" | "1" => Ok(Value::from_i64(1)),
            "false" | "f" | "no" | "off" | "0" => Ok(Value::from_i64(0)),
            _ => Err(invalid(&text.as_str())),
        },
        other => Err(invalid(other)),
    }
}

/// An integer from -32768 to 32767.
#[derive(Debug)]
struct Smallint;

impl Type for Smallint {
    fn name(&self) -> &str {
        "smallint"
    }

    fn aliases(&self) -> &[&str] {
        &["int2"]
    }

    fn params(&self) -> Vec<ast::TypeParam> {
        vec![value_param("integer")]
    }

    fn base(&self) -> &str {
        "integer"
    }

    fn coerce(&self) -> Option<Conversion> {
        Some(Conversion::Function(smallint_coerce))
    }

    fn range_offsets(&self) -> RangeOffsets {
        RangeOffsets::Integer
    }

    fn operator_signatures(&self) -> Vec<OperatorSignature> {
        sqlite_operators()
    }

    fn order(&self) -> Order {
        Order::Stored
    }
}

fn smallint_coerce(value: &Value, _params: &[Value]) -> Result<Value> {
    // Compares as the SQL `value BETWEEN -32768 AND 32767` does.
    if *value >= Value::from_i64(-32768) && *value <= Value::from_i64(32767) {
        Ok(value.clone())
    } else {
        Err(raise_abort("integer out of range for smallint"))
    }
}

/// A 64-bit integer, as INTEGER is.
#[derive(Debug)]
struct Bigint;

impl Type for Bigint {
    fn name(&self) -> &str {
        "bigint"
    }

    fn aliases(&self) -> &[&str] {
        &["int8"]
    }

    fn params(&self) -> Vec<ast::TypeParam> {
        vec![value_param("integer")]
    }

    fn base(&self) -> &str {
        "integer"
    }

    fn range_offsets(&self) -> RangeOffsets {
        RangeOffsets::Integer
    }

    fn operator_signatures(&self) -> Vec<OperatorSignature> {
        sqlite_operators()
    }

    fn order(&self) -> Order {
        Order::Stored
    }
}

/// Binary data, as BLOB is.
#[derive(Debug)]
struct Bytea;

impl Type for Bytea {
    fn name(&self) -> &str {
        "bytea"
    }

    fn params(&self) -> Vec<ast::TypeParam> {
        vec![value_param("blob")]
    }

    fn base(&self) -> &str {
        "blob"
    }

    fn order(&self) -> Order {
        Order::Stored
    }
}

/// Text of at most `maxlen` characters. A column declared `varchar`, without
/// a length, has no limit.
#[derive(Debug)]
struct Varchar;

impl Type for Varchar {
    fn name(&self) -> &str {
        "varchar"
    }

    fn params(&self) -> Vec<ast::TypeParam> {
        vec![value_param("text"), param("maxlen", "integer")]
    }

    fn base(&self) -> &str {
        "text"
    }

    fn coerce(&self) -> Option<Conversion> {
        Some(Conversion::Function(varchar_coerce))
    }

    fn accepts_collate(&self) -> bool {
        true
    }

    fn params_optional(&self) -> bool {
        true
    }

    fn order(&self) -> Order {
        Order::Stored
    }
}

fn varchar_coerce(value: &Value, params: &[Value]) -> Result<Value> {
    let Some(maxlen) = params.first().filter(|maxlen| **maxlen != Value::Null) else {
        return Ok(value.clone());
    };
    if value.exec_length() <= *maxlen {
        Ok(value.clone())
    } else {
        Err(raise_abort("value too long for varchar"))
    }
}

/// A calendar date. Dates and times read PostgreSQL's input forms and store
/// one text form with a 4-digit year, which sorts in time order (see
/// datetime_input.rs).
#[derive(Debug)]
struct Date;

impl Type for Date {
    fn name(&self) -> &str {
        "date"
    }

    fn params(&self) -> Vec<ast::TypeParam> {
        vec![value_param("text")]
    }

    fn base(&self) -> &str {
        "text"
    }

    fn encode(&self) -> Option<Conversion> {
        Some(Conversion::Function(date_encode))
    }

    fn order(&self) -> Order {
        Order::Stored
    }
}

fn date_encode(value: &Value, _params: &[Value]) -> Result<Value> {
    exec_temporal_encode(value, &Value::build_text("date"))
}

/// A time of day, or a date with a time of day. See [`Date`].
#[derive(Debug)]
struct DateTime {
    name: &'static str,
    encode: ConversionFn,
}

impl Type for DateTime {
    fn name(&self) -> &str {
        self.name
    }

    fn params(&self) -> Vec<ast::TypeParam> {
        vec![value_param("text")]
    }

    fn base(&self) -> &str {
        "text"
    }

    fn encode(&self) -> Option<Conversion> {
        Some(Conversion::Function(self.encode))
    }

    fn order(&self) -> Order {
        Order::Stored
    }
}

fn time_encode(value: &Value, _params: &[Value]) -> Result<Value> {
    exec_temporal_encode(value, &Value::build_text("time"))
}

fn timestamp_encode(value: &Value, _params: &[Value]) -> Result<Value> {
    exec_temporal_encode(value, &Value::build_text("timestamp"))
}

fn timestamptz_encode(value: &Value, _params: &[Value]) -> Result<Value> {
    exec_temporal_encode(value, &Value::build_text("timestamptz"))
}

/// The `value` parameter of a type that takes values of type `ty`.
fn value_param(ty: &str) -> ast::TypeParam {
    param("value", ty)
}

fn param(name: &str, ty: &str) -> ast::TypeParam {
    ast::TypeParam {
        name: name.to_string(),
        ty: Some(ty.to_string()),
    }
}

/// The operators of a type that stores plain integers: SQLite's operators
/// run, including `-`, `~`, `&`, `|`, `<<` and `>>`.
fn sqlite_operators() -> Vec<OperatorSignature> {
    use OperatorArg::{PlainValue, Value};
    let binary = BINARY_OPERATORS.into_iter().flat_map(|op| {
        [[Value, PlainValue], [PlainValue, Value], [Value, Value]].map(|args| OperatorSignature {
            op,
            args: args.to_vec(),
            func: None,
            result: None,
        })
    });
    let prefix = PREFIX_OPERATORS.into_iter().map(|op| OperatorSignature {
        op,
        args: vec![Value],
        func: None,
        result: None,
    });
    binary.chain(prefix).collect()
}

/// The error that `RAISE(ABORT, message)` raises outside a trigger.
fn raise_abort(message: &str) -> LimboError {
    LimboError::Raise(
        turso_core::ErrorAction::Abort,
        Box::new(LimboError::SqlError(message.to_string())),
    )
}
