//! Fuzz tests of `ALTER TYPE` on struct types: `ADD FIELD`, `DROP FIELD`,
//! `RENAME FIELD` and `ALTER FIELD ... TYPE`, with `struct_set()` and the
//! check of `struct_pack()`.
//!
//! `SEED` gives the seed of a run, and each test prints the seed that it
//! uses. `FUZZ_MULTIPLIER` multiplies the number of iterations.

#[cfg(test)]
mod struct_fields_fuzz {
    use crate::helpers;
    use rand::seq::IndexedRandom;
    use rand::{Rng, SeedableRng};
    use rand_chacha::ChaCha8Rng;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    use tempfile::TempDir;
    use turso_core::ast::{Cmd, CreateTypeBody, Stmt};
    use turso_core::dialect::Dialect;
    use turso_core::{
        ConnectOpts, Connection, Database, DatabaseOpts, Numeric, OpenFlags, PlatformIO,
        SessionRole, Value, IO,
    };
    use turso_parser::parser::Parser;
    use turso_sqlite::SqliteDialect;

    struct CustomTypesDialect;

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

    fn open(path: &str) -> Arc<Database> {
        let io: Arc<dyn IO> = Arc::new(PlatformIO::new().unwrap());
        Database::open_file_with_flags(
            io,
            path,
            OpenFlags::default(),
            DatabaseOpts::new(),
            None,
            Arc::new(CustomTypesDialect),
        )
        .unwrap()
    }

    fn connect(db: &Arc<Database>) -> Arc<Connection> {
        db.connect(ConnectOpts::new(SessionRole::Superuser))
            .unwrap()
    }

    /// A value of the model: what a field of a stored value reads.
    #[derive(Clone, Debug, PartialEq)]
    enum Val {
        Null,
        Int(i64),
        Real(f64),
        Text(String),
        Blob(Vec<u8>),
        /// The values of a struct, by position.
        Struct(Vec<Val>),
    }

    fn from_engine(value: &Value) -> Val {
        match value {
            Value::Null => Val::Null,
            Value::Numeric(Numeric::Integer(i)) => Val::Int(*i),
            Value::Numeric(Numeric::Float(f)) => Val::Real(f64::from(*f)),
            Value::Text(text) => Val::Text(text.as_str().to_string()),
            Value::Blob(blob) => Val::Blob(blob.to_vec()),
        }
    }

    fn query(conn: &Arc<Connection>, sql: &str) -> turso_core::Result<Vec<Vec<Val>>> {
        let mut statement = conn.prepare(sql)?;
        let mut rows = Vec::new();
        statement.run_with_row_callback(|row| {
            rows.push(row.get_values().map(from_engine).collect());
            Ok(())
        })?;
        Ok(rows)
    }

    fn must_query(conn: &Arc<Connection>, sql: &str) -> Vec<Vec<Val>> {
        query(conn, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02X}")).collect()
    }

    /// `value` as a literal of SQL. A struct is `struct_pack()` of its
    /// values.
    fn literal(value: &Val) -> String {
        match value {
            Val::Null => "NULL".to_string(),
            Val::Int(i) => i.to_string(),
            Val::Real(f) => format!("{f:?}"),
            Val::Text(text) => format!("'{}'", text.replace('\'', "''")),
            Val::Blob(blob) => format!("x'{}'", hex(blob)),
            Val::Struct(values) => {
                let values: Vec<String> = values.iter().map(literal).collect();
                format!("struct_pack({})", values.join(", "))
            }
        }
    }

    fn write_varint(out: &mut Vec<u8>, value: u64) {
        let mut groups = vec![(value & 0x7f) as u8];
        let mut rest = value >> 7;
        while rest > 0 {
            groups.push((rest & 0x7f) as u8 | 0x80);
            rest >>= 7;
        }
        groups.reverse();
        out.extend(groups);
    }

    fn varint_len(value: u64) -> usize {
        let mut out = Vec::new();
        write_varint(&mut out, value);
        out.len()
    }

    /// The serial type and the bytes of an integer in the least bytes, as
    /// the engine writes it.
    fn minimal_int(i: i64) -> (u64, Vec<u8>) {
        match i {
            0 => (8, vec![]),
            1 => (9, vec![]),
            _ => {
                let width = [1usize, 2, 3, 4, 6, 8]
                    .into_iter()
                    .find(|width| {
                        let bits = *width as u32 * 8;
                        bits == 64 || (i >= -(1i64 << (bits - 1)) && i < (1i64 << (bits - 1)))
                    })
                    .unwrap();
                wide_int(i, width)
            }
        }
    }

    fn wide_int(i: i64, width: usize) -> (u64, Vec<u8>) {
        let serial = match width {
            1 => 1,
            2 => 2,
            3 => 3,
            4 => 4,
            6 => 5,
            _ => 6,
        };
        (serial, i.to_be_bytes()[8 - width..].to_vec())
    }

    /// The serial type and the bytes of one value of a record. With `rng`,
    /// an integer sometimes gets more bytes than it needs, as another writer
    /// of records can give it.
    fn column(value: &Val, rng: Option<&mut ChaCha8Rng>) -> (u64, Vec<u8>) {
        match value {
            Val::Null => (0, vec![]),
            Val::Int(i) => {
                let (serial, bytes) = minimal_int(*i);
                let Some(rng) = rng else {
                    return (serial, bytes);
                };
                if !rng.random_bool(0.3) {
                    return (serial, bytes);
                }
                let least = if serial >= 8 { 1 } else { bytes.len() };
                let widths: Vec<usize> = [1usize, 2, 3, 4, 6, 8]
                    .into_iter()
                    .filter(|width| *width >= least)
                    .collect();
                wide_int(*i, *widths.choose(rng).unwrap())
            }
            Val::Real(f) => (7, f.to_be_bytes().to_vec()),
            Val::Text(text) => (13 + 2 * text.len() as u64, text.as_bytes().to_vec()),
            Val::Blob(blob) => (12 + 2 * blob.len() as u64, blob.clone()),
            Val::Struct(values) => {
                let record = encode(values, rng);
                (12 + 2 * record.len() as u64, record)
            }
        }
    }

    fn record_of(columns: &[(u64, Vec<u8>)]) -> Vec<u8> {
        let serials: usize = columns.iter().map(|(serial, _)| varint_len(*serial)).sum();
        let mut size_len = 1;
        while varint_len((serials + size_len) as u64) != size_len {
            size_len += 1;
        }
        let mut out = Vec::new();
        write_varint(&mut out, (serials + size_len) as u64);
        for (serial, _) in columns {
            write_varint(&mut out, *serial);
        }
        for (_, bytes) in columns {
            out.extend_from_slice(bytes);
        }
        out
    }

    /// The record of `values`: the stored form of a struct value.
    fn encode(values: &[Val], mut rng: Option<&mut ChaCha8Rng>) -> Vec<u8> {
        let columns: Vec<(u64, Vec<u8>)> = values
            .iter()
            .map(|value| column(value, rng.as_deref_mut()))
            .collect();
        record_of(&columns)
    }

    fn random_text(rng: &mut ChaCha8Rng) -> String {
        const ALPHABET: [&str; 12] = [
            "a", "b", "Z", "0", " ", "'", "\"", "é", "漢", "%", "_", "\n",
        ];
        let len = match rng.random_range(0..40) {
            0 => 0,
            1 => rng.random_range(100..400),
            2 => rng.random_range(4000..6000),
            _ => rng.random_range(1..12),
        };
        (0..len).map(|_| *ALPHABET.choose(rng).unwrap()).collect()
    }

    fn random_int(rng: &mut ChaCha8Rng) -> i64 {
        const EDGES: [i64; 20] = [
            0,
            1,
            -1,
            2,
            127,
            128,
            -128,
            -129,
            32767,
            32768,
            8388607,
            8388608,
            2147483647,
            2147483648,
            -2147483649,
            140737488355327,
            140737488355328,
            i64::MAX,
            i64::MIN + 1,
            -140737488355329,
        ];
        if rng.random_bool(0.5) {
            *EDGES.choose(rng).unwrap()
        } else {
            rng.random_range(-1000..1000)
        }
    }

    fn random_blob(rng: &mut ChaCha8Rng) -> Vec<u8> {
        let len = match rng.random_range(0..30) {
            0 => 0,
            1 => rng.random_range(200..5000),
            _ => rng.random_range(1..10),
        };
        (0..len).map(|_| rng.random()).collect()
    }

