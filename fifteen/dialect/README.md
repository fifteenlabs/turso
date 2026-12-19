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
- `ALTER TYPE name ADD FIELD`, `DROP FIELD`, `RENAME FIELD` and `ALTER
  FIELD ... TYPE` for a struct type, and `struct_set()`, which this fork
  adds. See "Changing the fields of a struct type".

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

## Changing the fields of a struct type

```sql
ALTER TYPE name ADD FIELD [IF NOT EXISTS] field type;
ALTER TYPE name DROP FIELD [IF EXISTS] field;
ALTER TYPE name RENAME FIELD field TO new_name;
ALTER TYPE name ALTER FIELD field TYPE type;

struct_set(value, 'field', new_value)
```

```sql
CREATE TYPE telegram_id AS STRUCT(chat_id BIGINT, username TEXT, photo_id TEXT);
CREATE TABLE contacts(id INTEGER PRIMARY KEY, tg telegram_id) STRICT;
INSERT INTO contacts VALUES (1, struct_pack(7, 'alice', 'p1'));

ALTER TYPE telegram_id ADD FIELD access_hash BIGINT;
UPDATE contacts SET tg = struct_set(tg, 'access_hash', 42) WHERE id = 1;
ALTER TYPE telegram_id RENAME FIELD username TO handle;
ALTER TYPE telegram_id DROP FIELD photo_id;
SELECT tg.chat_id, tg.handle, tg.access_hash FROM contacts;   -- 7|alice|42
```

### No table is written again

A value of a struct type is a record, as a row of a table is: a header with
the kind and the size of each value, and then the values. An expression
reads a field by the position that the field has in the type, and a
position that a stored value does not have reads NULL.

So each of the four statements writes the row of the type in the table of
types and the schema cookie, and no page of a table or of an index:

- `ADD FIELD` puts the field after the last position. Each value that was
  stored before reads NULL for it. There is no `FIRST`, `BEFORE` or `AFTER`,
  no `DEFAULT` and no `NOT NULL`: the stored values have no such field, and
  they are not written again.
- `DROP FIELD` leaves the position of the field in the type. The stored
  statement of the type has `DROPPED` there, with no name and no type:
  `CREATE TYPE telegram_id AS STRUCT (chat_id BIGINT, handle TEXT, DROPPED,
  access_hash BIGINT)`. No name reads the position. A field that is added
  later takes a new position, also when it has the name of the dropped
  field, so it never reads the bytes of the dropped field.
- `RENAME FIELD` keeps the position.
- `ALTER FIELD ... TYPE` changes the name of the type only. See below.

On the shape of the application (a union of 19 struct types in 24 tables
with indexes on fields of the variants, 4864 rows in one of them), each
statement took about 1 ms, wrote 3 pages to the write-ahead log, and changed
pages 1 to 3 of the 199 pages of the file. The size of the file did not
change. The test `a_struct_in_a_union_changes_its_fields_without_a_rewrite`
measures this, and `STRUCT_FIELDS_ROWS` gives it more rows.

### The place of a dropped field

A dropped field costs space in two ways.

- A value that is written after the drop has NULL at the position: one byte
  in the header of the value, and no byte of data.
- A value that was stored before the drop keeps the bytes of the field.
  Nothing reads them, and `struct_set()` copies them as they are.

To take the bytes back, set the field to NULL before it is dropped, and run
`VACUUM` when the space is to go back to the file system:

```sql
UPDATE contacts SET tg = struct_set(tg, 'photo_id', NULL);
ALTER TYPE telegram_id DROP FIELD photo_id;
```

The position itself stays for the life of the type. Only a new type and a
copy of the tables, as a migration did before these statements, takes it
away.

`CREATE TYPE` takes `DROPPED` in the field list of a struct type, so that a
new database can get a type with the positions that an old database has. A
field can have the name `dropped`: a field has a type after its name. A
struct type must have one field that is not dropped, and a union type takes
no `DROPPED`.

A build of the engine without these statements does not open a database
that has a dropped field. It fails when it reads the schema, with
`malformed database schema - invalid type sql: CREATE TYPE ... (..., DROPPED)`,
and reads and writes nothing. A database that only got fields with `ADD
FIELD`, or had fields renamed, opens with such a build: it sees the new
fields as usual fields.

### How a statement writes a value of a type that has a dropped field

