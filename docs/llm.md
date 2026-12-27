# nucleus SQL — a reference for models

Compact and exact: what nucleus's SQL accepts today, what it does not, and
what to use instead.  For people the full reference is DOCS.md §8.

## Connecting

- **MCP:** `nucleus mcp <dir>` (or `nucleus mcp -h host:port -U user`) —
  tools `list_tables`, `describe_table`, `sample_rows`, `summarize_table`
  (each column's min, max, distinct count, mean, quartiles, NULLs), `query` (read-only,
  `$1`… in `params`), `explain`, `lint`; `execute` with `--allow-writes`;
  `remember`, `recall`, `forget`, `cite` (memory stores) with `--memory`;
  `forget_subject` with `--allow-erasure`.  Results are JSON: numbers and
  booleans as JSON's, a `json` column's value as the JSON itself (as text
  only where a number would lose digits).  A walk-through: `docs/memory.md`.
- **Shell:** `ncsql <dir>`, `ncsql :memory:` (a database in the process,
  gone at its end — for trying SQL) or `ncsql -h 127.0.0.1:20035` (user
  and password `nucleus` by default); `-c "<sql>"` runs one command.
- **Operations:** `SELECT * FROM nc_catalog.metrics` (the server's metrics:
  statements, latencies, commits, cache, sizes — what Prometheus scrapes
  from `nucleus server --metrics`), `nucleus status` for a summary;
  `SET traceparent = '00-…'` puts the session's statements in the
  caller's OpenTelemetry trace (with `nucleus server --otlp`).
- **Drivers:** Rust, Python, JavaScript, Java, C, C++, Go, .NET, Swift,
  Dart/Flutter over nucleus's protocol
  `ncp` (port 20035); PostgreSQL clients through the pg-compat front end
  (`nucleus server --pg-compat`, port 5432).  Large results: a cursor
  (`conn.stream(sql)` in Python and JavaScript, `cursor` elsewhere) reads
  them a batch at a time; for analysis read columns, not rows — Python
  `conn.pandas(sql)`, `conn.polars(sql)`, `conn.arrow(sql)`,
  `conn.numpy(sql)`; `batches` in every driver.