    /// A real that is not a whole number, so that it is a real in each
    /// stored form.
    fn random_real(rng: &mut ChaCha8Rng) -> f64 {
        rng.random_range(-100000i64..100000) as f64 + 0.5
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Ty {
        Int,
        Text,
        Real,
        Blob,
        /// The struct type at this place of the model.
        Struct(usize),
    }

    #[derive(Clone, Debug)]
    struct Field {
        /// `None` for the place of a dropped field.
        name: Option<String>,
        ty: Ty,
        /// The name of the type of the field in the catalog.
        label: String,
    }

    #[derive(Clone, Debug)]
    struct StructTy {
        name: String,
        fields: Vec<Field>,
        /// The names of the fields that were dropped.
        dropped_names: BTreeSet<String>,
    }

    impl StructTy {
        fn live(&self) -> Vec<usize> {
            (0..self.fields.len())
                .filter(|position| self.fields[*position].name.is_some())
                .collect()
        }

        fn position_of(&self, name: &str) -> Option<usize> {
            self.fields
                .iter()
                .position(|field| field.name.as_deref() == Some(name))
        }
    }

    #[derive(Clone, Debug)]
    struct Variant {
        name: String,
        ty: Ty,
    }

    #[derive(Clone, Debug, PartialEq)]
    enum Key {
        None,
        /// `c` is UNIQUE.
        UniqueStruct,
        /// `u` is UNIQUE.
        UniqueUnion,
    }

    /// A field that is not a struct: the expression that reads it, the type and
    /// the position of each field on the way, the positions alone, and the
    /// type of the field.
    type Leaf = (String, Vec<(usize, usize)>, Vec<usize>, Ty);

    /// What a read of a row gives by the model.
    type ExpectedOf = Box<dyn Fn(&Row) -> Val>;

    #[derive(Clone, Debug)]
    struct Row {
        c: Option<Vec<Val>>,
        /// The variant and its value.
        u: Option<(usize, Val)>,
    }

    #[derive(Clone, Debug)]
    struct Table {
        name: String,
        ty: usize,
        key: Key,
        rows: BTreeMap<i64, Row>,
    }

    /// Something that the schema stores and that names fields.
    #[derive(Clone, Debug)]
    struct Dependent {
        /// The name of the index or the view. `None` for a part of the
        /// table, which goes away with the table only.
        object: Option<(&'static str, String)>,
        table: String,
        /// Each field that the expression names, as a type and a position.
        /// The engine knows them for an index, a CHECK and a generated
        /// column.
        fields: Vec<(usize, usize)>,
        /// A view is checked by the names of the fields only.
        by_name: bool,
        /// The struct type whose whole values the key of an index gives.
        whole: Option<usize>,
        /// The expression of an index on one field, and the path to it.
        index_expr: Option<(String, Vec<usize>)>,
    }

    /// A `struct_pack()` that the schema stores, in the body of a trigger
    /// or in the DEFAULT of a column.
    #[derive(Clone, Debug)]
    struct Pack {
        /// The struct type of the column that it writes.
        ty: usize,
        /// For each of its values, whether the value is not NULL.
        has_value: Vec<bool>,
        /// A statement that runs it.
        run: String,
    }

    /// A table beside the tables whose rows the model has, with what the
    /// schema stores for it: a column of arrays, a column of a domain,
    /// generated columns, an index over them, a trigger or a DEFAULT. Its
    /// part in the model is what it refuses. `Model::dependents` has the
    /// fields that it names and the keys that it has, under its name.
    #[derive(Clone, Debug)]
    struct Side {
        name: String,
        /// The statements that remove it.
        drop: Vec<String>,
        /// How many types it has in the catalog.
        types: usize,
        pack: Option<Pack>,
    }

    /// A struct type with fields whose names are keywords, which have the
    /// quotes in their names, its table `kwt`, and what names its fields.
    #[derive(Clone, Debug)]
    struct Keywords {
        /// The name of each field as the catalog has it. `None` for the
        /// place of a dropped field.
        fields: Vec<Option<String>>,
        /// The kind and the name of what names the field at a position.
        dependents: Vec<(&'static str, String, usize)>,
        /// Whether a statement stored the type again.
        is_changed: bool,
    }

    #[derive(Clone, Debug, Default)]
    struct Model {
        structs: Vec<StructTy>,
        union: Vec<Variant>,
        tables: Vec<Table>,
        dependents: Vec<Dependent>,
        sides: Vec<Side>,
        /// The names of the sides that have a key on whole values of the
        /// union type.
        union_keys: Vec<String>,
        keywords: Option<Keywords>,
        /// The stored bytes of each row, as hexadecimal text of `c` and `u`.
        bytes: BTreeMap<(String, i64), Vec<Val>>,
        next_name: usize,
        next_id: i64,
    }

    const FIELD_NAMES: [&str; 6] = ["a1", "b1", "c1", "d1", "e1", "g1"];

    impl Model {
        fn fresh(&mut self, prefix: &str) -> String {
            self.next_name += 1;
            format!("{prefix}{}", self.next_name)
        }

        /// Whether a value of the struct type `root` holds a value of the
        /// struct type `target`, through the fields that the types have now.
        fn holds(&self, root: usize, target: usize) -> bool {
            root == target
                || self.structs[root].fields.iter().any(|field| {
                    field.name.is_some()
                        && matches!(field.ty, Ty::Struct(inner) if self.holds(inner, target))
                })
        }

        fn union_holds(&self, target: usize) -> bool {
            self.union
                .iter()
                .any(|variant| matches!(variant.ty, Ty::Struct(inner) if self.holds(inner, target)))
        }

        /// Whether a key compares whole values that hold a value of the
        /// struct type `target`.
        fn has_whole_value_key(&self, target: usize) -> bool {
            self.tables.iter().any(|table| match table.key {
                Key::UniqueStruct => self.holds(table.ty, target),
                Key::UniqueUnion => self.union_holds(target),
                Key::None => false,
            }) || self
                .dependents
                .iter()
                .any(|dependent| dependent.whole.is_some_and(|root| self.holds(root, target)))
                || (!self.union_keys.is_empty() && self.union_holds(target))
        }

        /// Whether a `struct_pack()` that the schema stores has a value at
        /// the position of the field.
        fn has_stored_value_at(&self, ty: usize, position: usize) -> bool {
            self.sides.iter().any(|side| {
                side.pack.as_ref().is_some_and(|pack| {
                    pack.ty == ty && pack.has_value.get(position) == Some(&true)
                })
            })
        }

        /// Whether a stored expression names the field, as the engine must
        /// find it (`0`), or as a check by the name alone finds it (`1`).
        fn field_dependents(&self, ty: usize, position: usize) -> (bool, bool) {
            let name = self.structs[ty].fields[position].name.as_deref();
            let mut exact = false;
            let mut by_name = false;
            for dependent in &self.dependents {
                let names_it = dependent.fields.contains(&(ty, position));
                exact |= names_it;
                by_name |= dependent.by_name
                    && dependent.fields.iter().any(|(other, at)| {
                        self.structs[*other].fields[*at].name.as_deref() == name
                    });
            }
            (exact, by_name)
        }

        fn label(&self, ty: Ty) -> String {
            match ty {
                Ty::Int => "INT".to_string(),
                Ty::Text => "TEXT".to_string(),
                Ty::Real => "REAL".to_string(),
                Ty::Blob => "BLOB".to_string(),
                Ty::Struct(inner) => self.structs[inner].name.clone(),
            }
        }

        fn random_ty(&self, rng: &mut ChaCha8Rng, structs_below: usize) -> Ty {
            match rng.random_range(0..6) {
                0 | 1 => Ty::Int,
                2 => Ty::Text,
                3 => Ty::Real,
                4 => Ty::Blob,
                _ if structs_below > 0 => Ty::Struct(rng.random_range(0..structs_below)),
                _ => Ty::Int,
            }
        }

        /// A value of the type `ty`, for a statement to write.
        fn random_value(&self, rng: &mut ChaCha8Rng, ty: Ty) -> Val {
            if rng.random_bool(0.15) {
                return Val::Null;
            }
            match ty {
                Ty::Int => Val::Int(random_int(rng)),
                Ty::Text => Val::Text(random_text(rng)),
                Ty::Real => Val::Real(random_real(rng)),
                Ty::Blob => Val::Blob(random_blob(rng)),
                Ty::Struct(inner) => Val::Struct(self.random_struct(rng, inner, false)),
            }
        }

        /// The values of a struct of the type `ty`, with NULL at the place
        /// of each dropped field, for the first positions of the type or for
        /// all of them. With `raw`, the value is for a record that is stored
        /// as bytes: a dropped field can then have any value, and the record
        /// can have NULL after the last position of the type.
        fn random_struct(&self, rng: &mut ChaCha8Rng, ty: usize, raw: bool) -> Vec<Val> {
            let fields = &self.structs[ty].fields;
            let count = if rng.random_bool(0.6) {
                fields.len()
            } else {
                rng.random_range(1..=fields.len())
            };
            let mut values: Vec<Val> = fields[..count]
                .iter()
                .map(|field| match (&field.name, raw) {
                    (Some(_), _) => match field.ty {
                        Ty::Struct(inner) if !rng.random_bool(0.15) => {
                            Val::Struct(self.random_struct(rng, inner, raw))
                        }
                        ty => self.random_value(rng, ty),
                    },
                    (None, true) => self.random_value(rng, Ty::Int),
                    (None, false) => Val::Null,
                })
                .collect();
            if raw {
                if rng.random_bool(0.1) {
                    values.clear();
                }
                for _ in 0..rng.random_range(0..3) {
                    if rng.random_bool(0.2) {
                        values.push(Val::Null);
                    }
                }
            }
            values
        }
    }

    /// The value at `path`, a list of positions, in the values of a struct.
    fn value_at(values: Option<&Vec<Val>>, path: &[usize]) -> Val {
        let Some(values) = values else {
            return Val::Null;
        };
        match values.get(path[0]) {
            None => Val::Null,
            Some(value) if path.len() == 1 => match value {
                // A whole struct is not read by the tests of fields.
                Val::Struct(_) => Val::Null,
                other => other.clone(),
            },
            Some(Val::Struct(inner)) => value_at(Some(inner), &path[1..]),
            Some(_) => Val::Null,
        }
    }

    /// `values` with `value` at `position`, as `struct_set()` gives it.
    fn set_at(values: &mut Vec<Val>, position: usize, value: Val) {
        while values.len() <= position {
            values.push(Val::Null);
        }
        values[position] = value;
    }

    /// An expression that reads one field, and the positions that lead to
    /// the field.
    struct Read {
        sql: String,
        path: Vec<usize>,
    }

    /// Each way to read each field of a value of the struct type `ty` that
    /// the expression `base` gives. `dot` is the same value as a path with
    /// `.` when the binder takes one more name after it.
    fn reads(
        model: &Model,
        ty: usize,
        base: &str,
        dot: Option<(&str, usize)>,
        path: &mut Vec<usize>,
        out: &mut Vec<Read>,
    ) {
        for position in model.structs[ty].live() {
            let field = &model.structs[ty].fields[position];
            let name = field.name.as_deref().unwrap();
            path.push(position);
            let extract = format!("struct_extract({base}, '{name}')");
            match field.ty {
                Ty::Struct(inner) => {
                    let dot = dot.and_then(|(prefix, parts)| {
                        (parts < 2).then(|| (format!("{prefix}.{name}"), parts + 1))
                    });
                    if path.len() < 4 {
                        reads(
                            model,
                            inner,
                            &extract,
                            dot.as_ref()
                                .map(|(prefix, parts)| (prefix.as_str(), *parts)),
                            path,
                            out,
                        );
                    }
                }
                _ => {
                    out.push(Read {
                        sql: extract,
                        path: path.clone(),
                    });
                    if let Some((prefix, _)) = dot {
                        out.push(Read {
                            sql: format!("{prefix}.{name}"),
                            path: path.clone(),
                        });
                    }
                }
            }
            path.pop();
        }
    }

    /// What a step of a scenario did, for the checks after it.
    #[derive(Default)]
    struct Outcome {
        /// The rows that the step wrote: the bytes of each other row stay.
        touched: BTreeSet<(String, i64)>,
    }

    struct Scenario {
        _dir: TempDir,
        path: String,
        db: Arc<Database>,
        conn: Arc<Connection>,
        other: Arc<Connection>,
        model: Model,
        /// The model at BEGIN and at each SAVEPOINT that is open.
        snapshots: Vec<Model>,
        mvcc: bool,
        log: Vec<String>,
        /// The tables with a key on whole values of a struct type that
        /// `other` has in its temporary database.
        temp_keys: Vec<(String, usize)>,
        /// How often the engine refused a change that only the name of a
        /// field in a view stands against.
        refused_by_name: usize,
        statements: usize,
        /// The changes of a type that ran, and the ones that were refused.
        changes: (usize, usize),
    }

    impl Scenario {
        fn new(mvcc: bool) -> Self {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("fuzz.db").to_str().unwrap().to_string();
            let db = open(&path);
            let conn = connect(&db);
            if mvcc {
                must_query(&conn, "PRAGMA journal_mode = 'mvcc'");
            }
            let other = connect(&db);
            Self {
                _dir: dir,
                path,
                db,
                conn,
                other,
                model: Model::default(),
                snapshots: Vec::new(),
                mvcc,
                log: Vec::new(),
                temp_keys: Vec::new(),
                refused_by_name: 0,
                statements: 0,
                changes: (0, 0),
            }
        }

        fn fail(&self, message: String) -> ! {
            panic!(
                "{message}\nstatements:\n{}",
                self.log
                    .iter()
                    .map(|sql| {
                        if sql.len() > 600 {
                            format!(
                                "{}...;",
                                &sql[..sql.char_indices().nth(300).map_or(sql.len(), |c| c.0)]
                            )
                        } else {
                            format!("{sql};")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        }

        fn execute(&mut self, sql: &str) -> turso_core::Result<()> {
            self.log.push(sql.to_string());
            self.statements += 1;
            let result = self.conn.execute(sql);
            if sql.starts_with("ALTER TYPE") {
                match result {
                    Ok(()) => self.changes.0 += 1,
                    Err(_) => self.changes.1 += 1,
                }
            }
            result
        }

        fn must(&mut self, sql: &str) {
            if let Err(error) = self.execute(sql) {
                self.fail(format!("{sql}: {error}"));
            }
        }

        /// Runs `sql`, which the model says is refused when `refused`.
        /// Returns whether it ran.
        fn expect(&mut self, sql: &str, refused: bool) -> bool {
            match (self.execute(sql), refused) {
                (Ok(()), false) => true,
                (Err(_), true) => false,
                (Ok(()), true) => {
                    self.fail(format!("{sql} was accepted, and the model refuses it"))
                }
                (Err(error), false) => self.fail(format!(
                    "{sql} was refused, and the model accepts it: {error}"
                )),
            }
        }

        fn create_struct(&mut self, rng: &mut ChaCha8Rng) {
            let name = self.model.fresh("s");
            let below = self.model.structs.len();
            let mut fields = vec![Field {
                name: Some("k".to_string()),
                ty: Ty::Int,
                label: "INT".to_string(),
            }];
            let mut names: Vec<&str> = FIELD_NAMES.to_vec();
            for _ in 0..rng.random_range(0..4) {
                let name = names.remove(rng.random_range(0..names.len()));
                let ty = self.model.random_ty(rng, below);
                fields.push(Field {
                    name: Some(name.to_string()),
                    ty,
                    label: self.model.label(ty),
                });
            }
            let list: Vec<String> = fields
                .iter()
                .map(|field| format!("{} {}", field.name.as_ref().unwrap(), field.label))
                .collect();
            self.must(&format!(
                "CREATE TYPE {name} AS STRUCT({})",
                list.join(", ")
            ));
            self.model.structs.push(StructTy {
                name,
                fields,
                dropped_names: BTreeSet::new(),
            });
        }

        fn create_union(&mut self) {
            self.must("CREATE TYPE un AS UNION(n INT, t TEXT)");
            self.model.union = vec![
                Variant {
                    name: "n".to_string(),
                    ty: Ty::Int,
                },
                Variant {
                    name: "t".to_string(),
                    ty: Ty::Text,
                },
            ];
        }

        fn add_variant(&mut self, rng: &mut ChaCha8Rng) {
            if self.model.union.len() > 12 {
                return;
            }
            let name = self.model.fresh("v");
            let ty = self.model.random_ty(rng, self.model.structs.len());
            let label = self.model.label(ty);
            self.must(&format!("ALTER TYPE un ADD VARIANT {name} {label}"));
            self.model.union.push(Variant { name, ty });
        }

        /// The path to a field of a value of the type `ty` that is not a
        /// struct, as positions and as an expression on `base`.
        fn random_leaf(&self, rng: &mut ChaCha8Rng, mut ty: usize, base: &str) -> Option<Leaf> {
            let mut sql = base.to_string();
            let mut fields = Vec::new();
            let mut path = Vec::new();
            loop {
                let live = self.model.structs[ty].live();
                let position = *live.choose(rng)?;
                let field = &self.model.structs[ty].fields[position];
                sql = format!("struct_extract({sql}, '{}')", field.name.as_ref().unwrap());
                fields.push((ty, position));
                path.push(position);
                match field.ty {
                    Ty::Struct(inner) if rng.random_bool(0.7) => ty = inner,
                    leaf => return Some((sql, fields, path, leaf)),
                }
            }
        }

        fn create_table(&mut self, rng: &mut ChaCha8Rng) {
            if self.model.tables.len() >= 4 {
                return;
            }
            let ty = rng.random_range(0..self.model.structs.len());
            let name = self.model.fresh("t");
            let first = &self.model.structs[ty].fields[0];
            let key = match rng.random_range(0..10) {
                0 if first.name.is_some() && first.ty == Ty::Int => Key::UniqueStruct,
                1 => Key::UniqueUnion,
                _ => Key::None,
            };
            let mut columns = vec![
                "id INTEGER PRIMARY KEY".to_string(),
                format!(
                    "c {}{}",
                    self.model.structs[ty].name,
                    if key == Key::UniqueStruct {
                        " UNIQUE"
                    } else {
                        ""
                    }
                ),
                format!(
                    "u un{}",
                    if key == Key::UniqueUnion {
                        " UNIQUE"
                    } else {
                        ""
                    }
                ),
            ];
            let mut dependents = Vec::new();
            let mut checks = Vec::new();
            // A CHECK and a generated column name a field of `c`.
            for part in 0..2 {
                if !rng.random_bool(0.25) {
                    continue;
                }
                // A CHECK can name the column with its table and its
                // database. A generated column cannot.
                let base = match (part, rng.random_range(0..3)) {
                    (0, 1) => format!("{name}.c"),
                    (0, 2) => format!("main.{name}.c"),
                    _ => "c".to_string(),
                };
                let Some((sql, fields, _, leaf)) = self.random_leaf(rng, ty, &base) else {
                    continue;
                };
                match (part, leaf) {
                    (0, _) => checks.push(format!("CHECK ({sql} IS NULL OR {sql} IS NOT NULL)")),
                    (_, Ty::Struct(_)) => continue,
                    (_, leaf) => columns.push(format!(
                        "g {} GENERATED ALWAYS AS ({sql}) VIRTUAL",
                        self.model.label(leaf)
                    )),
                }
                dependents.push(Dependent {
                    object: None,
                    table: name.clone(),
                    fields,
                    by_name: false,
                    whole: None,
                    index_expr: None,
                });
            }
            columns.extend(checks);
            self.must(&format!(
                "CREATE TABLE {name}({}) STRICT",
                columns.join(", ")
            ));
            self.model.dependents.extend(dependents);
            self.model.tables.push(Table {
                name,
                ty,
                key,
                rows: BTreeMap::new(),
            });
        }

        fn create_dependent(&mut self, rng: &mut ChaCha8Rng) {
            let Some(table) = self.model.tables.choose(rng).cloned() else {
                return;
            };
            if self.model.dependents.len() > 10 {
                return;
            }
            let name = self.model.fresh("o");
            match rng.random_range(0..11) {
                // An index on a field of `c`. The key is a whole value when
                // the field is a struct.
                0..=3 => {
                    let Some((sql, fields, path, leaf)) = self.random_leaf(rng, table.ty, "c")
                    else {
                        return;
                    };
                    self.must(&format!("CREATE INDEX {name} ON {}({sql})", table.name));
                    let whole = match leaf {
                        Ty::Struct(inner) => Some(inner),
                        _ => None,
                    };
                    self.model.dependents.push(Dependent {
                        object: Some(("INDEX", name)),
                        table: table.name,
                        fields,
                        by_name: false,
                        index_expr: whole.is_none().then_some((sql, path)),
                        whole,
                    });
                }
                // An index on a field of a struct that is a variant.
                4 => {
                    let variants: Vec<(String, usize)> = self
                        .model
                        .union
                        .iter()
                        .filter_map(|variant| match variant.ty {
                            Ty::Struct(inner) => Some((variant.name.clone(), inner)),
                            _ => None,
                        })
                        .collect();
                    let Some((variant, inner)) = variants.choose(rng) else {
                        return;
                    };
                    let base = format!("union_extract(u, '{variant}')");
                    let (sql, fields, whole) = if rng.random_bool(0.3) {
                        (base, Vec::new(), Some(*inner))
                    } else {
                        let Some((sql, fields, _, leaf)) = self.random_leaf(rng, *inner, &base)
                        else {
                            return;
                        };
                        let whole = match leaf {
                            Ty::Struct(inner) => Some(inner),
                            _ => None,
                        };
                        (sql, fields, whole)
                    };
                    self.must(&format!("CREATE INDEX {name} ON {}({sql})", table.name));
                    self.model.dependents.push(Dependent {
                        object: Some(("INDEX", name)),
                        table: table.name,
                        fields,
                        by_name: false,
                        whole,
                        index_expr: None,
                    });
                }
                // An index on a function of the whole value.
                5 => {
                    self.must(&format!("CREATE INDEX {name} ON {}(hex(c))", table.name));
                    self.model.dependents.push(Dependent {
                        object: Some(("INDEX", name)),
                        table: table.name,
                        fields: Vec::new(),
                        by_name: false,
                        whole: Some(table.ty),
                        index_expr: None,
                    });
                }
                // A partial index whose WHERE names a field of the column,
                // with the table and the database before the column.
                8 | 9 => {
                    let base = if rng.random_bool(0.5) {
                        format!("main.{}.c", table.name)
                    } else {
                        format!("\"main\".\"{}\".\"c\"", table.name)
                    };
                    let Some((sql, fields, _, _)) = self.random_leaf(rng, table.ty, &base) else {
                        return;
                    };
                    self.must(&format!(
                        "CREATE INDEX {name} ON {}(id) WHERE {sql} IS NOT NULL",
                        table.name
                    ));
                    self.model.dependents.push(Dependent {
                        object: Some(("INDEX", name)),
                        table: table.name,
                        fields,
                        by_name: false,
                        whole: None,
                        index_expr: None,
                    });
                }
                // A partial index whose WHERE compares the whole value,
                // named in the same way.
                10 => {
                    let column = format!("main.{}.c", table.name);
                    let predicate = match rng.random_range(0..3) {
                        0 => format!("{column} = {column}"),
                        1 => format!("hex({column}) > ''"),
                        _ => format!("{column} IS NOT {}.c", table.name),
                    };
                    self.must(&format!(
                        "CREATE INDEX {name} ON {}(id) WHERE {predicate}",
                        table.name
                    ));
                    self.model.dependents.push(Dependent {
                        object: Some(("INDEX", name)),
                        table: table.name,
                        fields: Vec::new(),
                        by_name: false,
                        whole: Some(table.ty),
                        index_expr: None,
                    });
                }
                // A view that names a field.
                _ => {
                    let Some((sql, fields, _, _)) = self.random_leaf(rng, table.ty, "c") else {
                        return;
                    };
                    self.must(&format!(
                        "CREATE VIEW {name} AS SELECT id, {sql} AS x FROM {}",
                        table.name
                    ));
                    self.model.dependents.push(Dependent {
                        object: Some(("VIEW", name)),
                        table: table.name,
                        fields,
                        by_name: true,
                        whole: None,
                        index_expr: None,
                    });
                }
            }
        }

        fn drop_dependent(&mut self, rng: &mut ChaCha8Rng) {
            let droppable: Vec<usize> = (0..self.model.dependents.len())
                .filter(|at| self.model.dependents[*at].object.is_some())
                .collect();
            let Some(at) = droppable.choose(rng) else {
                return;
            };
            let dependent = self.model.dependents.remove(*at);
            let (kind, name) = dependent.object.unwrap();
            self.must(&format!("DROP {kind} {name}"));
        }

        fn drop_table(&mut self, rng: &mut ChaCha8Rng) {
            if self.model.tables.len() < 2 {
                return;
            }
            let at = rng.random_range(0..self.model.tables.len());
            let table = self.model.tables.remove(at);
            let views: Vec<String> = self
                .model
                .dependents
                .iter()
                .filter(|dependent| dependent.table == table.name)
                .filter_map(|dependent| match &dependent.object {
                    Some(("VIEW", name)) => Some(name.clone()),
                    _ => None,
                })
                .collect();
            for view in views {
                self.must(&format!("DROP VIEW {view}"));
            }
            self.must(&format!("DROP TABLE {}", table.name));
            self.model
                .dependents
                .retain(|dependent| dependent.table != table.name);
            self.model.bytes.retain(|(name, _), _| *name != table.name);
        }

        fn add_field(&mut self, rng: &mut ChaCha8Rng) {
            let ty = rng.random_range(0..self.model.structs.len());
            let name = if rng.random_bool(0.6) {
                FIELD_NAMES.choose(rng).unwrap().to_string()
            } else {
                self.model.fresh("f")
            };
            let field_ty = self.model.random_ty(rng, self.model.structs.len());
            let label = self.model.label(field_ty);
            let exists = self.model.structs[ty].position_of(&name).is_some();
            let holds_itself = matches!(field_ty, Ty::Struct(inner) if self.model.holds(inner, ty));
            let refused = exists || holds_itself || self.model.has_whole_value_key(ty);
            let if_not_exists = rng.random_bool(0.2);
            let sql = format!(
                "ALTER TYPE {} ADD FIELD {}{name} {label}",
                self.model.structs[ty].name,
                if if_not_exists { "IF NOT EXISTS " } else { "" }
            );
            if if_not_exists && exists {
                self.must(&sql);
                return;
            }
            if self.expect(&sql, refused) {
                self.model.structs[ty].fields.push(Field {
                    name: Some(name),
                    ty: field_ty,
                    label,
                });
            }
        }

        /// Runs a change of a field that the stored expressions can stand
        /// against. Returns whether it ran.
        fn change_named_field(
            &mut self,
            sql: &str,
            ty: usize,
            position: usize,
            other: bool,
        ) -> bool {
            let (exact, by_name) = self.model.field_dependents(ty, position);
            match (self.execute(sql), other || exact) {
                (Ok(()), false) => true,
                (Err(_), true) => false,
                (Ok(()), true) => {
                    self.fail(format!("{sql} was accepted, and the model refuses it"))
                }
                (Err(error), false) if by_name && error.to_string().contains("depends on it") => {
                    self.refused_by_name += 1;
                    false
                }
                (Err(error), false) => self.fail(format!(
                    "{sql} was refused, and the model accepts it: {error}"
                )),
            }
        }

        fn drop_field(&mut self, rng: &mut ChaCha8Rng) {
            let mut ty = rng.random_range(0..self.model.structs.len());
            let mut live = self.model.structs[ty].live();
            let mut position = *live.choose(rng).unwrap();
            // Often the field is one for which a trigger or a DEFAULT
            // writes a value, so that this refusal is met in each run.
            let packed: Vec<(usize, usize)> = self
                .model
                .sides
                .iter()
                .filter_map(|side| side.pack.as_ref())
                .flat_map(|pack| {
                    let has_value = pack.has_value.iter().enumerate();
                    has_value.filter_map(|(at, has_value)| has_value.then_some((pack.ty, at)))
                })
                .filter(|(ty, at)| self.model.structs[*ty].fields[*at].name.is_some())
                .collect();
            if let (Some(chosen), true) = (packed.choose(rng), rng.random_bool(0.35)) {
                (ty, position) = *chosen;
                live = self.model.structs[ty].live();
            }
            let name = self.model.structs[ty].fields[position]
                .name
                .clone()
                .unwrap();
            let sql = format!(
                "ALTER TYPE {} DROP FIELD {name}",
                self.model.structs[ty].name
            );
            let other = live.len() == 1
                || self.model.has_whole_value_key(ty)
                || self.model.has_stored_value_at(ty, position);
            if self.change_named_field(&sql, ty, position, other) {
                let struct_ty = &mut self.model.structs[ty];
                struct_ty.fields[position].name = None;
                struct_ty.dropped_names.insert(name);
            }
        }

        fn rename_field(&mut self, rng: &mut ChaCha8Rng) {
            let ty = rng.random_range(0..self.model.structs.len());
            let position = *self.model.structs[ty].live().choose(rng).unwrap();
            let from = self.model.structs[ty].fields[position]
                .name
                .clone()
                .unwrap();
            let to = if rng.random_bool(0.5) {
                FIELD_NAMES.choose(rng).unwrap().to_string()
            } else {
                self.model.fresh("r")
            };
            let taken = self.model.structs[ty]
                .position_of(&to)
                .is_some_and(|other| other != position);
            let sql = format!(
                "ALTER TYPE {} RENAME FIELD {from} TO {to}",
                self.model.structs[ty].name
            );
            if self.change_named_field(&sql, ty, position, taken) {
                self.model.structs[ty].fields[position].name = Some(to);
            }
        }

        fn alter_field_type(&mut self, rng: &mut ChaCha8Rng) {
            let ty = rng.random_range(0..self.model.structs.len());
            let position = *self.model.structs[ty].live().choose(rng).unwrap();
            let field = self.model.structs[ty].fields[position].clone();
            let label = *["INT", "INTEGER", "TEXT", "REAL", "BLOB"]
                .choose(rng)
                .unwrap();
            let same_kind = match field.ty {
                Ty::Int => label == "INT" || label == "INTEGER",
                Ty::Text => label == "TEXT",
                Ty::Real => label == "REAL",
                Ty::Blob => label == "BLOB",
                Ty::Struct(_) => false,
            };
            let sql = format!(
                "ALTER TYPE {} ALTER FIELD {} TYPE {label}",
                self.model.structs[ty].name,
                field.name.unwrap()
            );
            if self.expect(&sql, !same_kind) {
                self.model.structs[ty].fields[position].label = label.to_string();
            }
        }

        /// A value for `c` of a new row, as the model has it and as a
        /// statement writes it.
        fn random_c(
            &self,
            rng: &mut ChaCha8Rng,
            table: &Table,
            id: i64,
        ) -> (Option<Vec<Val>>, String) {
            if table.key != Key::UniqueStruct && rng.random_bool(0.1) {
                return (None, "NULL".to_string());
            }
            let raw = rng.random_bool(0.4);
            let mut values = self.model.random_struct(rng, table.ty, raw);
            if table.key == Key::UniqueStruct {
                // The first field makes the value another one than each
                // other value of the column.
                set_at(&mut values, 0, Val::Int(id));
            }
            let sql = if raw {
                format!("x'{}'", hex(&encode(&values, Some(rng))))
            } else {
                literal(&Val::Struct(values.clone()))
            };
            (Some(values), sql)
        }

        fn random_u(
            &self,
            rng: &mut ChaCha8Rng,
            table: &Table,
            id: i64,
        ) -> (Option<(usize, Val)>, String) {
            if table.key == Key::UniqueUnion {
                return (Some((0, Val::Int(id))), format!("union_value('n', {id})"));
            }
            if rng.random_bool(0.2) {
                return (None, "NULL".to_string());
            }
            let at = rng.random_range(0..self.model.union.len());
            let variant = &self.model.union[at];
            let raw = rng.random_bool(0.4);
            let value = match variant.ty {
                Ty::Struct(inner) if !rng.random_bool(0.1) => {
                    Val::Struct(self.model.random_struct(rng, inner, raw))
                }
                Ty::Struct(_) => Val::Null,
                ty => self.model.random_value(rng, ty),
            };
            let sql = if raw {
                // The position of the variant, and a record of its value.
                let mut bytes = vec![at as u8];
                bytes.extend(encode(std::slice::from_ref(&value), Some(rng)));
                format!("x'{}'", hex(&bytes))
            } else {
                format!("union_value('{}', {})", variant.name, literal(&value))
            };
            (Some((at, value)), sql)
        }

        fn insert(&mut self, rng: &mut ChaCha8Rng, outcome: &mut Outcome) {
            let Some(at) = (0..self.model.tables.len())
                .collect::<Vec<_>>()
                .choose(rng)
                .copied()
            else {
                return;
            };
            self.model.next_id += 1;
            let id = self.model.next_id;
            let table = self.model.tables[at].clone();
            let (c, c_sql) = self.random_c(rng, &table, id);
            let (u, u_sql) = self.random_u(rng, &table, id);
            self.must(&format!(
                "INSERT INTO {}(id, c, u) VALUES ({id}, {c_sql}, {u_sql})",
                table.name
            ));
            self.model.tables[at].rows.insert(id, Row { c, u });
            outcome.touched.insert((table.name, id));
        }

        /// A `struct_pack()` that the type of the column refuses.
        fn insert_refused(&mut self, rng: &mut ChaCha8Rng) {
            let Some(table) = self.model.tables.choose(rng).cloned() else {
                return;
            };
            let fields = &self.model.structs[table.ty].fields;
            let dropped: Vec<usize> = (0..fields.len())
                .filter(|position| fields[*position].name.is_none())
                .collect();
            let mut values = vec![Val::Null; fields.len()];
            match dropped.choose(rng) {
                Some(position) if rng.random_bool(0.6) => values[*position] = Val::Int(7),
                _ => values.push(Val::Null),
            }
            let sql = format!(
                "INSERT INTO {}(id, c) VALUES (-1, {})",
                table.name,
                literal(&Val::Struct(values))
            );
            self.expect(&sql, true);
        }

        fn update(&mut self, rng: &mut ChaCha8Rng, outcome: &mut Outcome) {
            let tables: Vec<usize> = (0..self.model.tables.len())
                .filter(|at| !self.model.tables[*at].rows.is_empty())
                .collect();
            let Some(at) = tables.choose(rng).copied() else {
                return;
            };
            let table = self.model.tables[at].clone();
            let ids: Vec<i64> = table.rows.keys().copied().collect();
            let id = *ids.choose(rng).unwrap();
            let mut row = table.rows[&id].clone();
            let struct_ty = &self.model.structs[table.ty];
            let live = struct_ty.live();
            // The first field of a UNIQUE column keeps the values apart.
            let settable: Vec<usize> = live
                .iter()
                .copied()
                .filter(|position| table.key != Key::UniqueStruct || *position != 0)
                .collect();
            let sql = match rng.random_range(0..5) {
                // One field of `c`.
                0 | 1 => {
                    let Some(position) = settable.choose(rng).copied() else {
                        return;
                    };
                    let field = &struct_ty.fields[position];
                    let value = self.model.random_value(rng, field.ty);
                    let sql = format!(
                        "UPDATE {} SET c = struct_set(c, '{}', {}) WHERE id = {id}",
                        table.name,
                        field.name.as_ref().unwrap(),
                        literal(&value)
                    );
                    if let Some(values) = &mut row.c {
                        set_at(values, position, value);
                    }
                    sql
                }
                // One field of a struct that is a field of `c`.
                2 => {
                    let nested: Vec<(usize, usize)> = settable
                        .iter()
                        .filter_map(|position| match struct_ty.fields[*position].ty {
                            Ty::Struct(inner) => Some((*position, inner)),
                            _ => None,
                        })
                        .collect();
                    let Some((position, inner)) = nested.choose(rng).copied() else {
                        return;
                    };
                    let outer_name = struct_ty.fields[position].name.as_ref().unwrap();
                    let inner_ty = &self.model.structs[inner];
                    let inner_position = *inner_ty.live().choose(rng).unwrap();
                    let inner_field = &inner_ty.fields[inner_position];
                    let value = self.model.random_value(rng, inner_field.ty);
                    let inner_base = if rng.random_bool(0.5) {
                        format!("struct_extract(c, '{outer_name}')")
                    } else {
                        format!("c.{outer_name}")
                    };
                    let sql = format!(
                        "UPDATE {} SET c = struct_set(c, '{outer_name}', struct_set({inner_base}, \
                         '{}', {})) WHERE id = {id}",
                        table.name,
                        inner_field.name.as_ref().unwrap(),
                        literal(&value)
                    );
                    if let Some(values) = &mut row.c {
                        // A struct that is NULL stays NULL.
                        let changed = match values.get(position) {
                            Some(Val::Struct(inner_values)) => {
                                let mut inner_values = inner_values.clone();
                                set_at(&mut inner_values, inner_position, value);
                                Val::Struct(inner_values)
                            }
                            _ => Val::Null,
                        };
                        set_at(values, position, changed);
                    }
                    sql
                }
                // One field of the struct of a variant of `u`.
                3 => {
                    if table.key == Key::UniqueUnion {
                        return;
                    }
                    let Some((variant_at, Val::Struct(payload))) = row.u.clone() else {
                        return;
                    };
                    let variant = &self.model.union[variant_at];
                    let Ty::Struct(inner) = variant.ty else {
                        return;
                    };
                    let inner_ty = &self.model.structs[inner];
                    let inner_position = *inner_ty.live().choose(rng).unwrap();
                    let inner_field = &inner_ty.fields[inner_position];
                    let value = self.model.random_value(rng, inner_field.ty);
                    let base = if rng.random_bool(0.5) {
                        format!("union_extract(u, '{}')", variant.name)
                    } else {
                        format!("u.{}", variant.name)
                    };
                    let sql = format!(
                        "UPDATE {} SET u = union_value('{}', struct_set({base}, '{}', {})) \
                         WHERE id = {id} AND union_tag(u) = '{}'",
                        table.name,
                        variant.name,
                        inner_field.name.as_ref().unwrap(),
                        literal(&value),
                        variant.name
                    );
                    let mut payload = payload;
                    set_at(&mut payload, inner_position, value);
                    row.u = Some((variant_at, Val::Struct(payload)));
                    sql
                }
                // The whole value.
                _ => {
                    let (c, c_sql) = self.random_c(rng, &table, id);
                    row.c = c;
                    format!("UPDATE {} SET c = {c_sql} WHERE id = {id}", table.name)
                }
            };
            self.must(&sql);
            self.model.tables[at].rows.insert(id, row);
            outcome.touched.insert((table.name, id));
        }

        fn delete(&mut self, rng: &mut ChaCha8Rng) {
            let tables: Vec<usize> = (0..self.model.tables.len())
                .filter(|at| self.model.tables[*at].rows.len() > 3)
                .collect();
            let Some(at) = tables.choose(rng).copied() else {
                return;
            };
            let ids: Vec<i64> = self.model.tables[at].rows.keys().copied().collect();
            let id = *ids.choose(rng).unwrap();
            let name = self.model.tables[at].name.clone();
            self.must(&format!("DELETE FROM {name} WHERE id = {id}"));
            self.model.tables[at].rows.remove(&id);
            self.model.bytes.remove(&(name, id));
        }

        fn transaction(&mut self, rng: &mut ChaCha8Rng) {
            if self.snapshots.is_empty() {
                let begin = if self.mvcc {
                    "BEGIN CONCURRENT"
                } else {
                    "BEGIN"
                };
                self.must(begin);
                self.snapshots.push(self.model.clone());
                return;
            }
            let depth = self.snapshots.len() - 1;
            match rng.random_range(0..7) {
                0 | 1 if depth < 3 => {
                    self.must(&format!("SAVEPOINT sp{}", depth + 1));
                    self.snapshots.push(self.model.clone());
                }
                2 if depth > 0 => {
                    self.must(&format!("ROLLBACK TO sp{depth}"));
                    self.model = self.snapshots[depth].clone();
                }
                3 if depth > 0 => {
                    self.must(&format!("RELEASE sp{depth}"));
                    self.snapshots.pop();
                }
                4 => {
                    self.must("ROLLBACK");
                    self.model = self.snapshots[0].clone();
                    self.snapshots.clear();
                }
                _ => {
                    self.must("COMMIT");
                    self.snapshots.clear();
                }
            }
        }

        fn reopen(&mut self) {
            self.log.push("-- the database is opened again".to_string());
            self.conn.close().unwrap();
            self.other.close().unwrap();
            // The connections are dropped before the database is opened
            // again, so that the new ones read the file.
            let db = open(&self.path);
            self.conn = connect(&db);
            self.other = connect(&db);
            self.db = db;
            // The temporary database of a connection goes with it.
            self.temp_keys.clear();
        }

        /// Makes a table beside the ones whose rows the model has, with
        /// one of the things that the schema stores for a table.
        fn create_side(&mut self, rng: &mut ChaCha8Rng) {
            let kind = rng.random_range(0..7);
            self.create_side_of(rng, kind);
        }

        /// A side of the kind `kind`: see the arms below.
        fn create_side_of(&mut self, rng: &mut ChaCha8Rng, kind: u32) {
            if self.model.sides.len() >= 5 {
                return;
            }
            let ty = rng.random_range(0..self.model.structs.len());
            let ty_name = self.model.structs[ty].name.clone();
            let name = self.model.fresh("s");
            let mut drop = vec![format!("DROP TABLE {name}")];
            let mut types = 0;
            let mut pack = None;
            let mut whole = None;
            let mut named: Vec<(Vec<(usize, usize)>, bool)> = Vec::new();
            match kind {
                // Columns of arrays of the struct type and of the union
                // type, and an index that names one of them.
                0 => {
                    self.must(&format!(
                        "CREATE TABLE {name}(id INTEGER PRIMARY KEY, arr {ty_name}[], us un[]) \
                         STRICT"
                    ));
                    let (key, of_struct, of_union) = match rng.random_range(0..9) {
                        7 => (
                            format!("(id) WHERE main.{name}.arr = main.{name}.arr"),
                            true,
                            false,
                        ),
                        8 => (
                            format!("(id) WHERE main.{name}.arr IS NOT NULL"),
                            false,
                            false,
                        ),
                        0 => ("(array_length(arr))".to_string(), true, false),
                        1 => ("(hex(arr))".to_string(), true, false),
                        2 => (format!("(id) WHERE {name}.arr = {name}.arr"), true, false),
                        3 => ("(id) WHERE arr IS NOT NULL".to_string(), false, false),
                        4 => ("(hex(us))".to_string(), false, true),
                        5 => ("(id) WHERE array_length(us) > 0".to_string(), false, true),
                        _ => ("(id) WHERE us IS NULL".to_string(), false, false),
                    };
                    self.must(&format!("CREATE INDEX {name}_i ON {name}{key}"));
                    if of_struct {
                        whole = Some(ty);
                    }
                    if of_union {
                        self.model.union_keys.push(name.clone());
                    }
                }
                // A domain over the struct type, with a CHECK that names a
                // field, and a column of the domain.
                1 => {
                    let domain = self.model.fresh("dm");
                    let check = match self.random_leaf(rng, ty, "value") {
                        Some((sql, fields, _, _)) if rng.random_bool(0.6) => {
                            named.push((fields, true));
                            format!(" CHECK ({sql} IS NULL OR {sql} IS NOT NULL)")
                        }
                        _ => String::new(),
                    };
                    self.must(&format!("CREATE DOMAIN {domain} AS {ty_name}{check}"));
                    // The engine cannot compile a CHECK that reads a field
                    // of `value`, so a table with a column of such a domain
                    // takes no row and fails integrity_check. Only a domain
                    // without a CHECK gets a column.
                    let key = rng.random_range(0..3);
                    if check.is_empty() {
                        self.must(&format!(
                            "CREATE TABLE {name}(id INTEGER PRIMARY KEY, c {domain}{}) STRICT",
                            if key == 0 { " UNIQUE" } else { "" }
                        ));
                        if key == 1 {
                            self.must(&format!("CREATE INDEX {name}_i ON {name}(hex(c))"));
                        }
                        if key < 2 {
                            whole = Some(ty);
                        }
                    } else {
                        self.must(&format!(
                            "CREATE TABLE {name}(id INTEGER PRIMARY KEY) STRICT"
                        ));
                    }
                    drop.push(format!("DROP DOMAIN {domain}"));
                    types = 1;
                }
                // Generated columns that give text of the whole value, the
                // second through the first, and an index that names one.
                2 => {
                    self.must(&format!(
                        "CREATE TABLE {name}(id INTEGER PRIMARY KEY, c {ty_name}, \
                         g TEXT AS (hex(c)), h TEXT AS (lower(g))) STRICT"
                    ));
                    let (key, is_whole) = match rng.random_range(0..10) {
                        0 => ("(h)".to_string(), true),
                        1 => ("(lower(g))".to_string(), true),
                        2 => ("(id) WHERE g > 'x'".to_string(), true),
                        3 => ("(id) WHERE length(h) > 2".to_string(), true),
                        4 => ("(id) WHERE c IS NOT NULL".to_string(), false),
                        5 => (format!("(id) WHERE main.{name}.g > 'x'"), true),
                        6 => (format!("(id) WHERE length(main.{name}.h) > 2"), true),
                        // hex() of a value is NULL when the value is.
                        7 => (format!("(id) WHERE main.{name}.g IS NOT NULL"), false),
                        8 => ("(id) WHERE hex(c) IS NULL".to_string(), false),
                        _ => (String::new(), false),
                    };
                    if !key.is_empty() {
                        self.must(&format!("CREATE INDEX {name}_i ON {name}{key}"));
                    }
                    if is_whole {
                        whole = Some(ty);
                    }
                }
                // A foreign key on a column of the struct type, whose other
                // side is a BLOB. The parent column need not be a key.
                5 => {
                    let (parent, child) = if rng.random_bool(0.7) {
                        ("BLOB PRIMARY KEY".to_string(), ty_name.clone())
                    } else {
                        (ty_name.clone(), "BLOB".to_string())
                    };
                    let action = ["", " ON DELETE CASCADE", " ON UPDATE CASCADE"]
                        .choose(rng)
                        .unwrap();
                    self.must(&format!(
                        "CREATE TABLE {name}_par(k {parent}, n INT) STRICT"
                    ));
                    self.must(&format!(
                        "CREATE TABLE {name}(id INTEGER PRIMARY KEY, \
                         c {child} REFERENCES {name}_par(k){action}) STRICT"
                    ));
                    drop.push(format!("DROP TABLE {name}_par"));
                    whole = Some(ty);
                }
                // A trigger or a DEFAULT that writes struct_pack() to a
                // column of the struct type, and a trigger that names a
                // field.
                kind => {
                    let fields = self.model.structs[ty].fields.clone();
                    let count = rng.random_range(1..=fields.len());
                    let has_value: Vec<bool> = fields[..count]
                        .iter()
                        .map(|field| {
                            field.name.is_some()
                                && !matches!(field.ty, Ty::Struct(_))
                                && rng.random_bool(0.5)
                        })
                        .collect();
                    let values: Vec<&str> = has_value
                        .iter()
                        .map(|has_value| if *has_value { "1" } else { "NULL" })
                        .collect();
                    let packed = format!("struct_pack({})", values.join(", "));
                    let run = if kind == 3 {
                        self.must(&format!(
                            "CREATE TABLE {name}(id INTEGER PRIMARY KEY, c {ty_name} \
                             DEFAULT ({packed})) STRICT"
                        ));
                        if rng.random_bool(0.5) {
                            format!("INSERT INTO {name} DEFAULT VALUES")
                        } else {
                            format!("INSERT INTO {name}(id) VALUES (NULL)")
                        }
                    } else {
                        self.must(&format!(
                            "CREATE TABLE {name}(id INTEGER PRIMARY KEY, c {ty_name}) STRICT"
                        ));
                        self.must(&format!(
                            "CREATE TABLE {name}_src(id INTEGER PRIMARY KEY) STRICT"
                        ));
                        // A kind from 10 on names the statement of the
                        // trigger.
                        let write_kind = match kind.checked_sub(10) {
                            Some(write_kind) => write_kind,
                            None => rng.random_range(0..7),
                        };
                        let write = match write_kind {
                            // The list of columns names the rowid.
                            3 => format!("INSERT INTO {name}(_rowid_, c) VALUES (NULL, {packed})"),
                            4 => format!("INSERT INTO {name}(c, oid) VALUES ({packed}, NULL)"),
                            5 => {
                                format!("INSERT INTO {name}(\"rowid\", c) VALUES (NULL, {packed})")
                            }
                            6 => format!("INSERT INTO {name} VALUES (NULL, {packed})"),
                            0 => format!("INSERT INTO {name}(c) VALUES ({packed})"),
                            1 => format!("UPDATE {name} SET c = {packed}"),
                            _ => format!(
                                "INSERT INTO {name}(id, c) VALUES (1, NULL) \
                                 ON CONFLICT(id) DO UPDATE SET c = coalesce(c, {packed})"
                            ),
                        };
                        self.must(&format!(
                            "CREATE TRIGGER {name}_tr AFTER INSERT ON {name}_src BEGIN {write}; END"
                        ));
                        let live = self.model.structs[ty].live();
                        if rng.random_bool(0.4) {
                            let position = *live.choose(rng).unwrap();
                            let field = fields[position].name.clone().unwrap();
                            self.must(&format!(
                                "CREATE TRIGGER {name}_nm AFTER DELETE ON {name}_src BEGIN \
                                 UPDATE {name} SET c = struct_set(c, '{field}', NULL); END"
                            ));
                            named.push((vec![(ty, position)], true));
                        }
                        drop.insert(0, format!("DROP TABLE {name}_src"));
                        format!("INSERT INTO {name}_src VALUES (NULL)")
                    };
                    pack = Some(Pack { ty, has_value, run });
                }
            }
            if whole.is_some() {
                named.push((Vec::new(), false));
            }
            for (fields, by_name) in named {
                self.model.dependents.push(Dependent {
                    object: None,
                    table: name.clone(),
                    fields,
                    by_name,
                    whole: if by_name { None } else { whole },
                    index_expr: None,
                });
            }
            self.model.sides.push(Side {
                name,
                drop,
                types,
                pack,
            });
        }

        fn drop_side(&mut self, rng: &mut ChaCha8Rng) {
            if self.model.sides.is_empty() {
                return;
            }
            let at = rng.random_range(0..self.model.sides.len());
            let side = self.model.sides.remove(at);
            for sql in &side.drop {
                self.must(sql);
            }
            self.model
                .dependents
                .retain(|dependent| dependent.table != side.name);
            self.model.union_keys.retain(|name| *name != side.name);
        }

        /// Each trigger and each DEFAULT that the schema stores still runs:
        /// no change of a type broke one.
        fn check_sides(&mut self) {
            for side in self.model.sides.clone() {
                if let Some(pack) = side.pack {
                    self.must(&pack.run);
                }
            }
        }

        /// A step on the struct type whose fields have keywords as names.
        fn keywords_step(&mut self, rng: &mut ChaCha8Rng) {
            let Some(mut keywords) = self.model.keywords.clone() else {
                self.must("CREATE TYPE kw AS STRUCT(\"key\" INT, \"order\" INT, plain INT)");
                self.must("CREATE TABLE kwt(id INTEGER PRIMARY KEY, c kw) STRICT");
                self.must("INSERT INTO kwt VALUES (1, struct_pack(10, 20, 30))");
                self.model.keywords = Some(Keywords {
                    fields: ["\"key\"", "\"order\"", "plain"]
                        .map(|name| Some(name.to_string()))
                        .to_vec(),
                    dependents: Vec::new(),
                    is_changed: false,
                });
                return;
            };
            let live: Vec<usize> = (0..keywords.fields.len())
                .filter(|position| keywords.fields[*position].is_some())
                .collect();
            let position = *live.choose(rng).unwrap();
            let stored = keywords.fields[position].clone().unwrap();
            let plain = stored.trim_matches('"').to_string();
            let is_named = keywords
                .dependents
                .iter()
                .any(|(_, _, named)| *named == position);
            match rng.random_range(0..5) {
                0 | 1 if keywords.dependents.len() < 3 => {
                    let name = self.model.fresh("kwo");
                    let kind = match rng.random_range(0..4) {
                        0 => {
                            self.must(&format!(
                                "CREATE INDEX {name} ON kwt(struct_extract(c, '{stored}'))"
                            ));
                            "INDEX"
                        }
                        // A view names the field with its quotes, which the
                        // name in the syntax tree has not.
                        1 => {
                            self.must(&format!(
                                "CREATE VIEW {name} AS SELECT c.{stored} AS x FROM kwt"
                            ));
                            "VIEW"
                        }
                        2 => {
                            self.must(&format!(
                                "CREATE VIEW {name} AS SELECT struct_extract(c, '{stored}') AS x \
                                 FROM kwt"
                            ));
                            "VIEW"
                        }
                        // A trigger names it without the quotes, in capitals.
                        _ => {
                            self.must(&format!(
                                "CREATE TRIGGER {name} AFTER DELETE ON kwt BEGIN \
                                 SELECT struct_extract(old.c, '{}'); END",
                                plain.to_uppercase()
                            ));
                            "TRIGGER"
                        }
                    };
                    keywords.dependents.push((kind, name, position));
                }
                0 | 1 => {}
                2 if !keywords.dependents.is_empty() => {
                    let at = rng.random_range(0..keywords.dependents.len());
                    let (kind, name, _) = keywords.dependents.remove(at);
                    self.must(&format!("DROP {kind} {name}"));
                }
                2 => {}
                3 => {
                    let to = self.model.fresh("kq");
                    let sql = format!("ALTER TYPE kw RENAME FIELD {stored} TO {to}");
                    if self.expect_dependent(&sql, is_named) {
                        keywords.fields[position] = Some(to);
                        keywords.is_changed = true;
                    }
                }
                _ => {
                    // DROP FIELD finds the field with its quotes and
                    // without. `order` alone is no name in a statement.
                    let written = if rng.random_bool(0.5) && plain != "order" {
                        &plain
                    } else {
                        &stored
                    };
                    let sql = format!("ALTER TYPE kw DROP FIELD {written}");
                    if live.len() == 1 {
                        self.expect(&sql, true);
                    } else if self.expect_dependent(&sql, is_named) {
                        keywords.fields[position] = None;
                        keywords.is_changed = true;
                    }
                }
            }
            self.model.keywords = Some(keywords);
        }

        /// Runs a change of a field, which is refused when something names
        /// the field, and then with the error of a dependent.
        fn expect_dependent(&mut self, sql: &str, refused: bool) -> bool {
            match (self.execute(sql), refused) {
                (Ok(()), false) => true,
                (Err(error), true) if error.to_string().contains("depends on it") => false,
                (Err(error), _) => self.fail(format!("{sql}: {error}")),
                (Ok(()), true) => {
                    self.fail(format!("{sql} was accepted, and the model refuses it"))
                }
            }
        }

        fn check_keywords(&mut self) {
            let Some(keywords) = self.model.keywords.clone() else {
                return;
            };
            for (position, stored) in keywords.fields.iter().enumerate() {
                let Some(stored) = stored else {
                    continue;
                };
                let sql = format!("SELECT struct_extract(c, '{stored}') FROM kwt");
                let rows = must_query(&self.conn, &sql);
                if rows != [[Val::Int((position as i64 + 1) * 10)]] {
                    self.fail(format!("{sql} gives {rows:?}"));
                }
            }
            if keywords.is_changed {
                let fields: Vec<String> = keywords
                    .fields
                    .iter()
                    .map(|field| match field {
                        Some(stored) => format!("{stored} INT"),
                        None => "DROPPED".to_string(),
                    })
                    .collect();
                let expected = format!("CREATE TYPE kw AS STRUCT ({})", fields.join(", "));
                let rows = must_query(
                    &self.conn,
                    "SELECT sql FROM __turso_internal_types WHERE name = 'kw'",
                );
                if rows != [[Val::Text(expected.clone())]] {
                    self.fail(format!("the catalog has {rows:?} for kw, not {expected}"));
                }
            }
        }

        /// The limit that the README states: the checks of ADD FIELD and
        /// DROP FIELD read the temporary database of the connection that
        /// runs the statement, and of no other. So `other`, which has a key
        /// on whole values in its temporary database, is refused, and the
        /// model, which is the model of `conn`, does not know the key.
        fn temp_step(&mut self, rng: &mut ChaCha8Rng) {
            if !self.snapshots.is_empty() {
                return;
            }
            let run_on_other = |scenario: &mut Self, sql: &str| {
                scenario
                    .log
                    .push(format!("-- on the other connection: {sql}"));
                scenario.other.execute(sql)
            };
            if self.temp_keys.len() < 2 && rng.random_bool(0.5) {
                let ty = rng.random_range(0..self.model.structs.len());
                let name = self.model.fresh("tk");
                let sql = format!(
                    "CREATE TEMP TABLE {name}(id INTEGER PRIMARY KEY, c {} UNIQUE) STRICT",
                    self.model.structs[ty].name
                );
                if let Err(error) = run_on_other(self, &sql) {
                    self.fail(format!("{sql}: {error}"));
                }
                self.temp_keys.push((name, ty));
                return;
            }
            let Some((_, ty)) = self.temp_keys.choose(rng).cloned() else {
                return;
            };
            let field = self.model.fresh("tf");
            let sql = format!(
                "ALTER TYPE {} ADD FIELD {field} INT",
                self.model.structs[ty].name
            );
            match run_on_other(self, &sql) {
                Err(error) if error.to_string().contains("compares whole values") => {}
                other => self.fail(format!(
                    "{sql} on the connection that has the temporary key: {other:?}"
                )),
            }
        }

        /// Checks the rows of each table of `model` on `conn`: each field
        /// through each way to read it, and the bytes of each row that the
        /// last step did not write.
        fn check_rows(&mut self, on_other: bool, outcome: &Outcome) {
            let conn = if on_other {
                self.other.clone()
            } else {
                self.conn.clone()
            };
            let model = if on_other && !self.snapshots.is_empty() {
                // The other connection reads what is committed.
                self.snapshots[0].clone()
            } else {
                self.model.clone()
            };
            let mut bytes_now = BTreeMap::new();
            for table in &model.tables {
                let mut c_reads = Vec::new();
                reads(
                    &model,
                    table.ty,
                    "c",
                    Some(("c", 1)),
                    &mut Vec::new(),
                    &mut c_reads,
                );
                // The reads of `u`: its variant, and the value or the fields
                // of each variant.
                let mut u_sql = vec!["union_tag(u)".to_string()];
                let mut u_expected: Vec<ExpectedOf> = Vec::new();
                let variants = model.union.clone();
                u_expected.push(Box::new(move |row: &Row| match &row.u {
                    Some((at, _)) => Val::Text(variants[*at].name.clone()),
                    None => Val::Null,
                }));
                for (at, variant) in model.union.iter().enumerate() {
                    match variant.ty {
                        Ty::Struct(inner) => {
                            let mut inner_reads = Vec::new();
                            reads(
                                &model,
                                inner,
                                &format!("union_extract(u, '{}')", variant.name),
                                Some((&format!("u.{}", variant.name), 2)),
                                &mut Vec::new(),
                                &mut inner_reads,
                            );
                            for read in inner_reads {
                                u_sql.push(read.sql);
                                u_expected.push(Box::new(move |row: &Row| match &row.u {
                                    Some((variant_at, Val::Struct(values)))
                                        if *variant_at == at =>
                                    {
                                        value_at(Some(values), &read.path)
                                    }
                                    _ => Val::Null,
                                }));
                            }
                        }
                        _ => {
                            for sql in [
                                format!("union_extract(u, '{}')", variant.name),
                                format!("u.{}", variant.name),
                            ] {
                                u_sql.push(sql);
                                u_expected.push(Box::new(move |row: &Row| match &row.u {
                                    Some((variant_at, value)) if *variant_at == at => value.clone(),
                                    _ => Val::Null,
                                }));
                            }
                        }
                    }
                }
                let mut columns =
                    vec!["id".to_string(), "hex(c)".to_string(), "hex(u)".to_string()];
                columns.extend(c_reads.iter().map(|read| read.sql.clone()));
                columns.extend(u_sql.iter().cloned());
                // A statement with very many columns is slow to compile, and
                // the columns are checked in parts.
                let mut actual: BTreeMap<i64, Vec<Val>> = BTreeMap::new();
                for part in columns[3..]
                    .chunks(40)
                    .chain(std::iter::once(&columns[..0]))
                {
                    let sql = format!(
                        "SELECT id, hex(c), hex(u){}{} FROM {} ORDER BY id",
                        if part.is_empty() { "" } else { ", " },
                        part.join(", "),
                        table.name
                    );
                    let rows = match query(&conn, &sql) {
                        Ok(rows) => rows,
                        Err(error) => self.fail(format!("{sql}: {error}")),
                    };
                    if rows.len() != table.rows.len() {
                        self.fail(format!(
                            "{} has {} rows, and the model has {}",
                            table.name,
                            rows.len(),
                            table.rows.len()
                        ));
                    }
                    for row in rows {
                        let Val::Int(id) = row[0] else {
                            self.fail(format!("{sql}: id is {:?}", row[0]));
                        };
                        let entry = actual.entry(id).or_insert_with(|| row[..3].to_vec());
                        entry.extend_from_slice(&row[3..]);
                    }
                }
                for (id, expected_row) in &table.rows {
                    let Some(row) = actual.get(id) else {
                        self.fail(format!("{} has no row {id}", table.name));
                    };
                    let expected: Vec<Val> = c_reads
                        .iter()
                        .map(|read| value_at(expected_row.c.as_ref(), &read.path))
                        .chain(u_expected.iter().map(|expected| expected(expected_row)))
                        .collect();
                    for (at, expected) in expected.iter().enumerate() {
                        if row[3 + at] != *expected {
                            self.fail(format!(
                                "{}{} row {id}: {} reads {:?}, and the model has {expected:?}\n\
                                 the row of the model: {expected_row:?}\nc = {:?}, u = {:?}",
                                table.name,
                                if on_other { " (other connection)" } else { "" },
                                columns[3 + at],
                                row[3 + at],
                                row[1],
                                row[2],
                            ));
                        }
                    }
                    if expected_row.c.is_none() != (row[1] == Val::Text(String::new()))
                        && expected_row
                            .c
                            .as_ref()
                            .is_some_and(|values| !values.is_empty())
                    {
                        self.fail(format!("{} row {id}: c is {:?}", table.name, row[1]));
                    }
                    bytes_now.insert((table.name.clone(), *id), row[1..3].to_vec());
                }
            }
            for (key, bytes) in &bytes_now {
                if outcome.touched.contains(key) {
                    continue;
                }
                if let Some(before) = model.bytes.get(key) {
                    if before != bytes {
                        self.fail(format!(
                            "the bytes of row {key:?} changed from {before:?} to {bytes:?}, and \
                             no statement wrote the row"
                        ));
                    }
                }
            }
            if !on_other {
                self.model.bytes = bytes_now;
            }
        }

        /// A scan of an index on a field finds the rows that a scan of the
        /// table finds, and the rows of the model.
        fn check_indexes(&mut self, rng: &mut ChaCha8Rng) {
            for dependent in self.model.dependents.clone() {
                let Some((expr, path)) = &dependent.index_expr else {
                    continue;
                };
                let table = self
                    .model
                    .tables
                    .iter()
                    .find(|table| table.name == dependent.table)
                    .unwrap()
                    .clone();
                let values: Vec<Val> = table
                    .rows
                    .values()
                    .map(|row| value_at(row.c.as_ref(), path))
                    .filter(|value| *value != Val::Null)
                    .collect();
                let Some(value) = values.choose(rng) else {
                    continue;
                };
                let expected: Vec<Vec<Val>> = table
                    .rows
                    .iter()
                    .filter(|(_, row)| value_at(row.c.as_ref(), path) == *value)
                    .map(|(id, _)| vec![Val::Int(*id)])
                    .collect();
                for hint in ["", " NOT INDEXED"] {
                    let sql = format!(
                        "SELECT id FROM {}{hint} WHERE {expr} = {} ORDER BY id",
                        table.name,
                        literal(value)
                    );
                    match query(&self.conn, &sql) {
                        Ok(rows) if rows == expected => {}
                        Ok(rows) => {
                            self.fail(format!("{sql}: {rows:?}, and the model has {expected:?}"))
                        }
                        Err(error) => self.fail(format!("{sql}: {error}")),
                    }
                }
            }
        }

        /// The catalog has one row for each type, each row is a statement
        /// that the parser reads and writes back as it is, and the fields of
        /// each struct type are the fields of the model.
        fn check_catalog(&mut self) {
            let rows = must_query(&self.conn, "SELECT name, sql FROM __turso_internal_types");
            let others = 1
                + self
                    .model
                    .sides
                    .iter()
                    .map(|side| side.types)
                    .sum::<usize>()
                + usize::from(self.model.keywords.is_some());
            if rows.len() != self.model.structs.len() + others {
                self.fail(format!("the catalog has the types {rows:?}"));
            }
            for row in rows {
                let (Val::Text(name), Val::Text(sql)) = (&row[0], &row[1]) else {
                    self.fail(format!("a row of the catalog is {row:?}"));
                };
                let cmd = match Parser::new(sql.as_bytes()).next() {
                    Some(Ok(cmd)) => cmd,
                    other => self.fail(format!("{sql} does not parse: {other:?}")),
                };
                let written = cmd.to_string();
                let again = Parser::new(written.as_bytes()).next().unwrap().unwrap();
                if again != cmd || again.to_string() != written {
                    self.fail(format!(
                        "{sql} is written as {written}, which reads as another type"
                    ));
                }
                let Some(struct_ty) = self.model.structs.iter().find(|ty| ty.name == *name) else {
                    continue;
                };
                let Cmd::Stmt(Stmt::CreateType {
                    body: CreateTypeBody::Struct(fields),
                    ..
                }) = &cmd
                else {
                    self.fail(format!("{sql} is not a struct type"));
                };
                let stored: Vec<(Option<String>, String)> = fields
                    .iter()
                    .map(|field| {
                        (
                            (!field.is_dropped()).then(|| field.name.as_str().to_string()),
                            field.field_type.name.clone(),
                        )
                    })
                    .collect();
                let expected: Vec<(Option<String>, String)> = struct_ty
                    .fields
                    .iter()
                    .map(|field| {
                        (
                            field.name.clone(),
                            if field.name.is_some() {
                                field.label.clone()
                            } else {
                                String::new()
                            },
                        )
                    })
                    .collect();
                if stored != expected {
                    self.fail(format!("{sql}, and the model has the fields {expected:?}"));
                }
            }
        }

        /// The name of a dropped field reads nothing, unless a new field
        /// has the name.
        fn check_dropped_names(&mut self) {
            for table in self.model.tables.clone() {
                let struct_ty = &self.model.structs[table.ty];
                for name in struct_ty.dropped_names.clone() {
                    if struct_ty.position_of(&name).is_some() {
                        continue;
                    }
                    for sql in [
                        format!("SELECT struct_extract(c, '{name}') FROM {}", table.name),
                        format!("SELECT c.{name} FROM {}", table.name),
                        format!("UPDATE {} SET c = struct_set(c, '{name}', 1)", table.name),
                    ] {
                        if query(&self.conn, &sql).is_ok() {
                            self.fail(format!("{sql} reads a dropped field"));
                        }
                    }
                }
            }
        }

        fn check(&mut self, rng: &mut ChaCha8Rng, outcome: &Outcome) {
            self.check_rows(false, outcome);
            if rng.random_bool(0.3) {
                self.check_rows(true, &Outcome::default());
            }
            self.check_indexes(rng);
            self.check_catalog();
            self.check_keywords();
            if rng.random_bool(0.3) {
                self.check_sides();
            }
            if rng.random_bool(0.2) {
                self.check_dropped_names();
            }
            if rng.random_bool(0.15) {
                match query(&self.conn, "PRAGMA integrity_check") {
                    Ok(result) if result == [[Val::Text("ok".to_string())]] => {}
                    other => self.fail(format!("integrity_check: {other:?}")),
                }
            }
        }

        fn step(&mut self, rng: &mut ChaCha8Rng) {
            let mut outcome = Outcome::default();
            match rng.random_range(0..114) {
                0..=2 => self.create_struct(rng),
                3..=5 => self.create_table(rng),
                6..=11 => self.create_dependent(rng),
                12..=14 => self.drop_dependent(rng),
                15 => self.drop_table(rng),
                16..=18 => self.add_variant(rng),
                19..=29 => self.add_field(rng),
                30..=37 => self.drop_field(rng),
                38..=43 => self.rename_field(rng),
                44..=47 => self.alter_field_type(rng),
                48..=65 => self.insert(rng, &mut outcome),
                66..=68 => self.insert_refused(rng),
                69..=84 => self.update(rng, &mut outcome),
                85..=87 => self.delete(rng),
                88..=96 => self.transaction(rng),
                97..=99 if self.snapshots.is_empty() => self.reopen(),
                97..=99 => {}
                100..=104 => self.create_side(rng),
                105..=106 => self.drop_side(rng),
                107..=110 => self.keywords_step(rng),
                _ => self.temp_step(rng),
            }
            self.check(rng, &outcome);
        }
    }

    fn run_scenario(seed: u64, steps: usize, mvcc: bool) -> [usize; 4] {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let mut scenario = Scenario::new(mvcc);
        scenario.create_struct(&mut rng);
        scenario.create_struct(&mut rng);
        scenario.create_union();
        scenario.create_table(&mut rng);
        // Each scenario has a DEFAULT or a trigger that writes
        // struct_pack(), and a key that a foreign key makes, from its start.
        scenario.create_side_of(&mut rng, 3);
        scenario.create_side_of(&mut rng, 10 + (seed % 7) as u32);
        if seed % 3 == 0 {
            scenario.create_side_of(&mut rng, 5);
        }
        for _ in 0..steps {
            scenario.step(&mut rng);
        }
        if !scenario.snapshots.is_empty() {
            scenario.must("COMMIT");
            scenario.snapshots.clear();
        }
        scenario.reopen();
        scenario.check(&mut rng, &Outcome::default());
        [
            scenario.statements,
            scenario.refused_by_name,
            scenario.changes.0,
            scenario.changes.1,
        ]
    }

    fn schema_evolution(name: &str, mvcc: bool) {
        let (_, seed) = helpers::init_fuzz_test(name);
        let scenarios = helpers::fuzz_iterations(6);
        let mut totals = [0usize; 4];
        for scenario in 0..scenarios as u64 {
            // A failure prints this line: `SEED` with the seed of the
            // scenario runs it first.
            println!(
                "{name}: scenario {scenario} has the seed {}",
                seed + scenario
            );
            let counts = run_scenario(seed + scenario, 120, mvcc);
            for (total, count) in totals.iter_mut().zip(counts) {
                *total += count;
            }
        }
        let [statements, refused_by_name, changed, refused] = totals;
        println!(
            "{name}: {scenarios} scenarios, {statements} statements, {changed} changes of a type \
             ran and {refused} were refused, {refused_by_name} of them for the name of a field \
             in a view only"
        );
    }

    /// A random sequence of changes of types, of statements that write and
    /// read values, and of transactions, against a model of the types and
    /// of the rows.
    #[test]
    fn struct_fields_schema_evolution_fuzz() {
        schema_evolution("struct_fields_schema_evolution_fuzz", false);
    }

    /// The same with MVCC, where a transaction is BEGIN CONCURRENT.
    #[test]
    fn struct_fields_schema_evolution_mvcc_fuzz() {
        schema_evolution("struct_fields_schema_evolution_mvcc_fuzz", true);
    }

    /// One column of a record as its bytes: the serial type as it is
    /// written in the header, and the bytes of the value.
    type RawColumn = (Vec<u8>, Vec<u8>);

    fn read_varint(bytes: &[u8]) -> (u64, usize) {
        let mut value = 0u64;
        for (at, byte) in bytes.iter().enumerate().take(8) {
            value = (value << 7) | (byte & 0x7f) as u64;
            if byte & 0x80 == 0 {
                return (value, at + 1);
            }
        }
        ((value << 8) | bytes[8] as u64, 9)
    }

    /// The columns of a record that [encode] made, and the bytes after
    /// them.
    fn split_record(record: &[u8]) -> (Vec<RawColumn>, Vec<u8>) {
        let (header_len, mut at) = read_varint(record);
        let mut data = header_len as usize;
        let mut columns = Vec::new();
        while at < header_len as usize {
            let (serial, len) = read_varint(&record[at..]);
            let size = match serial {
                0 | 8 | 9 => 0,
                1..=4 => serial as usize,
                5 => 6,
                6 | 7 => 8,
                other => (other as usize - 12) / 2,
            };
            columns.push((
                record[at..at + len].to_vec(),
                record[data..data + size].to_vec(),
            ));
            at += len;
            data += size;
        }
        (columns, record[data..].to_vec())
    }

    /// What `struct_set()` must give for `record`: the same bytes with the
    /// column at `position` replaced, and NULL for each column that the
    /// record did not have before it.
    fn reference_set(record: &[u8], position: usize, value: &Val) -> Vec<u8> {
        let (mut columns, rest) = split_record(record);
        while columns.len() <= position {
            columns.push((vec![0], vec![]));
        }
        let (serial, bytes) = column(value, None);
        let mut serial_bytes = Vec::new();
        write_varint(&mut serial_bytes, serial);
        columns[position] = (serial_bytes, bytes);
        let serials: usize = columns.iter().map(|(serial, _)| serial.len()).sum();
        let mut size_len = 1;
        while varint_len((serials + size_len) as u64) != size_len {
            size_len += 1;
        }
        let mut out = Vec::new();
        write_varint(&mut out, (serials + size_len) as u64);
        for (serial, _) in &columns {
            out.extend_from_slice(serial);
        }
        for (_, bytes) in &columns {
            out.extend_from_slice(bytes);
        }
        out.extend(rest);
        out
    }

    fn random_primitive(rng: &mut ChaCha8Rng) -> Val {
        match rng.random_range(0..6) {
            0 => Val::Null,
            1 | 2 => Val::Int(random_int(rng)),
            3 => Val::Real(random_real(rng)),
            4 => {
                // A text that needs two or three bytes for its serial type.
                if rng.random_bool(0.1) {
                    Val::Text("x".repeat(rng.random_range(60..9000)))
                } else {
                    Val::Text(random_text(rng))
                }
            }
            _ => Val::Blob(random_blob(rng)),
        }
    }

    fn bind(statement: &mut turso_core::Statement, at: usize, value: &Val) {
        let value = match value {
            Val::Null => Value::Null,
            Val::Int(i) => Value::from_i64(*i),
            Val::Real(f) => Value::from_f64(*f),
            Val::Text(text) => Value::from_text(text.clone()),
            Val::Blob(blob) => Value::from_blob(blob.clone()),
            Val::Struct(values) => Value::from_blob(encode(values, None)),
        };
        statement.bind_at(at.try_into().unwrap(), value).unwrap();
    }

    /// Records of each length and of each stored form of a value are read
    /// by `struct_extract()` and changed by `struct_set()`, against an
    /// encoder and a decoder of records in this file. Bytes that are no
    /// record give an error or a value, and never a crash.
    #[test]
    fn struct_fields_encoding_fuzz() {
        let (mut rng, _seed) = helpers::init_fuzz_test("struct_fields_encoding_fuzz");
        let dir = TempDir::new().unwrap();
        let db = open(dir.path().join("encoding.db").to_str().unwrap());
        let conn = connect(&db);
        // `wide` has more fields than one byte of header size can count.
        const NARROW: usize = 6;
        const WIDE: usize = 140;
        for (name, count) in [("narrow", NARROW), ("wide", WIDE)] {
            let fields: Vec<String> = (0..count).map(|at| format!("f{at} \"any\"")).collect();
            conn.execute(format!(
                "CREATE TYPE {name} AS STRUCT({})",
                fields.join(", ")
            ))
            .unwrap();
            conn.execute(format!(
                "CREATE TABLE {name}_t(id INTEGER PRIMARY KEY, p {name}) STRICT"
            ))
            .unwrap();
            conn.execute(format!("INSERT INTO {name}_t VALUES (1, NULL)"))
                .unwrap();
        }
        let iterations = helpers::fuzz_iterations(1500);
        let mut sets = 0;
        let mut garbage_errors = 0;
        let mut garbage_values = 0;
        for iteration in 0..iterations {
            let (name, count) = if rng.random_bool(0.85) {
                ("narrow", NARROW)
            } else {
                ("wide", WIDE)
            };
            let len = match rng.random_range(0..10) {
                0 => 0,
                1 => count + rng.random_range(1..4),
                2 | 3 => count,
                _ => rng.random_range(0..=count),
            };
            let values: Vec<Val> = (0..len).map(|_| random_primitive(&mut rng)).collect();
            let mut record = encode(&values, Some(&mut rng));
            // Bytes after the last value of the record are no value. They
            // are read by nothing, and struct_set() keeps them.
            if rng.random_bool(0.1) {
                record.extend((0..rng.random_range(1..6)).map(|_| rng.random::<u8>()));
            }
            let mut write = conn
                .prepare(format!("UPDATE {name}_t SET p = ?1 WHERE id = 1"))
                .unwrap();
            bind(&mut write, 1, &Val::Blob(record.clone()));
            write.run_ignore_rows().unwrap();

            // Each field reads the value at its position, or NULL.
            let positions: Vec<usize> = if count == NARROW {
                (0..count).collect()
            } else {
                (0..8).map(|_| rng.random_range(0..count)).collect()
            };
            let reads: Vec<String> = positions
                .iter()
                .flat_map(|at| [format!("struct_extract(p, 'f{at}')"), format!("p.f{at}")])
                .collect();
            let sql = format!("SELECT {} FROM {name}_t", reads.join(", "));
            let row = must_query(&conn, &sql).remove(0);
            for (at, position) in positions.iter().enumerate() {
                let expected = values.get(*position).cloned().unwrap_or(Val::Null);
                assert_eq!(row[2 * at], expected, "iteration {iteration}: {sql}");
                assert_eq!(row[2 * at + 1], expected, "iteration {iteration}: {sql}");
            }

            // struct_set() gives the bytes that the reference gives, also
            // when it is applied again to its own result.
            let mut expected_record = record.clone();
            for _ in 0..rng.random_range(1..4) {
                let position = rng.random_range(0..count);
                let value = random_primitive(&mut rng);
                let mut set = conn
                    .prepare(format!(
                        "UPDATE {name}_t SET p = struct_set(p, 'f{position}', ?1) WHERE id = 1"
                    ))
                    .unwrap();
                bind(&mut set, 1, &value);
                set.run_ignore_rows().unwrap();
                expected_record = reference_set(&expected_record, position, &value);
                let stored = must_query(&conn, &format!("SELECT p FROM {name}_t")).remove(0);
                assert_eq!(
                    stored[0],
                    Val::Blob(expected_record.clone()),
                    "iteration {iteration}: struct_set of f{position} to {value:?} on {}",
                    hex(&record)
                );
                sets += 1;
            }

            // Bytes that are no record: random bytes, and a record that is
            // cut or has a changed byte.
            let mut garbage = match rng.random_range(0..3) {
                0 => (0..rng.random_range(0..40)).map(|_| rng.random()).collect(),
                1 => record[..rng.random_range(0..=record.len().min(64))].to_vec(),
                _ => record[..record.len().min(200)].to_vec(),
            };
            if !garbage.is_empty() {
                let at = rng.random_range(0..garbage.len());
                garbage[at] = rng.random();
            }
            bind(&mut write, 1, &Val::Blob(garbage.clone()));
            write.reset().unwrap();
            bind(&mut write, 1, &Val::Blob(garbage.clone()));
            write.run_ignore_rows().unwrap();
            let position = rng.random_range(0..count);
            for sql in [
                format!("SELECT struct_extract(p, 'f{position}') FROM {name}_t"),
                format!("SELECT p.f{position} FROM {name}_t"),
                format!("SELECT struct_set(p, 'f{position}', 1) FROM {name}_t"),
                format!("SELECT struct_set(struct_set(p, 'f0', x'00'), 'f{position}', NULL) FROM {name}_t"),
            ] {
                match query(&conn, &sql) {
                    Ok(_) => garbage_values += 1,
                    Err(_) => garbage_errors += 1,
                }
            }
        }
        println!(
            "struct_fields_encoding_fuzz: {iterations} records, {sets} struct_set calls checked \
             byte for byte, {garbage_errors} errors and {garbage_values} values from bytes that \
             are no record"
        );
    }

    fn random_name(rng: &mut ChaCha8Rng) -> String {
        const NAMES: [&str; 18] = [
            "x",
            "y",
            "label",
            "Field",
            "field",
            "type",
            "dropped",
            "DROPPED",
            "variant",
            "value",
            "key",
            "\"key\"",
            "\"two words\"",
            "\"\"",
            "`tick`",
            "\"DROPPED\"",
            "é",
            "_1",
        ];
        NAMES.choose(rng).unwrap().to_string()
    }

    fn random_type_name(rng: &mut ChaCha8Rng) -> String {
        const TYPES: [&str; 12] = [
            "INT",
            "TEXT",
            "integer",
            "BIGINT",
            "DOUBLE PRECISION",
            "\"my type\"",
            "point",
            "VARCHAR(10)",
            "INT[]",
            "NUMERIC(10, 2)",
            "TEXT[][]",
            "dropped",
        ];
        TYPES.choose(rng).unwrap().to_string()
    }

    fn random_type_statement(rng: &mut ChaCha8Rng) -> String {
        let name = ["p", "Point", "\"quoted name\""].choose(rng).unwrap();
        match rng.random_range(0..6) {
            0 => format!(
                "ALTER TYPE {name} ADD FIELD {}{} {}",
                if rng.random_bool(0.3) {
                    "IF NOT EXISTS "
                } else {
                    ""
                },
                random_name(rng),
                random_type_name(rng)
            ),
            1 => format!(
                "ALTER TYPE {name} DROP FIELD {}{}",
                if rng.random_bool(0.3) {
                    "IF EXISTS "
                } else {
                    ""
                },
                random_name(rng)
            ),
            2 => format!(
                "ALTER TYPE {name} RENAME FIELD {} TO {}",
                random_name(rng),
                random_name(rng)
            ),
            3 => format!(
                "ALTER TYPE {name} ALTER FIELD {} TYPE {}",
                random_name(rng),
                random_type_name(rng)
            ),
            4 => format!(
                "ALTER TYPE {name} ADD VARIANT {} {}",
                random_name(rng),
                random_type_name(rng)
            ),
            _ => {
                let fields: Vec<String> = (0..rng.random_range(1..6))
                    .map(|_| {
                        if rng.random_bool(0.3) {
                            ["DROPPED", "dropped", "Dropped"]
                                .choose(rng)
                                .unwrap()
                                .to_string()
                        } else {
                            format!("{} {}", random_name(rng), random_type_name(rng))
                        }
                    })
                    .collect();
                format!(
                    "CREATE TYPE {}{name} AS {}({})",
                    if rng.random_bool(0.2) {
                        "IF NOT EXISTS "
                    } else {
                        ""
                    },
                    if rng.random_bool(0.8) {
                        "STRUCT"
                    } else {
                        "UNION"
                    },
                    fields.join(", ")
                )
            }
        }
    }

    /// A statement that the parser reads is written back as a statement
    /// that the parser reads as the same statement, and that is written back
    /// as the same text.
    fn check_round_trip(sql: &str) -> bool {
        let mut parser = Parser::new(sql.as_bytes());
        let Some(Ok(cmd)) = parser.next() else {
            return false;
        };
        if !matches!(
            cmd,
            Cmd::Stmt(Stmt::AlterType { .. }) | Cmd::Stmt(Stmt::CreateType { .. })
        ) {
            return true;
        }
        let written = cmd.to_string();
        let again = match Parser::new(written.as_bytes()).next() {
            Some(Ok(again)) => again,
            other => panic!("{sql} is written as {written}, which does not parse: {other:?}"),
        };
        assert_eq!(again, cmd, "{sql} is written as {written}");
        assert_eq!(again.to_string(), written, "{sql}");
        true
    }

    /// The statements that change a type, and CREATE TYPE with the places
    /// of dropped fields, are read and written back. Random words of these
    /// statements never make the parser crash.
    #[test]
    fn struct_fields_parser_fuzz() {
        let (mut rng, _seed) = helpers::init_fuzz_test("struct_fields_parser_fuzz");
        let iterations = helpers::fuzz_iterations(20_000);
        let mut parsed = 0;
        for _ in 0..iterations {
            let sql = random_type_statement(&mut rng);
            if check_round_trip(&sql) {
                parsed += 1;
            }
        }
        const WORDS: [&str; 44] = [
            "ALTER", "TYPE", "ADD", "DROP", "RENAME", "FIELD", "VARIANT", "VALUE", "IF", "NOT",
            "EXISTS", "TO", "DROPPED", "STRUCT", "UNION", "ENUM", "AS", "CREATE", "(", ")", ",",
            ".", "[", "]", ";", "DEFAULT", "NULL", "FIRST", "AFTER", "BEFORE", "x", "y", "p",
            "'a'", "\"q\"", "1", "-", "=", "INT", "TEXT", "TABLE", "COLUMN", "\"", "'",
        ];
        let mut soup_parsed = 0;
        for _ in 0..iterations {
            // Half of the sequences are a statement with a word removed,
            // doubled, added or moved.
            let statement = random_type_statement(&mut rng);
            let mut words: Vec<&str> = match rng.random_range(0..4) {
                0 => Vec::new(),
                1 => vec![["ALTER", "CREATE"].choose(&mut rng).unwrap(), "TYPE", "p"],
                _ => statement.split(' ').collect(),
            };
            if words.len() > 3 {
                for _ in 0..rng.random_range(1..3) {
                    let at = rng.random_range(0..words.len());
                    match rng.random_range(0..4) {
                        0 => {
                            words.remove(at);
                        }
                        1 => words.insert(at, words[at]),
                        2 => words.insert(at, WORDS.choose(&mut rng).unwrap()),
                        _ => {
                            let other = rng.random_range(0..words.len());
                            words.swap(at, other);
                        }
                    }
                }
            } else {
                for _ in 0..rng.random_range(0..12) {
                    words.push(WORDS.choose(&mut rng).unwrap());
                }
            }
            let sql = words.join(if rng.random_bool(0.9) { " " } else { "" });
            if check_round_trip(&sql) {
                soup_parsed += 1;
            }
            // The bytes of a statement that is cut are no statement of
            // their own, and they are read without a crash too.
            // The parser takes its bytes as UTF-8 and does not check them,
            // so the cut is at the start of a character.
            let mut cut = rng.random_range(0..=sql.len());
            while !sql.is_char_boundary(cut) {
                cut -= 1;
            }
            let mut parser = Parser::new(&sql.as_bytes()[..cut]);
            for _ in 0..4 {
                if !matches!(parser.next(), Some(Ok(_))) {
                    break;
                }
            }
        }
        println!(
            "struct_fields_parser_fuzz: {parsed} of {iterations} statements and {soup_parsed} of \
             {iterations} sequences of words parsed and were written back"
        );
    }

    /// The write-ahead log of a database that changed its types is cut at
    /// each frame and inside frames. The database that is opened from the
    /// file and the cut log has the types of one of the commits: the last
    /// one whose frames are all in the log.
    #[test]
    fn struct_fields_crash_fuzz() {
        let (mut rng, _seed) = helpers::init_fuzz_test("struct_fields_crash_fuzz");
        let scenarios = helpers::fuzz_iterations(3);
        let mut opened = 0;
        for _ in 0..scenarios {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("crash.db");
            let wal = dir.path().join("crash.db-wal");
            let db = open(path.to_str().unwrap());
            let conn = connect(&db);
            for sql in [
                "CREATE TYPE s AS STRUCT(k INT, a TEXT)",
                "CREATE TABLE t(id INTEGER PRIMARY KEY, c s) STRICT",
                "CREATE INDEX t_k ON t(struct_extract(c, 'k'))",
                "INSERT INTO t VALUES (1, struct_pack(1, 'one')), (2, struct_pack(2, 'two'))",
                "PRAGMA wal_checkpoint(TRUNCATE)",
            ] {
                must_query(&conn, sql);
            }
            let type_sql = "SELECT sql FROM __turso_internal_types WHERE name = 's'";
            let rows_sql = "SELECT id, hex(c), struct_extract(c, 'k') FROM t ORDER BY id";
            // The state after each commit: the length of the log, the type
            // and the rows.
            let mut states = vec![(
                0u64,
                must_query(&conn, type_sql),
                must_query(&conn, rows_sql),
            )];
            let mut names: Vec<String> = vec!["a".to_string()];
            let mut next = 0;
            for commit in 0..rng.random_range(4..9) {
                let changes = rng.random_range(1..4);
                if changes > 1 {
                    must_query(&conn, "BEGIN");
                }
                for _ in 0..changes {
                    next += 1;
                    let sql = match rng.random_range(0..4) {
                        0 if names.len() > 1 => {
                            let name = names.remove(rng.random_range(0..names.len()));
                            format!("ALTER TYPE s DROP FIELD {name}")
                        }
                        1 if !names.is_empty() => {
                            let at = rng.random_range(0..names.len());
                            let to = format!("r{next}");
                            let sql = format!("ALTER TYPE s RENAME FIELD {} TO {to}", names[at]);
                            names[at] = to;
                            sql
                        }
                        2 => format!(
                            "INSERT INTO t VALUES ({}, struct_pack({next}))",
                            100 * (commit + 1) + next
                        ),
                        _ => {
                            let name = format!("f{next}");
                            names.push(name.clone());
                            format!("ALTER TYPE s ADD FIELD {name} INT")
                        }
                    };
                    must_query(&conn, &sql);
                }
                if changes > 1 {
                    must_query(&conn, "COMMIT");
                }
                states.push((
                    std::fs::metadata(&wal).unwrap().len(),
                    must_query(&conn, type_sql),
                    must_query(&conn, rows_sql),
                ));
            }
            let file = std::fs::read(&path).unwrap();
            let log = std::fs::read(&wal).unwrap();
            let page_size = u32::from_be_bytes(log[8..12].try_into().unwrap()) as usize;
            let frame = page_size + 24;
            let mut cuts: Vec<usize> = (0..=(log.len() - 32) / frame)
                .map(|frames| 32 + frames * frame)
                .collect();
            for _ in 0..12 {
                cuts.push(rng.random_range(0..=log.len()));
            }
            for cut in cuts {
                let copy = TempDir::new().unwrap();
                let copy_path = copy.path().join("crash.db");
                std::fs::write(&copy_path, &file).unwrap();
                std::fs::write(copy.path().join("crash.db-wal"), &log[..cut]).unwrap();
                let copy_db = open(copy_path.to_str().unwrap());
                let copy_conn = connect(&copy_db);
                let (_, expected_type, expected_rows) = states
                    .iter()
                    .rev()
                    .find(|(len, _, _)| *len as usize <= cut)
                    .unwrap();
                assert_eq!(
                    &must_query(&copy_conn, type_sql),
                    expected_type,
                    "the log of {} bytes cut at {cut}",
                    log.len()
                );
                assert_eq!(
                    &must_query(&copy_conn, rows_sql),
                    expected_rows,
                    "cut at {cut}"
                );
                assert_eq!(
                    must_query(&copy_conn, "PRAGMA integrity_check"),
                    [[Val::Text("ok".to_string())]]
                );
                // The database takes a change after it was opened.
                must_query(&copy_conn, "ALTER TYPE s ADD FIELD after_the_cut INT");
                assert_eq!(
                    must_query(
                        &copy_conn,
                        "SELECT count(*) FROM t WHERE struct_extract(c, 'after_the_cut') IS NULL"
                    ),
                    [[Val::Int(expected_rows.len() as i64)]]
                );
                opened += 1;
            }
        }
        println!("struct_fields_crash_fuzz: {opened} cut logs opened in {scenarios} scenarios");
    }
}