`struct_pack()` puts its values at the positions 0, 1, 2 and so on, and it
does not know the type. A statement that writes each field of `(chat_id,
DROPPED, access_hash)` gives a value for each position, with NULL at the
position of the dropped field:

```sql
INSERT INTO contacts VALUES (2, struct_pack(8, 'bob', NULL, 43));
```

Where the statement writes `struct_pack()` to a column of a struct or union
type, the statement is checked when it is compiled:

| The statement has | Result |
|-------------------|--------|
| more values than the type has positions | `struct_pack() has 5 values, and type t has 4 positions (1 of them of a dropped field)` |
| a value other than the word NULL at the position of a dropped field | `value 3 of struct_pack() is at the position of a dropped field of type t: write NULL there, so that each value after it is at the position of its field` |
| fewer values than positions | accepted: the fields that have no value read NULL |

More values than positions were never right: a later `ADD FIELD` would read
the extra value as the value of the new field. Fewer values stay accepted,
because that is what each statement has that was written before an `ADD
FIELD`. The check finds a writer that was not changed after a `DROP FIELD`:
its statement has a value at the position of the dropped field, so it fails
when it is compiled, also when it was prepared before the drop.

The check reads `struct_pack()` where it is the value of the column, a
field of such a value, the value of `union_value()`, the new value of
`struct_set()`, a branch of `CASE`, `coalesce()`, `ifnull()` or `iif()`,
and the first argument of `nullif()`. NULL in parentheses is NULL. The
DEFAULT of a column is checked as a written value, in each statement that
takes it. The check does not see:

- a value that is bound as bytes, as diesel binds a struct or a union;
- a row of a `VALUES` clause that has more than one row, and `INSERT ...
  SELECT`;
- a value for an array column.

The engine stores such a value as it is, and does not check its length or
the kinds of its values against the type. A program that makes the bytes
itself must write NULL at the position of each dropped field.

A trigger and a DEFAULT are statements that the schema stores, and nobody
compiles them again by hand. One whose `struct_pack()` has a value at the
position of a field would fail each time it runs after the field is
dropped, and the table of the trigger would take no write. So `DROP FIELD`
runs the same check on them against the type as it will be, and is refused
when one fails: `cannot drop field x of type point: trigger tr writes a
struct_pack() that has a value at the position of the field, ...`. Write
NULL at the position in the trigger or the DEFAULT first, or use
`struct_set()` there.

In a trigger the check reads these, for each table that the trigger writes,
in the database of the trigger, the main database and each attached one:

- an `INSERT` with one row of `VALUES`, with or without a list of columns.
  The list can name the rowid (`rowid`, `_rowid_`, `oid`);
- the `SET` of an `UPDATE`, also `SET (a, b) = (..., ...)`;
- the `SET` of `ON CONFLICT DO UPDATE`.

In each of them it reads `struct_pack()` in the places that are named above
(the value itself, `union_value()`, `struct_set()`, `CASE`, `coalesce()`,
`ifnull()`, `iif()`, `nullif()`, parentheses). It does not see, in a trigger
or in a DEFAULT:

- `INSERT ... SELECT`, also `INSERT INTO t(p) SELECT struct_pack(...)`;
- a `VALUES` clause with more than one row;
- a scalar subquery, as `VALUES ((SELECT struct_pack(...)))`;
- `struct_pack()` in `CAST`, under a unary operator or as the argument of
  another function;
- a value for an array column, as `ARRAY[struct_pack(...)]`;
- a view. A view writes nothing, and `INSTEAD OF` triggers are not
  supported.

A trigger that writes in one of these ways is not refused. The engine
stores its value as it is, with the bytes at the position of the dropped
field.

`struct_set(value, 'field', new_value)` names the field, so it needs no
care for positions. It gives a copy of `value` with `new_value` at the
position of the field. The other values keep their bytes, the ones of
dropped fields too. A value that is too short to have the field gets NULL
at each position before it. For a `value` that is NULL the result is NULL.
`value` is a column of a struct type, or `union_extract()`,
`struct_extract()`, `column.field` or `struct_set()` that gives a struct:

```sql
-- a struct that is a field of a struct
UPDATE t SET o = struct_set(o, 'inner', struct_set(o.inner, 'x', 1));
-- a struct that is a variant of a union
UPDATE contacts SET social = union_value('telegram',
    struct_set(union_extract(social, 'telegram'), 'access_hash', 42))
WHERE union_tag(social) = 'telegram';
```

