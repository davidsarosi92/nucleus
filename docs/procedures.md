# Functions, procedures, triggers and schedules

Work the database does by itself: a **function** answers in a query, a
**procedure** is called to do a job, a **trigger** runs when a table is
written.  All three are written in SQL or PL/pgSQL, as in PostgreSQL.
This guide goes from the first function to switching a trigger off; the
examples build on one another, and a test runs every one of them on every
change (`crates/sql/tests/guide.rs`).  The reference is DOCS.md §8.56 and
§8.57.

> **New in 0.5.0.** Functions, procedures, PL/pgSQL and triggers.

Reach for the simpler thing first: a `CHECK`, a `DEFAULT`, a generated
column, a foreign key's `ON DELETE CASCADE` or a view say what they do
where the table is described, and are faster than a trigger that does the
same.

```sql
CREATE TABLE items (
  id int PRIMARY KEY,
  name text NOT NULL,
  price numeric(10, 2) NOT NULL,
  stock int NOT NULL CHECK (stock >= 0),
  changed timestamptz
);
CREATE TABLE sales (id serial PRIMARY KEY, item int REFERENCES items, quantity int);
INSERT INTO items (id, name, price, stock) VALUES
  (1, 'Espresso machine', 249.00, 5), (2, 'Grinder', 89.50, 20), (3, 'Cup', 8.00, 200);
```

## A function

One expression over its arguments, in SQL:

```sql
CREATE FUNCTION with_tax(net numeric, rate numeric DEFAULT 0.27) RETURNS numeric
  LANGUAGE sql IMMUTABLE
  AS $$ SELECT round(net * (1 + rate), 2) $$;

SELECT name, with_tax(price) AS gross, with_tax(price, rate => 0.05) AS reduced
FROM items ORDER BY id;
```

```text
name | gross | reduced
Espresso machine | 316.23 | 261.45
Grinder | 113.67 | 93.98
Cup | 10.16 | 8.40
```

`$$ … $$` is a string in which quotes need no doubling.  Say what the
function may do, for plans depend on it: `IMMUTABLE` depends on its
arguments alone, `STABLE` also reads tables, `VOLATILE` (the default) may
write.

One that returns rows stands in `FROM`:

```sql
CREATE FUNCTION in_stock(at_least int) RETURNS TABLE (item_id int, label text)
  LANGUAGE sql STABLE
  AS $$ SELECT id, name FROM items WHERE stock >= at_least ORDER BY id $$;

SELECT * FROM in_stock(20);
```

```text
item_id | label
2 | Grinder
3 | Cup
```

A column goes before an argument of the same name, so name the arguments
unlike the columns.

## A procedure

Several statements that belong together:

```sql
CREATE PROCEDURE sell(which int, many int) LANGUAGE sql AS $$
  UPDATE items SET stock = stock - many WHERE id = which;
  INSERT INTO sales (item, quantity) VALUES (which, many)
$$;

CALL sell(1, 2);
SELECT stock FROM items WHERE id = 1;
```

```text
stock
3
```

They are done together or not at all.  Here the `CHECK` on `stock`
refuses the first statement, and there is no sale:

```sql fails 23514
CALL sell(1, 100);
```

## PL/pgSQL: deciding, repeating, handling errors

```sql
CREATE FUNCTION reserve(which int, many int) RETURNS text
  LANGUAGE plpgsql AS $$
DECLARE
  have int;
BEGIN
  SELECT stock INTO have FROM items WHERE id = which FOR UPDATE;
  IF NOT FOUND THEN
    RAISE EXCEPTION 'there is no item %', which;
  ELSIF have < many THEN
    RETURN format('only %s left', have);
  END IF;
  CALL sell(which, many);
  RETURN 'reserved';
END $$;

SELECT reserve(2, 5) AS first, reserve(2, 50) AS second;
```

```text
first | second
reserved | only 15 left
```

```sql fails P0001
SELECT reserve(99, 1);
```

A name that is both a variable and a column is an error (`42702`), never
a guess.  A block with `EXCEPTION` takes back what it did and goes on:

