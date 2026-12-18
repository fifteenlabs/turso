# The Fifteen dialect

`turso_fifteen::FifteenDialect` is the SQLite dialect with custom types. The
SQLite frontend of Turso had custom types until December 2026, when upstream
removed them from it (pull request 13081). The databases of the Fifteen
application use them, so this fork keeps them in a dialect of its own.

The dialect is the SQLite dialect in everything that this document does not
name: it uses the SQLite parser, the SQLite functions and the SQLite typing
rules.

## How a database gets the dialect

`sdk-kit` opens a database with this dialect when the flag for custom types
is on, and with the SQLite dialect when it is off. Each binding that is
built on `sdk-kit` gets it in this way. With the Rust SDK:

```rust
let db = turso::Builder::new_local("app.db")
    .experimental_custom_types(true)
    .build()
    .await?;
```

Without the flag, the SQLite dialect refuses each statement of custom
types, and it refuses to open a database that has custom types.

The sync engine opens its databases in another place (`sync/sdk-kit`), which
does not select this dialect.

## What the dialect adds to SQLite mode

The dialect turns on the custom types of the engine:

- `CREATE TYPE name AS STRUCT(field type, ...)`, with `struct_pack()`,
  `struct_extract()` and `column.field`.
- `CREATE TYPE name AS UNION(variant type, ...)`, with `union_value()`,
  `union_tag()`, `union_extract()` and `column.variant`.
- `CREATE TYPE name AS ENUM ('label', ...)`, with `ALTER TYPE name ADD VALUE`
  and `ALTER TYPE name RENAME VALUE`. A value of an enum type reads back as
  the integer id of its label.
- `CREATE DOMAIN`, `DROP TYPE` and `DROP DOMAIN`.
- Array types (`integer[]`), `ARRAY[...]` and the array functions.
- `ALTER TYPE name ADD VARIANT`, which this fork adds. See the next section.

It also registers the built-in types that the SQLite frontend had, for the
columns of STRICT tables:

| Type | Stored as | What it checks or changes |
|------|-----------|---------------------------|
| `boolean`, `bool` | integer 0 or 1 | accepts 0, 1 and the texts `true`, `t`, `yes`, `on`, `1`, `false`, `f`, `no`, `off`, `0` |
| `smallint`, `int2` | integer | range of 16 bits |
| `bigint`, `int8` | integer | |
| `varchar`, `varchar(n)` | text | at most `n` characters |
| `bytea` | blob | |
| `date` | text `YYYY-MM-DD` | reads the input forms of PostgreSQL |
| `time` | text `HH:MM:SS` | reads the input forms of PostgreSQL |
| `timestamp` | text `YYYY-MM-DD HH:MM:SS` | reads the input forms of PostgreSQL |
| `timestamptz` | text in UTC | changes the input to UTC |
| `uuid` | blob of 16 bytes | checks the text form |
| `json` | text | checks that the text is JSON |
| `jsonb` | blob | changes JSON text to the binary form |
| `inet` | text | checks the address |

## ALTER TYPE ... ADD VARIANT

```sql
ALTER TYPE name ADD VARIANT [IF NOT EXISTS] variant type;
```

The statement adds one variant to a union type. The new variant comes after
the variants that the type has.

```sql
CREATE TYPE telegram_id AS STRUCT(chat_id BIGINT, username TEXT);
CREATE TYPE social_id AS UNION(telegram telegram_id, slack TEXT);
CREATE TABLE contacts(id INTEGER PRIMARY KEY, social social_id) STRICT;
INSERT INTO contacts VALUES (1, union_value('slack', 'U1'));

CREATE TYPE google_contact_id AS STRUCT(account TEXT, resource TEXT);
ALTER TYPE social_id ADD VARIANT google_contact google_contact_id;
INSERT INTO contacts VALUES
    (2, union_value('google_contact', struct_pack('me@example.com', 'people/c1')));
```

### No table is written again

A value of a union type starts with one byte, the position of its variant in
the type. The new variant takes the next position, so each value that is
stored keeps its meaning. The statement writes the row of the type in the
table of types (`__turso_internal_types`) and the schema cookie. It reads
and writes no page of a table that uses the type or of an index of such a
table, so its time does not depend on the number of rows.