- **Without a server** (Python, JavaScript): `nucleus.connect("file:app.db")`
  or `connect(":memory:")` opens a database inside the program with the same
  API; `connect("nucleus://user:password@host:20035/db")` reaches a server —
  only the string changes.  No login in the process.  In a browser the
  same `connect("file:app.db")` (package `nucleus-db`, its browser entry)
  runs the engine in WebAssembly, kept in OPFS across reloads; there a
  statement runs through (a stream's result is produced whole, at most
  256 MB) and there is no server to reach.  On iOS the Swift package's
  `NucleusEmbedded` (`Database.open(named: "app").connect()`), on Android
  the Kotlin library (`Database.open(context, "app").connect()`, the Java
  driver's `NucleusClient`): the same API in an app.

## Dialect

PostgreSQL-like.  Identifiers fold to lower case unless `"quoted"`; strings
in `'single quotes'` (`''` for a quote, `E'\n'` for escapes) or, from
0.5.0, `$$dollar quotes$$` / `$tag$ … $tag$`.
Parameters `$1`, `$2` … .  Statements end with `;`.

**Types:** `boolean`, `smallint`, `integer` (`int`), `bigint`, `real`,
`double precision` (`float`), `numeric(p, s)` (exact, ≤ 38 digits), `text`,
`varchar(n)`, `char(n)`, `bytea`, `date`, `time`, `timestamp`,
`timestamptz`, `interval`, `uuid`, `inet`, `cidr`, `json` (`jsonb` too:
one binary type, keys sorted as `jsonb` sorts them, `1.50` read back as
`1.5`), `vector(n)`, arrays
`type[]` (one dimension), enums (`CREATE TYPE mood AS ENUM ('sad', 'ok')`; arrays of one
from 0.5.0: `mood[]`), ranges from 0.5.0 (`int4range`, `int8range`, `numrange`, `daterange`, `tsrange`,
`tstzrange`: `'[1,5)'`, `r && s`, `r @> x`, `lower(r)`, `upper(r)`), composite types from 0.5.0 (`CREATE TYPE addr AS (street text,
zip text)`; `ROW('a', 'b')::addr`, `(col).street` in parentheses, `SET col.zip = '1'`), domains from 0.5.0 (`CREATE DOMAIN email AS text CHECK (VALUE LIKE
'%@%')`).
An integer literal is `integer` if it fits, `1.5` is `numeric`.  Sessions
are in UTC.

**JSON** (as PostgreSQL's `jsonb`): `doc -> 'k'` (json), `doc ->> 'k'`
(text), `doc -> 0`, `doc #> '{a,0}'`, `doc #>> '{a,b}'`, `doc @> '{"k":
1}'`, `doc ? 'k'`, `?|` / `?&` with `text[]`, `a || b`, `doc - 'k'`,
`doc #- '{a,b}'`; `json_build_object('k', v, …)`, `json_build_array`,
`to_json(x)`, `json_set(doc, '{a,b}', '2')`, `json_insert`,
`json_strip_nulls`, `json_typeof`, `json_array_length`, `json_pretty`,
aggregates `json_agg(x)` and `json_object_agg(k, v)`, and in `FROM`
`json_each(doc)` (`key`, `value`), `json_array_elements(doc)`,
`json_object_keys(doc)` (`_text` forms too).  Every `jsonb_` name works.
**SQL/JSON paths** (PostgreSQL's `jsonpath`): `doc @? '$.items[*] ?
(@.qty > 1)'` (exists), `doc @@ '$.age > 40'` (a predicate's value),
`json_path_query_array(doc, '$.items[*].sku')`,
`json_path_query_first(doc, path [, vars [, silent]])`,
`json_path_exists`, `json_path_match`, in `FROM` `json_path_query(doc,
path)`; `lax` (default) or `strict`, filters, `like_regex`, `starts
with $var`, `.size() .type() .double() .datetime() .keyvalue()` and the
other methods; `_tz` forms for zone-dependent datetime comparisons.
**SQL/JSON's functions** (the standard's, as PostgreSQL 17+):
`JSON_VALUE(doc, '$.user.age' RETURNING int DEFAULT 0 ON EMPTY NULL ON
ERROR)`, `JSON_QUERY(doc, '$.items[*].sku' WITH WRAPPER)`,
`JSON_EXISTS(doc, '$.tags[*] ? (@ == $t)' PASSING 'ai' AS t)`, `body IS
JSON OBJECT WITH UNIQUE KEYS`; constructors `JSON_OBJECT('id': id,
'name': name ABSENT ON NULL)`, `JSON_ARRAY(1, 'x')`, `JSON_ARRAY(SELECT
id FROM t)`, `JSON_OBJECTAGG(k: v)`, `JSON_ARRAYAGG(x ORDER BY x)`,
`JSON(text WITH UNIQUE KEYS)`, `JSON_SCALAR(x)`, `JSON_SERIALIZE(doc)`.
Rows from documents: `SELECT o.id, i.* FROM orders o, JSON_TABLE(o.doc,
'$.items[*]' COLUMNS (n FOR ORDINALITY, sku text, qty int PATH '$.qty'
DEFAULT 0 ON ERROR, tags jsonb PATH '$.tags', NESTED PATH '$.parts[*]'
COLUMNS (part text PATH '$.name'))) i`.
**JSON Schema** (2020-12, the schemas a model's tools and structured
outputs take): `json_matches_schema(doc, schema)` (true or false; in a
`CHECK`, a call that does not fit is refused, `23514`) and
`json_schema_errors(doc, schema)` — `text[]`, each problem with its place
(`$.days: 30 is greater than the maximum 14`), to hand back to the model.
`$ref` is `#…` pointers into the schema; an unknown keyword is refused
(`0A000`), not ignored; `pattern` is Rust's `regex`.

**Vectors** (embeddings, as pgvector): `embedding vector(768)`, literals
`'[0.1, 0.2, …]'` (or a driver's float array as a parameter); distances
`<->` (Euclidean), `<=>` (cosine), `<#>` (negative inner product), `<+>`
(taxicab); the nearest rows: `SELECT id FROM docs WHERE tenant = $2
ORDER BY embedding <=> $1 LIMIT 10` (exact; approximate and fast with
`CREATE INDEX ON docs USING hnsw (embedding vector_cosine_ops)` — the class
of the operator used: `vector_l2_ops`, `vector_ip_ops`, `vector_l1_ops`); `+ - *` and
`||` component-wise, `vector_dims`, `vector_norm`, `l2_normalize`,
`subvector`, `avg(embedding)` (a centroid); components by position as
arrays' elements: `embedding[1]` (a `real`), `embedding[1:256]` (a
vector), `UPDATE docs SET embedding[3] = 0.5`.  Over the PostgreSQL
protocol pgvector's clients work (`register_vector` with psycopg).

**Embeddings by the database:** `embed(text, model [, 'query' |
'document'])` returns a `vector` — `UPDATE docs SET embedding =
embed(body, 'small')`, `ORDER BY embedding <=> embed($1, 'small',
'query') LIMIT 10` (the query's vector computed once).  Models are made
with `CREATE MODEL small USING openai WITH (model =
'text-embedding-3-small', secret = openai_key)` (`openai` — any
OpenAI-compatible server, Ollama included —, `cohere`, `voyage`, and
`hashing`, a lexical vector without a network) and listed in
`nc_catalog.models`; keys are secrets (`CREATE SECRET openai_key VALUE
'…'`), never shown.  A model can also run inside the database, with no
network after it is made: `CREATE MODEL bge USING local WITH
(huggingface = 'BAAI/bge-small-en-v1.5')` downloads its files once and
keeps them in the database (BERT-family encoders: bge, e5 — its
`multilingual-e5-small` reads Hungarian —, MiniLM, GTE; give e5
`query_prefix = 'query: ', document_prefix = 'passage: '`).  Use the
model's own name, and `'query'` for what is searched for.

**Text search:** `CREATE INDEX ON docs USING text (body)`, then `SELECT id
FROM docs WHERE body @@ $1 ORDER BY score(body @@ $1) DESC LIMIT 10`
(BM25; Lucene's query syntax: `'+fox -lazy'`); fused with vectors: `ORDER BY
rrf(score(body @@ $2), embedding <=> $3) DESC`.

**Columns that keep themselves current:** `total numeric GENERATED
ALWAYS AS (price * qty) STORED` (computed on every write; never given),
and `v vector GENERATED BY EMBEDDING (title || ' ' || body) USING bge`
(the table needs a primary key): each write that changes the text queues
the row, and its vector is made in the background, retried when the
provider is down — no `UPDATE … SET v = embed(…)` to remember; search
it with `ORDER BY v <=> embed($1) LIMIT 10` (the column's own model, as
a query).  Until it
is made a row keeps its old vector (NULL at first); `SET
embedding.pending = skip` leaves such rows out of queries, `wait` waits
for them.  `nc_catalog.embedding_jobs` lists what is pending or failed.
To change the model: `ALTER TABLE t ALTER COLUMN v SET MODEL e5` — the
new vectors are made in the background while queries read the old, then
the column switches at once (its dimensions may change).

**Chunks:** `SELECT d.id, c.position, c.chunk, c.headings FROM docs d,
chunks(d.body, 'markdown', 200, 20, 'e5') c` cuts each document into
pieces of at most 200 of the model's tokens (`'sentences'`, `'tokens'`
or `'markdown'`; overlap 20; without a model, sizes are words);
`substr(d.body, c.start, c.length) = c.chunk`.  To keep them:
`CREATE TABLE parts CHUNKS OF docs (body) BY markdown SIZE 200 OVERLAP
20 USING e5`, then `ALTER TABLE parts ADD COLUMN v vector GENERATED BY
EMBEDDING (chunk) USING e5` — every write to `docs` updates `parts` in
the same transaction (unchanged chunks keep their vectors); search
`SELECT id, chunk FROM parts ORDER BY v <=> embed($1) LIMIT 10`.

**Queues and streams:** `CREATE QUEUE jobs (kind text NOT NULL, payload
json)`, `INSERT INTO jobs …`, `TAKE kind, payload FROM jobs LIMIT 10` (gives
`id`, `attempt` too), then in the transaction of the work `FINISH TASK 1 OF
jobs ATTEMPT 1`, or `FAIL TASK 1 OF jobs ATTEMPT 1 ERROR '…'` (retried, then
in `jobs_dead`).  `CREATE STREAM events (…)`, `CONSUME … FROM events GROUP
billing LIMIT 100` moves the group's position in the transaction.  A
query's result as it changes: `SUBSCRIBE name AS SELECT …`, then `CHANGES
name WAIT 1000`.

**Memory for a model:** `CREATE MEMORY STORE notes USING e5` makes a
table `notes` (`id uuid`, `subject`, `kind`, `content`, `embedding`,
`confidence`, `seen`, `valid_from`, `valid_to`, `expires_at`, `source`,
`replaces`, `created`, `last_seen`).  `REMEMBER 'Ann prefers short
answers' FOR 'ann' IN notes [AS 'preference'] [CONFIDENCE 0.8] [EXPIRES
now() + interval '30 days'] [SOURCE 'chat 12']` returns `id, action`:
`merged` into the subject's current memory with the same or nearly the
same text, else `inserted`; when a fact changed, `REPLACING old_id`
closes the old one (`valid_to` set, kept) — `replaced`.  Recall:
`SELECT id, content, score FROM recall('notes', 'ann', 'how should I
answer', 5)` (the store a text literal; current, unexpired memories,
BM25 and vectors fused; under a millisecond on 100 000 memories in the
process).  Several questions at once, one statement: `SELECT n, r.id,
r.content FROM unnest($2::text[]) WITH ORDINALITY AS b(q, n), LATERAL
recall('notes', $1, q, 5) r ORDER BY n, r.score DESC`.  Forget one: `DELETE FROM notes WHERE id = $1`.  Any
table's rows can expire: `ALTER TABLE t SET EXPIRY (expires_at)` (a
timestamp or date column; deleted in the background).  Erase a person:
mark the columns that say whose a row is, `ALTER TABLE messages SET
SUBJECT (sender, recipient)` (a memory store's `subject` is marked), then
`FORGET SUBJECT 'ann'` (not in a transaction block) deletes the subject's rows from
every such table — foreign keys followed, all or nothing (`42501` if row
security hides any from you) — then scrubs the files (old versions,
index pages, free pages, the log, audit details) and searches them for
the rows' values: it returns `erasure, rows, scrubbed, found` (`found =
0` is the proof none is left); `nc_catalog.erasures` lists erasures
without the subject's value.  Backups: `BACKUP TO '/abs/repo'` (an
administrator, not in a block) writes a snapshot while writes go on into
a repository — the first a full backup, each next one only what changed
(`BACKUP FULL TO` starts a new chain; `KEEP n` removes all but the last
n full backups and those after them), compressed, encrypted when the
server has `--backup-key FILE` (64 hex digits; `openssl rand -hex 32`;
restore needs it too), on a schedule with `nucleus server --backup-to
<repo> --backup-every 1d [--backup-keep n] [--restore-test-every 1w]`
(the last backup restored into a scratch database and checked; `nucleus
restore <repo> --test` by hand) — each subject's rows sealed under
the subject's key (the server's `<dir>.subject-keys` file; keep it apart
from the backups), which `FORGET SUBJECT` destroys; `nucleus restore
<repo> <newdir> [--at <commit|000003-incr|'time'>] [--subject-keys
FILE] [--backup-key FILE]` restores (a repository may be `s3://bucket/prefix`, with the AWS
SDKs' variables) the chain to that point, rebuilds indexes and
statistics and leaves forgotten subjects out.  Many tenants in one table: a policy
(`CREATE POLICY t ON docs USING (tenant = current_setting('app.tenant'))`)
keeps every search — vectors, `@@`, `score()`, `rrf` — to the tenant's
rows; partition the table by the tenant (`PARTITION BY LIST (tenant)`)
and BM25's scores are the tenant's own too, not moved by other tenants'
rows.

**Model limits and costs:** give a remote model your account's limits —
`CREATE MODEL oa USING openai WITH (model = 'text-embedding-3-small',
secret = k, requests_per_minute = 3000, tokens_per_minute = 1000000,
batch_tokens = 8000, parallel = 4)`; calls are paced by them (a query
waits within its `statement_timeout`, else `53400`; background
embedding retries later); a remote call itself ends within the
statement's `statement_timeout` too (at most five minutes).  `EXPLAIN ANALYZE` shows a `Models:` line
(calls, texts, cached, tokens, errors); `nc_catalog.statements` has
`model_calls`, `model_tokens`, `model_ms`; `nc_catalog.models` the
totals.

**Tables:** `CREATE TABLE [IF NOT EXISTS] t (id bigint PRIMARY KEY, name
text NOT NULL DEFAULT '', email text UNIQUE, score int CHECK (score >= 0),
owner_id bigint REFERENCES owners (id) ON DELETE CASCADE)`; table
constraints `PRIMARY KEY (a, b)`, `UNIQUE (…)`, `CHECK (…)`, `FOREIGN KEY
(…) REFERENCES t (…)`.  `CREATE [UNIQUE] INDEX [name] ON t (a, b)` — a
key part may be an expression, `((doc->>'kind'))` or `lower(email)`, used
for conditions on that very expression —, and `… WHERE deleted_at IS NULL`
makes it partial (used when the query repeats the condition; `UNIQUE`
among those rows only); `CREATE INDEX ON t USING json
(doc)` serves `doc @> '{…}'`, `doc ? 'key'`, `?|`, `?&`, `DROP
INDEX`, `DROP TABLE [IF EXISTS] t [CASCADE]`.  `ALTER TABLE t ADD [COLUMN]
…`, `ADD CONSTRAINT …`, `DROP CONSTRAINT …`, `ALTER COLUMN c TYPE …`,
`RENAME TO u`, `RENAME [COLUMN] a TO b`, `RENAME CONSTRAINT a TO b`,
`DROP [COLUMN] [IF EXISTS] c [CASCADE]` (its indexes and checks go with
it), `OWNER TO role`, `ALTER [COLUMN] c SET DEFAULT … | DROP DEFAULT | SET NOT NULL | DROP
NOT NULL`; `ALTER INDEX i RENAME TO j`.  A rename keeps what names the
table or column (foreign keys, checks, generated columns, index
expressions, policies, grants).  A foreign key `DEFERRABLE INITIALLY
DEFERRED` is checked at `COMMIT` (rows in any order; the error, `23503`,
comes from `COMMIT`), a `DEFERRABLE` one after `SET CONSTRAINTS ALL
DEFERRED`.  On a large table: `ADD CONSTRAINT … NOT VALID` (new writes
checked at once, old rows not), then `VALIDATE CONSTRAINT name`.

A table like another (from 0.5.0): `CREATE TABLE u (LIKE t INCLUDING ALL)`
— without `INCLUDING`, the columns and `NOT NULL` alone.

**Schemas:** `CREATE SCHEMA app`; then `app.orders` in any statement, or
`SET search_path TO app, public` for names without one.  `ALTER TABLE t
SET SCHEMA app`, `ALTER SCHEMA a RENAME TO b`, `DROP SCHEMA app CASCADE`.
A role needs `USAGE` on a schema (`GRANT USAGE ON SCHEMA app TO r`)
beside the table's privilege, and `CREATE` to make tables in it.  The
views of `nc_catalog` have `schema_name`.
The whole schema as SQL: `SELECT definition FROM nc_catalog.definitions
ORDER BY position` (or `nucleus dump --schema <dir>`) — each object's
creating statement, as it is now.  Schema changes as versioned files:
`nucleus migrate new add_notes` makes `migrations/<time>_add_notes.sql`
(`-- migrate:up` … `-- migrate:down` …); `nucleus migrate up <db>`
applies the pending ones, each in one transaction with its record
(`nc_catalog.migrations`), `down` reverts the newest, `status` lists
them; never edit an applied file — add a new one.  `up --dry-run` runs
them on a branch dropped after and prints how the schema would change;
`nucleus migrate diff <db>` prints the statements from the schema the
files make to the database's (`--new name`: as the next migration, with
its `down`) — check its notes: a rename shows as a drop and an add.
Typed code from the schema: `nucleus codegen ts|python|java|rust <db>
[--out file]` — a type per table in the driver's types, with `select` and
`fromRow` / `from_row` (generate it again after each migration).
Typed functions from SQL: named queries in a file (`-- name: user_by_email
:one` / `:many` / `:exec`, then the statement with `$1`…; `-- params: a,
b?` names the parameters) and `nucleus codegen ts <db> --queries
queries.sql --out queries.ts`: a function per query, its parameters and
row typed as the database describes them (`DESCRIBE <statement>`: each
parameter's type, each column's type and whether it may be NULL — use it
to check a query without running it).  Sample: `examples/migrations`.
`COMMENT ON TABLE t IS '…'`, `COMMENT ON COLUMN t.c IS '…'` — read them
(`describe_table`, `nc_catalog.tables.comment`, `nc_catalog.columns.comment`)
to learn what the data means.

**Views** (from 0.5.0): `CREATE [OR REPLACE] VIEW v [(cols)] AS SELECT …`,
`DROP VIEW v`, `ALTER VIEW v RENAME TO w`.  A view is read as a table is,
with its owner's rights on what it reads (`WITH (security_invoker)`: the
reader's); one that hides rows from its readers wants `WITH
(security_barrier)`.  `INSERT`, `UPDATE`, `DELETE` work through a view of
one table without grouping, `DISTINCT` or `LIMIT` (`nc_catalog.views`:
`updatable`); not `ON CONFLICT`, `MERGE`, `UPDATE … FROM`: write the table.

**Writes:** `INSERT INTO t [(cols)] VALUES (…), (…) | SELECT … | DEFAULT
VALUES [ON CONFLICT (key) DO UPDATE SET a = excluded.a | DO NOTHING]
[RETURNING …]`; `UPDATE t SET a = … [FROM other o] [WHERE …] [RETURNING
…]`; `UPDATE t SET (a, b) = (SELECT x, y FROM …)`; `DELETE FROM t [USING
other o] [WHERE …] [RETURNING …]`; `MERGE INTO t USING src s ON s.id =
t.id WHEN MATCHED THEN UPDATE SET … WHEN NOT MATCHED THEN INSERT (…)
VALUES (…) [WHEN NOT MATCHED BY SOURCE THEN DELETE] [RETURNING
merge_action(), t.*]` (`FROM`, `USING`, `MERGE`: from 0.5.0);
`TRUNCATE t [CASCADE]`;
`SELECT … INTO new_table FROM …`; bulk: `COPY t [(cols)] FROM
STDIN [WITH (FORMAT csv, HEADER)]` with the data sent by the client.

**Queries:** `WITH [RECURSIVE] …` (also before `INSERT`/`UPDATE`/`DELETE`,
and `WITH d AS (DELETE FROM t … RETURNING *) INSERT INTO archive SELECT
* FROM d`: the CTE runs first, and what follows sees its writes;
a recursive one with `SEARCH DEPTH|BREADTH FIRST BY c SET ord` and
`CYCLE c SET seen USING path`, as PostgreSQL's; `WITH RECURSIVE sp (node,
dist) USING KEY (node, min(dist)) AS (base UNION step)` keeps one row a
key — shortest paths),
`SELECT [DISTINCT]`, `FROM` with comma
joins and `[INNER|LEFT|RIGHT|FULL|CROSS] JOIN … ON | USING`, subqueries in
`FROM`, `generate_series(a, b [, step])` and `unnest(array) [WITH
ORDINALITY]` in `FROM` (from 0.5.0 in the select list too: `SELECT id,
unnest(tags) FROM t`), `WHERE`, `GROUP BY` (also `ROLLUP (…)`, `CUBE (…)`,
`GROUPING SETS (…)`, `GROUPING(…)`), `HAVING`, `UNION | EXCEPT |
INTERSECT [ALL]`, `ORDER BY … [ASC|DESC] [NULLS FIRST|LAST]`, `LIMIT`,
`OFFSET`.  Graphs (SQL/PGQ) over tables: `CREATE PROPERTY GRAPH g VERTEX
TABLES (person) EDGE TABLES (knows SOURCE KEY (a) REFERENCES person (id)
DESTINATION KEY (b) REFERENCES person (id))`, then in `FROM`
`GRAPH_TABLE (g MATCH p = (x IS person WHERE x.name = 'ann')-[IS
knows]->{1,3}(y IS person) COLUMNS (y.name, path_length(p) AS hops))`;
`-[e]->`, `<-[e]-`, `-[e]-`; `ANY SHORTEST` for the fewest edges (and
required by `+` / `*`).  Expressions: `IS [NOT] DISTINCT FROM`, `BETWEEN`, `IN (list |
subquery)`, `EXISTS`, `= ANY (array | subquery)`, `LIKE`, `ILIKE`, `~`
(regular expressions), `CASE`, `CAST(x AS t)` / `x::t`, `ARRAY[…]`,
`a[i]` (1-based), integer bitwise `& | # ~ << >>`; rows compared —
`(a, b) > ($1, $2)` (keyset paging: an index on `(a, b)` bounds the
scan), `=`, `<>`, `IN ((1, 2), (3, 4))`, `IS [NOT] DISTINCT FROM`,
`IS [NOT] NULL`, `(a, b) [NOT] IN (SELECT x, y …)`; a row as a value:
`SELECT DISTINCT (a, b)`, `ROW(1, 'x')` → `(1,x)` (type `record`).

**Functions:** `lower upper length trim substr replace strpos concat
lpad rpad ltrim rtrim btrim split_part concat_ws translate reverse initcap
overlay cbrt
regexp_replace coalesce nullif greatest least abs round trunc floor ceil
sign mod sqrt power now current_date clock_timestamp extract date_part
date_trunc make_date make_time age to_timestamp justify_days
array_length array_append array_prepend array_cat array_position
array_remove array_replace string_to_array array_to_string cardinality gen_random_uuid
uuidv7 encode decode to_hex convert_to convert_from sha256 md5 host network masklen current_user
current_setting`; aggregates `count sum avg min max string_agg array_agg
bool_and bool_or` (with `DISTINCT`, and `ORDER BY` inside the call:
`string_agg(x, ',' ORDER BY x)`, and `FILTER`: `count(*) FILTER (WHERE
x > 0)`); statistics `variance` / `var_samp`,
`var_pop`, `stddev` / `stddev_samp`, `stddev_pop` (`numeric` for integers
and decimals, as PostgreSQL's; `double precision` otherwise), `skewness`,
`kurtosis` (sample-corrected, as DuckDB's and Excel's), `corr(y, x)`,
`covar_pop`, `covar_samp`, `regr_slope`, `regr_intercept`, `regr_r2`,
`regr_count`, `regr_avgx`, `regr_avgy`, `regr_sxx`, `regr_syy`,
`regr_sxy` — over doubles the exact value rounded once, the same bits
however the rows are split.  Window functions as PostgreSQL's: `f(…) OVER
(PARTITION BY … ORDER BY … ROWS | RANGE | GROUPS BETWEEN … AND …
[EXCLUDE …])` and `WINDOW w AS (…)`, any aggregate above, `row_number
rank dense_rank percent_rank cume_dist ntile lag lead first_value
last_value nth_value` (top n per group: `SELECT … FROM (SELECT …,
row_number() OVER (PARTITION BY g ORDER BY x DESC) AS rn FROM t) q WHERE
rn <= 3`).  Exact quantiles as PostgreSQL's ordered-set aggregates:
`percentile_cont(0.95) WITHIN GROUP (ORDER BY latency)` (interpolated;
numbers and intervals), `percentile_disc(0.95) WITHIN GROUP (ORDER BY
x)` (an actual value, any ordered type), an array of fractions for
several at once (`percentile_cont(ARRAY[0.5, 0.95, 0.99]) WITHIN GROUP
(ORDER BY x)` gives an array), `mode() WITHIN GROUP (ORDER BY x)`, and
`median(x)`.  Buckets: `width_bucket(x, low, high, n)` (0 below, `n + 1`
from `high`), `width_bucket(x, ARRAY[bounds])`, and `histogram(x, low,
high, n)` — the `n + 2` bucket counts as a `bigint[]` in one pass.
Approximate, fixed memory, the same result every run:
`approx_count_distinct(x)` (±0.81 %; near exact below about 4000 distinct),
`approx_percentile(x, 0.95)` or `approx_percentile(x, ARRAY[0.5, 0.99])`
(within 1 % of the value — use `percentile_cont` for values far from
zero, such as timestamps), `approx_top_k(x, 10)` and
`approx_top_k_counts(x, 10)` (the most frequent values and their
counts).  Sketches to keep and merge later: `hll_agg(x)` →
`hll_merge(h)` → `hll_count(h)`; `ddsketch_agg(x)` →
`ddsketch_merge(s)` → `ddsketch_quantile(s, 0.99)` (e.g. one row per
day, merged for a month).
Samples: `FROM t TABLESAMPLE BERNOULLI (10) REPEATABLE (42)` — 10 % of
the rows, the same rows on every run and machine (without `REPEATABLE`,
new each time); a stable train/test split: `WHERE hash_unit(id) < 0.8`
and `WHERE hash_unit(id) >= 0.8` (a second argument as the seed);
`reservoir_sample(x, 100 [, seed])` — 100 values as an array, uniform,
the same every run — unlike `ORDER BY random() LIMIT n` (also there),
which differs each time.
Drift between two samples, `side` a boolean (false the reference, true
the new data): `SELECT ks_test(x, side) FROM t` → `{statistic, p-value}`
(scipy's `ks_2samp`); `auc(score, label)` (ROC AUC, label true =
positive); `psi(x, side)` (population stability index, 10 bins of the
reference; > 0.2 is usually called a shift); `js_divergence(category,
side)` (0 to 1); `chisq_test(category, side)` → `{statistic, p-value,
dof}`.  E.g. this week against last: `SELECT ks_test(latency, day >=
current_date - 7) FROM requests WHERE day >= current_date - 14`.
**First look at a table:** `SUMMARIZE t` (or `SUMMARIZE SELECT …`) — one
row per column: type, min, max, approx_unique, avg, std,
approx_q25/q50/q75, count, null_percentage, from one scan.

**Memory:** `SET work_mem = '256MB'` gives each sort and materialised
result more memory before it spills to disk (default 64MB).  Scans,
filters and aggregates run in batches (`batch_size`, default 1024; 0 runs
row by row) and on all CPUs (`parallel_workers`, default 0 = automatic; 1
= one thread) — same results either way.  For analytics tables (many
rows, queries reading a few columns) `CREATE TABLE … WITH (storage =
column)` stores them as compressed column segments; same SQL.  `ALTER TABLE
t SET STORAGE row, column` keeps both (fast key lookups and fast scans),
`SET STORAGE column (a, b)` a column copy of some columns; conversions run
online.  Tables written far more than read (logs, events, random keys) can
live in an LSM tree: `CREATE TABLE … WITH (engine = lsm)` (default
`btree`), or `ALTER TABLE t SET (engine = lsm)` online.  Large tables split by a key: `CREATE TABLE ev (at timestamp, …,
PRIMARY KEY (at, id)) PARTITION BY RANGE (at)` then `CREATE TABLE ev_2026
PARTITION OF ev FOR VALUES FROM ('2026-01-01') TO ('2027-01-01')` (also
`LIST`, `HASH … WITH (MODULUS m, REMAINDER r)`, `DEFAULT`); queries skip
the partitions their filters rule out; `ATTACH` / `DETACH` / `DROP
PARTITION`.  `ALTER TABLE ev SET STORAGE POLICY (column AFTER interval
'30 days')` moves aged partitions to columns by itself.

**Transactions:** every statement is its own transaction unless in `BEGIN …
COMMIT | ROLLBACK`.  Snapshot isolation (`SERIALIZABLE` on request).  On
`40001` (a conflict with another transaction) run the transaction again;
after an error in a block everything is `25P02` until `ROLLBACK`.
`SELECT … FOR UPDATE [OF t] [NOWAIT | SKIP LOCKED]` holds the rows it
returns (not with `DISTINCT`, `GROUP BY`, aggregates or `UNION`): nothing
waits — another's change of a held row fails one of the two with `40001`,
`NOWAIT` fails with `55P03` on a held row, `SKIP LOCKED` passes it over
(not on a cluster).  For a new job queue use `CREATE QUEUE` and `TAKE`.

Advisory locks: `SELECT nc_advisory_xact_lock(key)` first in a block,
alone in its statement, then read and write — released at the end;
`nc_try_advisory_lock(key)` says `false` at once.  Not on a cluster.
`LISTEN channel`, then `NOTIFICATIONS WAIT 30000` (rows of `channel`,
`payload`, `session_id`; again and again) hears `NOTIFY channel, 'text'` or
`SELECT nc_notify(channel, text)` once it commits; nothing is stored — use a
queue or a stream for what must not be missed.
`PREPARE name AS … $1 …`, `EXECUTE name(value)`, `DEALLOCATE name`; from
a program prefer the driver's own parameters.

**Stored functions and procedures** (in SQL or PL/pgSQL, PostgreSQL's syntax):

```sql
CREATE FUNCTION net(gross numeric, rate numeric DEFAULT 0.27) RETURNS numeric
  LANGUAGE sql IMMUTABLE AS $$ SELECT gross / (1 + rate) $$;
CREATE FUNCTION cheap(most numeric) RETURNS TABLE (item_id int, label text)
  LANGUAGE sql STABLE AS $$ SELECT id, name FROM items WHERE price <= most $$;
SELECT net(100), net(100, rate => 0.05);  SELECT * FROM cheap(10);
CREATE PROCEDURE sell(which int, many int) LANGUAGE sql AS $$
  UPDATE items SET stock = stock - many WHERE id = which;
  INSERT INTO sales (item, quantity) VALUES (which, many) $$;
CALL sell(7, 2);
```

In a body a column goes before an argument of the same name: name
arguments unlike columns.  Declare what only reads `STABLE`, what depends
on its arguments alone `IMMUTABLE`.  What it writes commits or rolls back
with the statement that calls it.
**WARNING:** `SECURITY DEFINER` runs a function with its owner's rights for
whoever may call it — everybody, by default — and reads other systems with
the owner's login: `REVOKE EXECUTE ON FUNCTION f(…) FROM PUBLIC`, grant it
to who needs it, give it `SET search_path = …` and an owner with few rights.
**WARNING:** a function or procedure cannot write a foreign table (`0A000`).
`REACH database` on one keeps it from reading other systems too (`2F004`).
**Another database of the same server** is read and written by its whole
name, all three parts: `FROM shop.public.t AS s JOIN t USING (id)`, `INSERT
INTO shop.public.t …` (`UPDATE`, `DELETE`, `MERGE`, `COPY` too; no DDL);
needs `CONNECT` there; its snapshot is its own.  A transaction writes in one
database unless `write_databases` is `several` (`0A000`).
With a `t` in both give aliases: `t.x` is ambiguous (`42P09`); `shop.t` is
a schema's table, not a database's.
A role's sessions begin with `ALTER ROLE r [IN DATABASE d] SET name =
value`; a token is held to a database by `CREATE TOKEN … IN DATABASE d`.
**Another server's database** is read through `CREATE SERVER s FOREIGN DATA WRAPPER
nucleus | postgres | mysql | sqlserver | clickhouse | trino | odbc OPTIONS (host '…', dbname '…')`, `CREATE USER MAPPING FOR
r SERVER s OPTIONS (user '…', secret '…')`, `IMPORT FOREIGN SCHEMA public
FROM SERVER s INTO local`.  All but `nucleus` are written too: `INSERT`,
and, not on ClickHouse, `UPDATE` (constants, `n = n + 1`; over ODBC
constants alone) and `DELETE`; `RETURNING` on `postgres` alone.  The link is encrypted and the certificate
checked; for one of your own making give `tls_ca '<PEM>'` or `tls_pin
'<SHA-256>'` — never turn it off (`tls 'off'`, `sslmode 'disable'`) to get
past an error.  `host`, `port` and the TLS options are the server's alone
(`42501` on a mapping or a table).
ClickHouse and Trino have no transactions: a write to them in a block is
refused (`25001`).
One that decides, repeats or handles errors is `LANGUAGE plpgsql`:

```sql
CREATE FUNCTION withdraw(account int, amount numeric) RETURNS numeric
  LANGUAGE plpgsql AS $$
DECLARE have numeric;
BEGIN
  SELECT balance INTO have FROM accounts WHERE id = account FOR UPDATE;
  IF NOT FOUND THEN RAISE EXCEPTION 'no account %', account; END IF;
  UPDATE accounts SET balance = have - amount WHERE id = account;
  RETURN have - amount;
END $$;
DO $$ BEGIN RAISE NOTICE '%', (SELECT count(*) FROM accounts); END $$;
```

There a name that is both a variable and a column is an error (`42702`):
name variables unlike columns.  `EXECUTE format('… %I …', name) USING value`
for a text made as it runs — never join values into it.  A long job is a
procedure that `COMMIT`s after each batch, called outside a block.  Catch
the errors you expect (`EXCEPTION WHEN unique_violation THEN`), not
`OTHERS`.  No temporary tables, no `WHERE CURRENT OF`.
`nc_catalog.routines` lists them (`identity` is what `DROP`, `ALTER` and
`GRANT` call one, `f(integer, text)`); `ALTER FUNCTION f(integer) DISABLE`
switches one off, `ENABLE` on again.

**Triggers** — a PL/pgSQL function that `RETURNS trigger`, run by a write:

```sql
CREATE FUNCTION stamped() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN NEW.changed := now(); RETURN NEW; END $$;
CREATE TRIGGER stamp BEFORE INSERT OR UPDATE ON items
  FOR EACH ROW EXECUTE FUNCTION stamped();
CREATE FUNCTION summed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN INSERT INTO daily SELECT now()::date, sum(quantity) FROM fresh; RETURN NULL; END $$;
CREATE TRIGGER sums AFTER INSERT ON sales REFERENCING NEW TABLE AS fresh
  FOR EACH STATEMENT EXECUTE FUNCTION summed();
```

`BEFORE … FOR EACH ROW` changes `NEW` and must return it (`RETURN OLD` on
a delete): `RETURN NULL` leaves the row out.  Prefer a constraint, a
default or a generated column where one does; prefer `FOR EACH STATEMENT`
with `REFERENCING` where many rows are written; put a condition in `WHEN
(OLD.x IS DISTINCT FROM NEW.x)`, not in the body.  `CREATE CONSTRAINT
TRIGGER … DEFERRABLE INITIALLY DEFERRED` runs at the commit, `INSTEAD OF`
writes for a view, `CREATE EVENT TRIGGER … ON ddl_command_end` runs for
statements of definitions.  One that writes its own table calls itself:
bound it by `WHEN` or `nc_trigger_depth()`.  It writes no other system.
`ALTER TABLE items DISABLE TRIGGER stamp` (or `ALL`) switches off;
`nc_catalog.triggers`, `nc_catalog.event_triggers` list them.

**At its times** (`CREATE` on the database):

```sql
CREATE SCHEDULE nightly CRON '30 2 * * mon-fri' TIME ZONE 'Europe/Budapest'
    AS CALL close_day();                       -- UTC unless a zone is said
CREATE SCHEDULE sweep EVERY '15 minutes' TIME LIMIT '1 min'
    AS DELETE FROM carts WHERE until < now();  -- one statement
SELECT name, next_run, last_status FROM nc_catalog.schedules;
SELECT * FROM nc_catalog.schedule_runs WHERE status = 'failed';
```

It runs as its owner, never twice at once; a time missed while the server
was down is made up by one run (`ON MISSED SKIP`: by none).  `RUN SCHEDULE
name` runs it now (it does not wait for the end), `ALTER SCHEDULE name
DISABLE | ENABLE` switches it.  A run may be `unknown` after a crash and is
not repeated: write statements that can be.

**The past:** when the server keeps history (`nucleus server --history
7d`; `SELECT * FROM nc_catalog.history` shows how far back), read a
time: `BEGIN READ ONLY AS OF TIMESTAMP now() - interval '1 hour'` (the
whole block, the catalog as it was too), or one table beside the
present: `SELECT … FROM t AS OF TIMESTAMP '2026-11-13 10:00+00' AS old
JOIN t ON …` (it reads the whole table then; for a lookup by an index at
that time use the block form).  Undo a mistake: `INSERT INTO t SELECT * FROM t AS OF
TIMESTAMP … WHERE …`, or `CREATE TABLE t_restored AS SELECT * FROM t AS
OF TIMESTAMP …`.  `72000` means past the history kept.

**Branches — try things on a copy:** `CREATE BRANCH experiment` (an
administrator, not in a block) makes a copy of the database in constant
time, whatever its size; connect to it by naming it as the database
(`nucleus://user:pw@host:20035/experiment`, `connect(url,
database="experiment")`, `ncsql -d experiment`, PostgreSQL's `dbname`),
change anything there — the database it came from does not see it, and
it does not see the database's later writes — then `DROP BRANCH
experiment`, or `ALTER BRANCH experiment RESET` to start over from the
database as it is now.  `CREATE BRANCH b FROM a` branches a branch; `CREATE BRANCH before_bug
AS OF TIMESTAMP now() - interval '1 hour'` (needs the server's
`--history`) is the database as it was then — to inspect or rescue from;
`SELECT * FROM nc_catalog.branches` lists them (`current`: yours).
Names: letters, digits, `-`, `_`, `.` (quote `"pr-1"`); `main` and
`nucleus` are the main database.  No merge: carry a change back by
running it on the main database.

**Citing memories:** `recall` rows carry `as_of`; cite a memory as its
`id` and `as_of` — `SELECT content FROM notes AS OF COMMIT <as_of> WHERE
id = '<id>'` shows exactly what you read.  `SET request_id = 'gen-42'`
before a generation's queries records what each returned
(`nc_catalog.reads`).

## Not available — use instead

| Not there | Instead |
|-----------|---------|
| `CREATE TEMPORARY VIEW` or `TABLE` | a `WITH` query |
| `json_each(…)` in the select list | `SELECT … FROM t, json_each(t.doc) e` |
| `COPY … TO 'file'`, `COPY … FROM 'file'` | `COPY t TO STDOUT` / `COPY (query) TO STDOUT [(FORMAT csv, HEADER)]` (the lines as rows of one column, `copy`, or a pg driver's copy-out), or a query (`batches` in the drivers); `COPY t FROM STDIN` with the data from the client (a driver's copy, `ncsql \copy`) |
| `ENABLE REPLICA` or `ALWAYS TRIGGER`, a trigger on a foreign table, stream or queue | — |

## Finding your way

- `nc_catalog.tables` (name, comment, analyzed_rows, owner, …),
  `nc_catalog.columns` (table_name, name, type, nullable, default_expr,
  comment), `nc_catalog.indexes`, `nc_catalog.foreign_keys`,
  `nc_catalog.constraints`, `nc_catalog.types`, `nc_catalog.enums`, `nc_catalog.domains`, `nc_catalog.composites`, `nc_catalog.routines`,
  `nc_catalog.roles`, `nc_catalog.grants`, `nc_catalog.statistics`
  (and `.column_groups`, `.dependencies`: columns counted together —
  `CREATE STATISTICS s ON a, b FROM t` adds a group, then `ANALYZE t`).
- **Errors carry a hint:** `column "emial" does not exist (42703)` comes
  with `HINT: Perhaps you meant column "email".`; unknown tables, functions
  and wrong argument counts likewise; a type mismatch names the cast.  Read
  the hint before retrying.
- `EXPLAIN <query>` shows the plan; `EXPLAIN ANALYZE <query>` runs it and
  shows each step's actual rows beside the estimate (run `ANALYZE` when they
  differ a lot).  `LIKE`, a distance bound or a function of a column is
  estimated on up to 1,000 rows `ANALYZE` keeps, so analyze again after
  the data changes a lot.  `Hash Join (…) or lookups up to N rows` decides
  when it runs: N or fewer right rows look the left table up by its index.
- `ANALYZE QUERY <query | UPDATE | DELETE>` lints a statement without
  running it: full scans an index would serve (with the `CREATE INDEX`),
  indexed columns hidden in functions, foreign keys without an index,
  cartesian products, `NOT IN` over a nullable column.
- `nc_catalog.statements`: the statements run, normalized (constants as
  `$n`), with calls, times and rows; `nc_catalog.index_advice`: the
  indexes they would have used.

## Common error codes

`42703` unknown column · `42P01` unknown table · `42883` unknown function
or no such operator for these types (cast) · `42601` syntax · `42804` type
mismatch · `22P02` bad input for a type · `22003` out of range · `22012`
division by zero · `23502` NULL in NOT NULL · `23505` duplicate key ·
`23503` foreign key · `55P03` row held by another (`NOWAIT`) · `23514` CHECK · `42501` no privilege · `25P02` failed
transaction (ROLLBACK) · `25006` read-only · `40001` conflict (retry) ·
`57014` statement timeout · `0A000` not supported · `3D000` no such
database (branch) · `42P04` the branch exists.