```sql
CREATE FUNCTION add_item(new_id int, new_name text, new_price numeric) RETURNS boolean
  LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO items (id, name, price, stock) VALUES (new_id, new_name, new_price, 0);
  RETURN true;
EXCEPTION WHEN unique_violation THEN
  RETURN false;
END $$;

SELECT add_item(4, 'Kettle', 39.00) AS added, add_item(4, 'Kettle', 39.00) AS again;
```

```text
added | again
t | f
```

Catch the errors you expect, by name; `WHEN OTHERS` also hides those you
do not.

A long job commits as it goes, so that it neither holds everything to its
end nor loses it: `COMMIT` is allowed in a procedure called outside a
transaction block.

```sql
CREATE PROCEDURE raise_prices(percent numeric) LANGUAGE plpgsql AS $$
DECLARE
  item record;
BEGIN
  FOR item IN SELECT id FROM items ORDER BY id LOOP
    UPDATE items SET price = round(price * (1 + percent / 100), 2) WHERE id = item.id;
    COMMIT;
  END LOOP;
END $$;

CALL raise_prices(10);
SELECT price FROM items ORDER BY id;
```

```text
price
273.90
98.45
8.80
42.90
```

Once, without a name, `DO $$ … $$` runs a block.  For a statement made as
it runs, `EXECUTE format('… %I …', table_name) USING value`: `%I` quotes a
name, `USING` passes a value — never join values into the text.

## Triggers

A trigger's function takes no arguments, `RETURNS trigger`, and finds the
row in `NEW` and `OLD`.

**Before a row is written**, it may change it, and must return it.  Every
change stamped:

```sql
CREATE FUNCTION stamped() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  NEW.changed := now();
  RETURN NEW;
END $$;
CREATE TRIGGER stamp BEFORE INSERT OR UPDATE ON items
  FOR EACH ROW EXECUTE FUNCTION stamped();

UPDATE items SET stock = 100 WHERE id = 3;
SELECT id, changed IS NOT NULL AS stamped FROM items ORDER BY id;
```

```text
id | stamped
1 | f
2 | f
3 | t
4 | f
```

`RETURN NULL` leaves the row out: no error, and it is not written.  On a
`DELETE` there is no `NEW`: return `OLD`.

**After a row is written**, it sees all the statement did.  A journal,
only of prices that changed — the condition in `WHEN`, where it costs no
call:

```sql
CREATE TABLE price_journal (item int, was numeric, now numeric, by text);
CREATE FUNCTION price_noted() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO price_journal VALUES (NEW.id, OLD.price, NEW.price, current_user);
  RETURN NULL;
END $$;
CREATE TRIGGER price_note AFTER UPDATE OF price ON items
  FOR EACH ROW WHEN (OLD.price IS DISTINCT FROM NEW.price)
  EXECUTE FUNCTION price_noted();

UPDATE items SET price = 9.50 WHERE id = 3;
UPDATE items SET price = price;
SELECT item, was, now FROM price_journal;
```

```text
item | was | now
3 | 8.80 | 9.50
```

**Once a statement**, with all its rows as a table — the one to choose
where many rows are written at once:

```sql
CREATE TABLE sold (item int PRIMARY KEY, quantity bigint);
CREATE FUNCTION summed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO sold SELECT item, sum(quantity) FROM fresh GROUP BY item
    ON CONFLICT (item) DO UPDATE SET quantity = sold.quantity + excluded.quantity;
  RETURN NULL;
END $$;
CREATE TRIGGER sums AFTER INSERT ON sales
  REFERENCING NEW TABLE AS fresh
  FOR EACH STATEMENT EXECUTE FUNCTION summed();

INSERT INTO sales (item, quantity) VALUES (3, 10), (3, 5), (2, 1);
SELECT * FROM sold ORDER BY item;
```

```text
item | quantity
2 | 1
3 | 15
```

**At the commit**, for a rule that holds only once all is written:

```sql
CREATE TABLE entries (transfer int, account text, amount numeric);
CREATE FUNCTION balanced() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF (SELECT sum(amount) FROM entries WHERE transfer = NEW.transfer) <> 0 THEN
    RAISE EXCEPTION 'transfer % does not balance', NEW.transfer
      USING ERRCODE = 'check_violation';
  END IF;
  RETURN NULL;
END $$;
CREATE CONSTRAINT TRIGGER balance AFTER INSERT ON entries
  DEFERRABLE INITIALLY DEFERRED
  FOR EACH ROW EXECUTE FUNCTION balanced();

BEGIN;
INSERT INTO entries VALUES (1, 'ann', -100);
INSERT INTO entries VALUES (1, 'bob', 100);
COMMIT;
```

```sql fails 23514
INSERT INTO entries VALUES (2, 'ann', -100);
```

**Instead of a write**, on a view:

```sql
CREATE VIEW catalogue AS SELECT id, name, with_tax(price) AS gross FROM items;
CREATE FUNCTION gross_set() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  UPDATE items SET name = NEW.name, price = round(NEW.gross / 1.27, 2) WHERE id = OLD.id;
  RETURN NEW;
END $$;
CREATE TRIGGER write_gross INSTEAD OF UPDATE ON catalogue
  FOR EACH ROW EXECUTE FUNCTION gross_set();

UPDATE catalogue SET gross = 12.70 WHERE id = 3;
SELECT price FROM items WHERE id = 3;
```

```text
price
10.00
```

**When a definition changes**, for statements such as `CREATE` and `DROP`;
an administrator's:

```sql
CREATE FUNCTION no_drops() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION '% is not allowed here', tg_tag;
END $$;
CREATE EVENT TRIGGER keep_tables ON ddl_command_start
  WHEN TAG IN ('DROP TABLE')
  EXECUTE FUNCTION no_drops();
```

```sql fails P0001
DROP TABLE sold;
```

> **WARNING — a trigger that writes its own table runs again for that
> write.**  Without an end to it the statement fails (`54001`) and all is
> taken back.  Leave such rows out by `WHEN`, or by `nc_trigger_depth()`.

## Schedules: at a time, without anyone asking

> **New in 0.5.0.** `CREATE SCHEDULE`.

A schedule runs one statement at its times; several are a procedure's.

```sql
CREATE TABLE carts (id int PRIMARY KEY, until timestamptz);

CREATE SCHEDULE sweep EVERY '15 minutes'
  AS DELETE FROM carts WHERE until < now();
CREATE SCHEDULE nightly CRON '30 2 * * mon-fri' TIME ZONE 'Europe/Budapest'
  AS DELETE FROM carts;
```

`CRON` takes minute, hour, day of the month, month and day of the week, or
`@daily` and its kind.  The statement is looked at as the schedule is
made: a column that is not there is refused now, not at half past two.
The answer names the next three runs.

```sql fails 42703
CREATE SCHEDULE wrong CRON '@daily' AS DELETE FROM carts WHERE expired;
```

**It runs as you**: with the rights its owner has at that moment.  Say its
zone: without one it is UTC.  Two runs never go on at once; a time missed
while the server was down is made up by one run, unless `ON MISSED SKIP`.
`TIME LIMIT '10 min'` ends one that hangs.

```sql
ALTER SCHEDULE nightly DISABLE;
ALTER SCHEDULE sweep EVERY '1 hour' TIME LIMIT '1 min';
SELECT name, cron, every, is_enabled FROM nc_catalog.schedules ORDER BY name;
```

```text
name | cron | every | is_enabled
nightly | 30 2 * * mon-fri | NULL | f
sweep | NULL | 1 hour | t
```

`RUN SCHEDULE sweep` runs it now, without waiting for its end.  How each
run went is in `nc_catalog.schedule_runs`: `succeeded` with what it did,
`failed` with its error, `skipped`, `missed` — or `unknown`.

> **WARNING — `unknown` is not run again.**  Where the server went down in
> the middle of a run, nobody can say whether its statement was done.
> Write statements that may run twice without harm (`DELETE … WHERE until
> < now()`, `INSERT … ON CONFLICT DO NOTHING`), look at what is `unknown`,
> and `RUN SCHEDULE` it yourself.

A schedule runs on the main branch; `ON BRANCH dev` on that one.  Dropping
the branch switches it off.  In an embedded database schedules run only
while it is open with the option `schedules=on`.

## Seeing them, switching one off