The row of the type holds the statement of the type, written again with the
new variant. It then reads `AS UNION (...)`, with a space, where `CREATE
TYPE` stores `AS UNION(...)`. The names and the types in it are the same.

This is also why a variant can only be added after the others. There is no
statement that removes a variant, renames one, changes the type of one or
puts one before another. Each of them would change the meaning of stored
values.

### What the statement refuses

| Statement | Error |
|-----------|-------|
| the type does not exist | `no such type: name` |
| the type is built in | `cannot alter built-in type: name` |
| the type is a struct, an enum or a domain | `cannot add a variant to type name: it is a struct, not a union` |
| the type has a variant of this name | `variant v of type name already exists` |
| the name of the variant is a keyword or needs quotes | `cannot add variant "v" to type name: the name is a keyword or needs quotes, and the variant would have the quotes in its name` |
| the type has 256 variants | `UNION type cannot have more than 256 variants: type name has 256` |
| the type of the variant does not exist | `unknown datatype for variant v of type name: "t"` |
| the type of the variant has a size, as `VARCHAR(10)` | `the type of variant v cannot have parameters` |
| the type of the variant is an array | `the type of variant v cannot be an array` |
| the type of the variant holds the union type itself | `the type of variant v cannot hold a value of type name itself` |

The names of variants are compared without their case and without their
quotes. With `IF NOT EXISTS`, the statement does nothing when the type has a
variant of this name, also when that variant has another type. The other
errors stay errors.

### The name of a variant

The engine names a variant as its name is written in the stored statement
of the type, and it stores a keyword and each name with other characters
than ASCII letters, digits and `_` with quotes. So `CREATE TYPE u AS
UNION(key INT)` makes a variant with the name `"key"`: `union_tag()` returns
`"key"` with the quotes, and `union_value('key', ...)` does not find the
variant, only `union_value('"key"', ...)` does. Many usual words are
keywords: `key`, `first`, `last`, `action`, `row`, `match`, `view`,
`filter`, `range`, `window`, `query`, `plan`, `database`, `column`, `left`,
`right`, `full`, `offset`, `replace`, `like`.

A variant cannot be renamed or dropped, so `ADD VARIANT` refuses such a
name, and the empty name. `CREATE TYPE` still accepts them, and the variants
that it made keep their names. A name that needs no quotes can be written
with them: `ADD VARIANT "email" TEXT` adds the variant `email`.

The name of the type can be written with quotes and in another case
(`ALTER TYPE "Social_ID" ...`). There is one exception, which `DROP TYPE`
has too: `CREATE TYPE "my type"` stores the name with a second pair of
quotes, so this type has the quotes in its name and is found only as
`"""my type"""`.

`CREATE TYPE ... AS UNION` checks only the number of variants. It accepts
two variants of one name and a type that does not exist or that holds the
union itself, and it drops a size and an array without an error. `ADD
VARIANT` is stricter, because a variant cannot be taken away again.

The type of a variant is one of the types of a STRICT table (`INTEGER`,
`INT`, `REAL`, `TEXT`, `BLOB`, `ANY`), a built-in type of the dialect, or a
type that `CREATE TYPE` or `CREATE DOMAIN` made. As in `CREATE TYPE`, the
value of a variant is not checked against the type of the variant when it is
written.

### Transactions

The statement is a part of the transaction in which it runs. In the same
transaction, a row of the new variant can be written after it. `ROLLBACK`,
and `ROLLBACK TO` a savepoint, give the type that was there before: the row
of the type and the type that the connection has in memory both go back.
Other connections see the new variant when the transaction is committed.

### Statements that were prepared before

A prepared statement has the names of the variants from the time when it
was compiled. The statement changes the schema cookie, so each prepared
statement, on each connection and in each process, is compiled again when it
next starts. A statement cache needs no care.

A process that has the database open with the multi-process WAL has its
own copy of the schema. When another process adds a variant, a statement
of the first process that names the new variant (`union_value('v', ...)`,
`column.v`, `union_extract(column, 'v')`) does not compile against that
copy. The connection then reads the schema again and compiles the statement
again, as it does for a table that another process made. This is done
outside a transaction only. In a transaction that has read or written, the
statement fails with `unknown variant` or `no such variant` until the
transaction ends, as a statement that names a new table fails there.