`value` can be in parentheses, and a column can have its table before it.
`struct_set(struct_pack(...), ...)` fails: `struct_pack()` alone has no
type. Bytes that are not a record give the error `struct_set(): the value
is not a stored value of a struct type: ...`; `column.field` and
`struct_extract()` report such bytes as `Corrupt database: ...`, though the
file is sound.

### A key that compares whole values

The engine compares two values of a struct or union type by their bytes.
After `ADD FIELD`, the value `(7, 'alice')` that was stored before has two
values in its record, and the same value that is written with
`struct_pack(7, 'alice', NULL)` has three. After `DROP FIELD`, the old value
still has the bytes of the dropped field. A key would take both forms as two
keys: a `UNIQUE` column would hold the value twice, and a look-up with a
value of the new form would not find the row of the old form.

So `ADD FIELD` and `DROP FIELD` are refused when a key compares whole values
of the type, or of a type that holds it as a field, as a variant or as the
base of a domain:

- a `PRIMARY KEY` or `UNIQUE` column of such a type;
- a column of a `FOREIGN KEY`, in the child table or in the parent table,
  also when the column on the other side is a `BLOB`: the key compares the
  bytes of the child value with the bytes of the parent key, and a child row
  that is written again after the change would not find its parent row;
- an index whose key gives or uses such a value, as
  `union_extract(social, 'telegram')`, `struct_extract(o, 'inner')` or
  `hex(tg)`, and a partial index whose `WHERE` uses one;
- a key or a `WHERE` of an index that names a column of arrays of such a
  type, in any way but `IS NULL` and `IS NOT NULL`: `tgs[1]`,
  `array_length(tgs)`, `hex(tgs)`. No expression takes a field out of an
  element without the bytes of the element;
- a key or a `WHERE` of an index that names a generated column whose
  expression uses such a value, as `g TEXT AS (hex(tg))`, also through a
  second generated column.

The error names the key: `cannot add a field to type telegram_id: key column
tg of table k compares whole values of the type, ...`.

A column in such an expression can have its table and its database before
it (`k.tg`, `main.k.tg`), in quotes or not. The check reads each expression
as the schema binds it when it loads the table, so a name that can be read
in two ways, as `k.k` in a table `k` with a column `k`, is what a statement
that runs the expression reads there. `hex(tg) IS NULL` is a test of `tg`
for NULL and refuses nothing.

**What the check reads.** It reads the schema that the connection which
runs the statement has: the main database, the temporary database of this
connection, and the databases that this connection has attached at this
time. It does not read:

- the temporary database of another connection or of another process;
- a database file that uses the types of this main database and is not
  attached when the statement runs.

A key there is not seen, so the statement is not refused, and that key
then holds a value in both forms: its `UNIQUE` takes `(7, 'alice')` twice.
The same holds for a trigger, a view or an index there that names a
dropped or renamed field: it fails when it next runs. Before `ADD FIELD`
or `DROP FIELD` on a type, make sure that no other connection has a
temporary table with a key on it, and attach each database that uses it.

**A key that is made after the change.** The check runs when the type
changes, not when a key is made. After `ADD FIELD` or `DROP FIELD` a table
can have rows of both forms, and `CREATE UNIQUE INDEX ... (hex(tg))`, a
`UNIQUE` column of a new table that is filled with `INSERT ... SELECT`, and
each other new key on whole values then take one value twice. The engine
cannot know this without reading each row. Write the rows again before the
key is made, so that each has the new form:

```sql
-- after ADD FIELD access_hash: each row gets a value at each position
UPDATE contacts SET tg = struct_set(tg, 'access_hash', tg.access_hash);
-- after DROP FIELD: write the fields that are left, with NULL at the
-- position of each dropped field
UPDATE contacts SET tg = struct_pack(tg.chat_id, tg.username, NULL, tg.access_hash);
```

Or make the key on the fields and not on the value, which is right for
each form.

A key that takes a field out of the value is not such a key, because a
field reads the same from each form: `struct_extract(tg, 'chat_id')`,
`union_tag(social)`, `struct_extract(union_extract(social, 'telegram'),
'chat_id')`, and `tg IS NULL`. These are the keys to use for a struct.

`RENAME FIELD` and `ALTER FIELD ... TYPE` change no bytes and are not
refused for a key.