```sql
SELECT table_name, name, timing, events, level, is_enabled
FROM nc_catalog.triggers ORDER BY table_name, name;
```

```text
table_name | name | timing | events | level | is_enabled
catalogue | write_gross | INSTEAD OF | {UPDATE} | ROW | t
entries | balance | AFTER | {INSERT} | ROW | t
items | price_note | AFTER | {UPDATE} | ROW | t
items | stamp | BEFORE | {INSERT,UPDATE} | ROW | t
sales | sums | AFTER | {INSERT} | STATEMENT | t
```

`nc_catalog.routines` lists functions and procedures, `\df` in `nucleus
sql` too; `nc_catalog.event_triggers` event triggers.  Each has its whole
statement in `definition`.

One switched off keeps its definition and its privileges.  A trigger does
nothing then; a function's call is an error that says so, never a silent
nothing:

```sql
ALTER TABLE items DISABLE TRIGGER price_note;
UPDATE items SET price = 11 WHERE id = 3;
ALTER TABLE items ENABLE TRIGGER price_note;
SELECT count(*) FROM price_journal WHERE now = 11;
```

```text
count
0
```

```sql
ALTER FUNCTION reserve(int, int) DISABLE;
```

```sql fails 55000
SELECT reserve(3, 1);
```

```sql
ALTER FUNCTION reserve(int, int) ENABLE;
ALTER EVENT TRIGGER keep_tables DISABLE;
```

What something else uses is not dropped from under it (`2BP01`); `DROP …
CASCADE` takes both:

```sql fails 2BP01
DROP FUNCTION stamped();
```

## Who may do what

A new function may be called by everybody, and runs with the rights of
who calls it.  A trigger runs with the rights of who writes the table.

> **WARNING — `SECURITY DEFINER` lends its owner's rights to whoever may
> call the function**, everybody unless you say otherwise: to the tables
> its owner may read and write, and **to other systems with the owner's
> login there**.

The safe way has four parts: an owner with few rights, a fixed
`search_path`, `EXECUTE` taken from everybody, and given to who needs it.

```sql
CREATE ROLE stock_reader;
CREATE ROLE shop LOGIN;
GRANT SELECT ON items TO stock_reader;

CREATE FUNCTION stock_of(which int) RETURNS int
  LANGUAGE sql STABLE SECURITY DEFINER
  SET search_path = public
  AS $$ SELECT stock FROM items WHERE id = which $$;
ALTER FUNCTION stock_of(int) OWNER TO stock_reader;
REVOKE EXECUTE ON FUNCTION stock_of(int) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION stock_of(int) TO shop;

SET ROLE shop;
SELECT stock_of(2);
```

```text
stock_of
15
```

```sql fails 42501
SELECT stock FROM items;
```

```sql
RESET ROLE;
```

`ALTER DEFAULT PRIVILEGES REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC` takes
it from those made later as well.

The same holds for another database of this server that the function reads
(`database.schema.table`, `docs/databases.md`): it is read with the
owner's rights there.

## Other systems: read, never written

> **WARNING — a function, procedure or trigger may read a foreign table
> or an attached server; writing one is refused (`0A000`).**  What another
> system wrote would not be taken back with our transaction, and a
> transaction tried again would send it twice.  Write into a table or a
> queue here, and let a program carry it over.

`REACH database` on a function keeps it to its own database (`2F004` for
anything else), `REACH server` lets it read the server's other databases
but no other system, and the database's setting `routine_reach` limits all of them.
The nodes of a cluster are one database: all of this works there, wherever
the rows are.

```sql
ALTER FUNCTION with_tax(numeric, numeric) REACH database;
SELECT name, reach FROM nc_catalog.routines WHERE name IN ('with_tax', 'sell') ORDER BY name;
```

```text
name | reach
sell | remote
with_tax | database
```

## What differs from PostgreSQL

No temporary tables, no `WHERE CURRENT OF`, no polymorphic types
(`anyelement`), no languages but `sql` and `plpgsql`; no triggers on
foreign tables, streams, queues or materialized views.  `DISABLE` on a
function, `REACH` and the views of `nc_catalog` are nucleus's own.  DOCS.md
§8.56 and §8.57 have the whole of it.