One case is left. A statement that has returned some of its rows cannot be
compiled again. When the connection that runs it adds a variant and writes a
row of it, and the statement then comes to this row, `union_tag()` in it
fails with `union value has variant number N, but the statement knows only M
variants of the type`. It does not return a wrong name. Finish or reset the
statements of a connection before the connection adds a variant. A statement
of another connection does not have this case: it reads the rows of the time
when it started.

The same error comes for each value whose first byte is not the position of
a variant of the type, however the value came there. The engine does not
check the bytes of a union value when it stores them. A value that is bound
as bytes, as diesel binds a union, can be made for a type with more
variants, and `UPDATE t1 SET c = (SELECT c FROM t2)` stores a value of
another union type. Such a value is stored, and the error comes when an
index or a query asks for its `union_tag()`. Add the variant before a
program writes it.

### What uses the type

Everything that uses the type takes the new variant, with no statement of
its own: each table that has a column of the type; a struct and a union that
hold the type; a domain over it; an array of it; indexes, generated columns,
views and triggers whose expressions use `union_tag()` or `union_extract()`.

A `CHECK` constraint that names the variants, as
`CHECK (union_tag(social) IN ('telegram', 'slack'))`, is an expression of
the table. It is not changed, and it refuses the new variant until the table
is changed.

### Attached databases

A connection has the types of its main database, and no others. This was so
before `ADD VARIANT`, and the statement does not change it:

- The statement changes the table of types of the main database. The name
  of the type has no database before it (`ALTER TYPE aux.t` is a syntax
  error), and the file of an attached database is not written.
- A table of an attached database whose column names a type is read and
  written with the type of this name in the main database. After `ADD
  VARIANT` it takes rows of the new variant, as a table of the temporary
  database does.
- The table of types that the attached file has itself is not read. When
  the attached file has a union type of the same name with other variants,
  its rows are read with the variants of the main database: a wrong variant
  comes back, with no error.
- An attached file that got rows of a new variant has no record of the
  variant. When this file is opened alone, its own types apply: without a
  type of this name, `union_tag()` of the column is NULL, and with an older
  type of this name it fails for the new rows.

Keep a union type and the tables that use it in one database file.

### Journal modes and frontends

The statement works in WAL mode, with the multi-process WAL and with MVCC
(`BEGIN CONCURRENT` included).

The PostgreSQL frontend has its own parser, which does not know the
statement: it is a syntax error there. PostgreSQL has no union types.
`ALTER TYPE ... ADD VALUE` for an enum type is not changed.

## Known differences from the old SQLite frontend

These are the differences from the fork before upstream removed custom types
(tag `fifteen-pre-2026-12-18`):

- `ORDER BY` a column of a union or struct type fails with `type has no
  order`. `GROUP BY`, `DISTINCT`, `=`, `IN`, joins, `PRIMARY KEY` and `UNIQUE`
  on such a column work as before.
- A column of the type `uuid` or `jsonb` reads back as the stored blob. The
  old frontend changed it back to text. Use `uuid_str()` and `json()`.
- For an array column that is NULL, `column || 5` gives `{5}`.
- `varchar` without a size is accepted.
- `EXPLAIN QUERY PLAN` writes `USE TEMP B-TREE FOR ORDER BY` in some places
  where it wrote `USE SORTER FOR ORDER BY`.

## What is not restored

- The type `numeric` / `decimal`.
- `CREATE TYPE name BASE ... ENCODE ... DECODE ...`.
- Operators of the date types, as `date + integer` and `date - date`.
- The types `cidr` and `macaddr`.

## What the engine does not do with unions

These are limits of the union types of the engine. They were there before
upstream removed custom types, and `ADD VARIANT` does not change them.

- `union_value()` works only where its target is a column of a union type:
  in a single row of `VALUES` and in `UPDATE ... SET`. It does not work in a
  `VALUES` with more than one row, in `INSERT ... SELECT`, for a column of a
  domain over a union, or in `struct_pack()`.
- `union_tag()` and `union_extract()` resolve the variants of a column. For
  a union that is taken out of another union or out of a struct, as
  `union_tag(outer.inner)`, `union_tag()` returns NULL.
- `CREATE INDEX` on a column of a union type is refused. Index
  `union_tag(column)` or `union_extract(column, 'variant')`.
- A variant whose name needs quotes keeps them in its name:
  `union_value('"my variant"', ...)`.
- A type whose name needs quotes cannot be the type of a column or of a new
  variant.