The same care is needed outside a key: `WHERE tg = struct_pack(7, 'alice')`
compares bytes too, so after `ADD FIELD` or `DROP FIELD` compare fields and
not whole values. `GROUP BY` and `DISTINCT` on a column of the type see the
two forms as two values.

### A stored expression that names the field

An index, a CHECK constraint, a generated column, a view and a trigger
store their expressions as text. One that names the field does not compile
after the field has another name or none, and the table of an index or of a
CHECK then takes no write. So `DROP FIELD` and `RENAME FIELD` are refused
when a stored expression names the field: `cannot rename field chat_id of
type telegram_id: index contacts_chat depends on it`. Drop the index, the
view or the trigger first and make it again after the change.

- The keys and the `WHERE` of an index, a CHECK constraint and the
  expression of a generated column are checked as the schema binds them,
  with the types of their parts. A field of the same name of another struct
  or union type is not the field, and it refuses nothing. A column can have
  its table and its database before it, as
  `struct_extract(main.k.tg, 'chat_id')` and `k.tg.chat_id`. A value whose
  type the check does not know, as `coalesce(a, b)`, can be a value of the
  type, so `struct_extract(coalesce(a, b), 'chat_id')` refuses the change.
- A column default, the body of a view, of a trigger and of a policy, and
  the CHECK of a domain, are checked by the name of the field only. A
  default names no column, so the name is all that it has. The others read
  several tables under other names, which only the binder resolves. They
  refuse the change of each field of this name, of any struct type, also
  where `table.column` is written with the name. In a run of the fuzz test,
  1 895 of 138 044 changes of a type were refused for this reason alone.

### ALTER FIELD ... TYPE

The engine does not change a value to the type of its field, when it stores
the value or when it reads it: the type of a field is a name. So the
statement only gives the field a type that stores the same kind of value:
`INT`, `INTEGER` and a type or domain over an integer are one kind, and so
are the ones over `REAL`, over `TEXT`, over `BLOB` and over `ANY`. The new
type is one of these five kinds by its own name, as `INTEGER` for `INT`. An
enum and a domain are refused as the new type: the stored values were not
checked against the labels of the enum or the CHECK of the domain, and the
statement reads no value. It is for a field that loses a domain or an enum,
and for another name of the same kind.

The statement reads no stored value for a built-in type either. Between two
built-in types of one kind it is accepted, as from `TEXT` to `date`
or `varchar`, and from `INT` to `boolean` or `smallint`, and the stored
values are not checked against the new type: a field of the type `date`
then reads the text that was stored, whatever it is. Check the values with
a query before such a change.

Each other change is refused, with the way to do it:

```sql
ALTER TYPE telegram_id ADD FIELD chat_id_text TEXT;
UPDATE contacts SET tg = struct_set(tg, 'chat_id_text', CAST(tg.chat_id AS TEXT));
ALTER TYPE telegram_id DROP FIELD chat_id;
ALTER TYPE telegram_id RENAME FIELD chat_id_text TO chat_id;
```

A field of a struct or union type, and a change to one, are refused too.

### What the statements refuse

| Statement | Error |
|-----------|-------|
| the type does not exist | `no such type: name` |
| the type is built in | `cannot alter built-in type: name` |
| the type is a union, an enum or a domain | `cannot change a field of type name: it is a union, not a struct` |
| `ADD FIELD`: the type has a field of this name | `field f of type name already exists` |
| `ADD FIELD`, `RENAME FIELD ... TO`: the name is a keyword, needs quotes or is empty | `cannot name a field "f" in type name: the name is a keyword or needs quotes, and the field would have the quotes in its name` |
| `ADD FIELD`, `ALTER FIELD`: the type of the field does not exist | `unknown datatype for field f of type name: "t"` |
| `ADD FIELD`, `ALTER FIELD`: the type has a size or is an array | `the type of field f cannot have parameters`, `... cannot be an array` |
| `ADD FIELD`: the type of the field holds the struct type itself | `the type of field f cannot hold a value of type name itself` |
| `ADD FIELD f type FIRST`, `BEFORE x`, `AFTER x` (a word after the type; alone it is read as the name of a type) | `ADD FIELD puts the new field after the last field of the type: FIRST, BEFORE and AFTER are not supported` |
| `ADD FIELD ... DEFAULT`, `NOT NULL`, a constraint | `a field of a struct type cannot have a DEFAULT: ...` |
| `ADD FIELD`, `DROP FIELD`: a key compares whole values | `cannot add a field to type name: key column c of table t compares whole values of the type, ...` |
| `DROP FIELD`, `RENAME FIELD`, `ALTER FIELD`: no such field | `no such field 'f' in type name` |
| `DROP FIELD`: the last field of the type | `cannot drop field f of type name: it is the only field of the type` |
| `DROP FIELD`, `RENAME FIELD`: a stored expression names the field | `cannot drop field f of type name: index i depends on it` |
| `RENAME FIELD`: the type has a field of the new name | `field f of type name already exists` |
| `DROP FIELD`: a trigger or a DEFAULT writes a `struct_pack()` with a value at the position | `cannot drop field f of type name: trigger tr writes a struct_pack() that has a value at the position of the field, ...` |
| `ALTER FIELD`: the new type stores another kind of value | `cannot change the type of field f of type name from INT to TEXT: ...` |
| `ALTER FIELD`: the new type is an enum or a domain | `cannot change the type of field f of type name from INT to e: e is an enum, and the stored values are not checked against it. ...` |

With `IF NOT EXISTS`, `ADD FIELD` does nothing when the type has a field of
this name. With `IF EXISTS`, `DROP FIELD` does nothing when it has none. The
names of fields are compared without their case and without their quotes.

`CREATE TYPE` stores a field whose name is a keyword with quotes, and such a
field then has the quotes in its name: `struct_extract(c, '"key"')` finds
it, and `c.key` does not. `RENAME FIELD "key" TO k` gives it a usual name.
`DROP FIELD` and `ALTER FIELD` find such a field by its name without the
quotes.

### Transactions, prepared statements, other processes

All of this is as for `ADD VARIANT`. The statements are a part of their
transaction, and `ROLLBACK` and `ROLLBACK TO` give the fields back, in WAL
mode, with the multi-process WAL and with MVCC. Of two `BEGIN CONCURRENT`
transactions that change one type, one commits.

Each statement changes the schema cookie, so each prepared statement is
compiled again when it next starts. A statement that has returned some of
its rows goes on with the positions that it was compiled with, and they are
still right, because no position moves.

A process that has the database open reads the schema again when its
statement names a field that another process added or renamed, or has a
`struct_pack()` with a value for the new field. `DROP FIELD`, `RENAME FIELD`
and `ALTER FIELD` of such a field do so too, and a statement with `IF
EXISTS` or `IF NOT EXISTS` reads the database before it decides that it has
nothing to do. In a transaction that has
read or written, such a statement fails until the transaction ends.

The types are the types of the main database. The statements have no
`database.` before the name of the type, and a table of an attached or of
the temporary database that uses the type gets the change with it.

The PostgreSQL frontend has its own parser, which does not know the
statements.

### What diesel and the application change

- `union/wire.rs` of diesel refuses a record that has not as many values as
  the Rust struct has fields (`DecodeError::FieldCount`). With `ADD FIELD`,
  a stored value is shorter than the type. The decoder must read a field of
  the type `Option<T>` that the record does not have as `None`, and may
  refuse a missing field of another type.
- A Rust struct for a type that has a dropped field needs a mark for the
  position, which the encoder writes as NULL and the decoder skips. The DDL
  that diesel writes for the type then has `DROPPED` at that position, and
  the check of the declared types against the catalog compares it.
- A new field of the Rust struct must be `Option<T>` and come last, and its
  migration is `ALTER TYPE ... ADD FIELD`, not a new type and a copy of the
  tables.
- The migration tool reads the declared types from `CREATE TYPE` only. It
  must apply `ALTER TYPE` to them, or read the types from the catalog after
  the migrations ran.
- Do not make a struct, or a union that holds one, a `PRIMARY KEY` or
  `UNIQUE` column, when the struct can get or lose a field. Index its
  fields.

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
- `ON UPDATE CASCADE` from a parent key of a struct or union type to a child
  column of another struct or union type is refused when the parent key is
  updated: `foreign key of table c cannot cascade an update of p.id to
  column p: the column has type narrow, which does not read each value of
  type social. Give both columns the same type`. The old frontend stored the
  bytes of the new key in the child column, which could not read them when
  its union had no such variant. A child column of the type of the parent
  key, or of `BLOB`, takes the bytes as before. The other actions, and an
  update of another column of the parent row, are not refused.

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
