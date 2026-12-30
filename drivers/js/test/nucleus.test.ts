// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The JS/TS driver against a running nucleus server (NUCLEUS_HOST,
// NUCLEUS_PORT; scripts/driver-tests.sh starts one) — or, given
// NUCLEUS_URL, whatever that connection string names: "file:<dir>" runs
// the same tests on a database in this process (the embedded edition);
// "wasm:file:<name>" or "wasm::memory:" on the edition in WebAssembly,
// through the browser's entry (its storage in NUCLEUS_POOL);
// "ws://nucleus:nucleus@127.0.0.1:20039/ncp" a server's `web` front end,
// over a WebSocket ("wasm:ws://…": through the browser's entry), or
// "http://…/ncp" over HTTP, a request at a time.

import { test } from "node:test";
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";

import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { ColumnKey, Cidr, connect as connectNode, ROLE_PRIMARY, ROLE_REPLICA, parseTarget, Decimal, Inet, Interval, Json, NucleusError, SparseVector, Time } from "../src/index.ts";
import type { ConnectOptions, Value } from "../src/index.ts";

const options = {
  host: process.env.NUCLEUS_HOST ?? "127.0.0.1",
  port: Number(process.env.NUCLEUS_PORT ?? 20035),
};
const given = process.env.NUCLEUS_URL;
const wasm = given?.startsWith("wasm:") === true;
const url = wasm ? given!.slice(5) : given;
const connectTo = (wasm ? (await import("../src/browser.ts")).connect : connectNode) as typeof connectNode;
// A server is reached over TCP (nucleus://), a WebSocket (ws://, wss://) or
// HTTP (http://, https://).
const embedded = url !== undefined && !/^(nucleus|wss?|https?):\/\//.test(url);
const connect = (o: ConnectOptions) => {
  if (url === undefined) return connectTo(o);
  const { host: _host, port: _port, ...rest } = o;
  return connectTo(url, rest);
};
// Over the web front end, TLS is the URL's (wss://, https://) and there is
// no socket path.
const overWeb = url !== undefined && /^(wss?|https?):\/\//.test(url) && "over the web front end (TLS is the URL's)";
// Over HTTP each request is a session of its own: no transaction across
// requests, no live query, no key presented for later.
const overHttp = url !== undefined && /^https?:\/\//.test(url) && "over HTTP each request is a session of its own";
// Logins: a database in the process has none.
const loginSkip = embedded && "a database in the process has no login";
const table = () => `js_${randomBytes(4).toString("hex")}`;

const longQuery = `SELECT count(*) FROM generate_series(1, 100000) a, generate_series(1, 100000) b
  WHERE a.a + b.b = -1`;

const noCancel = process.env.NUCLEUS_NO_CANCEL !== undefined && "a server from before protocol 17";

test("a statement is cancelled, and that one alone", { skip: overHttp || noCancel }, async () => {
  const db = await connect(options);
  const is57014 = (e: NucleusError) => e.code === "57014";
  // (In WebAssembly a statement runs on the caller's own thread: nothing
  // can cancel it while it runs.)
  if (!(wasm && embedded)) {
    const running = new AbortController();
    setTimeout(() => running.abort(), 200);
    await assert.rejects(db.query(longQuery, [], { signal: running.signal }), is57014);
  }
  assert.equal((await db.query("SELECT 1")).rows.length, 1);
  // One that waits its turn is not sent; those around it run.
  const waiting = new AbortController();
  const before = db.query("SELECT 1");
  const refused = db.query("SELECT 2", [], { signal: waiting.signal });
  const after = db.query("SELECT 3");
  waiting.abort();
  await assert.rejects(refused, is57014);
  assert.equal((await before).rows.length + (await after).rows.length, 2);
  // Late: nothing, not the statement that runs then.
  const late = new AbortController();
  await db.query("SELECT 1", [], { signal: late.signal });
  const next = db.query("SELECT count(*) FROM generate_series(1, 1000) a, generate_series(1, 1000) b");
  late.abort();
  assert.equal(Number((await next).rows[0][0]), 1_000_000);
  await db.close();
});

test("types both ways", async () => {
  const db = await connect(options);
  const t = table();
  await db.query(`CREATE TABLE ${t} (id INT PRIMARY KEY, b BOOLEAN, f FLOAT, s TEXT, n NUMERIC(10, 2),
    d DATE, tz TIMESTAMPTZ, iv INTERVAL, tags TEXT[], big BIGINT)`);
  const when = new Date(Date.UTC(2024, 2, 10, 12, 0, 0, 250));
  const row = [1, true, 0.5, "héllo", Decimal.parse("123.45"), new Date(Date.UTC(2024, 1, 29)),
    when, new Interval(1, 2, 3_000_000n), ["a", null, "c"], 2n ** 62n];
  const r = await db.query(`INSERT INTO ${t} VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)`, row);
  assert.equal(r.command, "INSERT");
  assert.equal(r.count, 1);
  const got = await db.query(`SELECT * FROM ${t}`);
  assert.deepEqual(got.columns.map((c) => c.type),
    ["integer", "boolean", "double precision", "text", "numeric", "date", "timestamptz", "interval", "text[]", "bigint"]);
  const v = got.rows[0];
  assert.deepEqual(v.slice(0, 4), [1, true, 0.5, "héllo"]);
  assert.equal(String(v[4]), "123.45");
  assert.equal((v[5] as Date).toISOString(), "2024-02-29T00:00:00.000Z");
  assert.equal((v[6] as Date).getTime(), when.getTime());
  assert.deepEqual(v[7], new Interval(1, 2, 3_000_000n));
  assert.deepEqual(v[8], ["a", null, "c"]);
  assert.equal(v[9], 2n ** 62n);
  // Exact decimals, NULL, and text parameters parsed where needed.
  const sums = await db.query("SELECT 1.50 + 1, NULL, $1 + 1", ["41"]);
  assert.equal(String(sums.rows[0][0]), "2.50");
  assert.equal(sums.rows[0][1], null);
  assert.equal(sums.rows[0][2], 42);
  assert.deepEqual(got.records()[0].s, "héllo");
  await db.close();
});

test("core types", async () => {
  const db = await connect(options);
  const t = table();
  const mood = `${t}_mood`;
  await db.query(`CREATE TYPE ${mood} AS ENUM ('sad', 'happy')`);
  await db.query(`CREATE TABLE ${t} (s SMALLINT, i INTEGER, r REAL, b BYTEA, tm TIME, ch CHAR(3),
    ip INET, net CIDR, m ${mood})`);
  const row = [-2, 70000, 0.1, Buffer.from([0, 255]), Time.parse("12:34:56.5"), "ab ",
    Inet.parse("10.1.2.3/8"), Cidr.parse("2001:db8::/32"), "happy"];
  await db.query(`INSERT INTO ${t} VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)`, row);
  const got = await db.query(`SELECT * FROM ${t}`);
  assert.deepEqual(got.columns.map((c) => c.type),
    ["smallint", "integer", "real", "bytea", "time", "character", "inet", "cidr", mood]);
  assert.deepEqual(got.rows[0], row);
  assert.deepEqual([0, 1, 2, 4, 5, 6, 7, 8].map((i) => String(got.rows[0][i])),
    ["-2", "70000", "0.1", "12:34:56.5", "ab ", "10.1.2.3/8", "2001:db8::/32", "happy"]);
  assert.equal(String(Inet.parse("::ffff:1.2.3.4")), "::ffff:1.2.3.4");
  assert.equal(String(Inet.parse("0:0:0:1:0:0:0:1")), "::1:0:0:0:1");
  const n = await db.query(`SELECT count(*) FROM ${t} WHERE b = $1 AND ip <<= $2`,
    [new Uint8Array([0, 255]), Cidr.parse("10.0.0.0/8")]);
  assert.deepEqual(n.rows, [[1]]);
  await db.close();
});

test("uuid", async () => {
  const db = await connect(options);
  const t = table();
  const u = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
  await db.query(`CREATE TABLE ${t} (id UUID PRIMARY KEY, n INT)`);
  await db.query(`INSERT INTO ${t} VALUES ($1, 1)`, [u.toUpperCase()]);
  const r = await db.query(`SELECT id, gen_random_uuid() FROM ${t}`);
  assert.equal(r.columns[0].type, "uuid");
  assert.equal(r.rows[0][0], u);
  assert.match(r.rows[0][1] as string, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  assert.deepEqual((await db.query(`SELECT n FROM ${t} WHERE id = $1`, [u])).rows, [[1]]);
  await db.close();
});

test("json", async () => {
  const db = await connect(options);
  const t = table();
  await db.query(`CREATE TABLE ${t} (id INT PRIMARY KEY, doc JSON)`);
  await db.executeMany(`INSERT INTO ${t} VALUES ($1, $2)`, [
    [1, { name: "Ann", tags: ["a", "b"], n: 2.5 }],
    [2, new Json([1, "two", null])],
    [3, new Json("just text")],
    [4, null],
  ]);
  const r = await db.query(`SELECT doc, doc::text FROM ${t} ORDER BY id`);
  assert.equal(r.columns[0].type, "json");
  assert.deepEqual(
    r.rows.map((x) => x[0]),
    [{ name: "Ann", tags: ["a", "b"], n: 2.5 }, [1, "two", null], "just text", null],
  );
  assert.equal(r.rows[0][1], '{"n": 2.5, "name": "Ann", "tags": ["a", "b"]}');
  await assert.rejects(db.query("SELECT '{bad'::json"), (e: NucleusError) => e.code === "22P02");
  for await (const b of await db.batches(`SELECT doc FROM ${t} ORDER BY id`)) {
    assert.deepEqual(b.column("doc").get(1), [1, "two", null]);
  }
  await db.close();
});

test("arrays of json and uuid", async (x) => {
  const db = await connect(options);
  const t = table();
  const u = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
  try {
    await db.query("SELECT ARRAY['1'::json]");
  } catch (e) {
    assert.equal((e as NucleusError).code, "0A000");
    await db.close();
    return x.skip("arrays of json came with 0.5.0");
  }
  await db.query(`CREATE TABLE ${t} (id INT PRIMARY KEY, docs JSON[], ids UUID[])`);
  await db.query(`INSERT INTO ${t} VALUES (1, $1, $2), (2, NULL, '{}')`, [
    [{ a: [1, "x"] }, null, new Json("two"), new Json([3])],
    [u, null],
  ]);
  const want = [
    [[{ a: [1, "x"] }, null, "two", [3]], [u, null]],
    [null, []],
  ];
  assert.deepEqual((await db.query(`SELECT docs, ids FROM ${t} ORDER BY id`)).rows, want);
  for await (const b of await db.batches(`SELECT docs, ids FROM ${t} ORDER BY id`)) {
    assert.deepEqual(b.column("docs").get(0), want[0][0]);
    assert.deepEqual(b.column("ids").get(0), want[0][1]);
  }
  await db.close();
});

test("vector", async () => {
  const db = await connect(options);
  const t = table();
  await db.query(`CREATE TABLE ${t} (id INT PRIMARY KEY, v vector(3))`);
  const rows: Value[][] = [
    [1, new Float32Array([1, 2, 3])],
    [2, new Float32Array([4, 6, 3])],
    [3, new Float32Array([1, 2, 3.5])],
    [4, null],
  ];
  assert.equal(await db.executeMany(`INSERT INTO ${t} VALUES ($1, $2)`, rows), 4);
  const q = `SELECT id, v FROM ${t} WHERE v IS NOT NULL ORDER BY v <-> $1 LIMIT 2`;
  const r = await db.query(q, [new Float32Array([1, 2, 3.4])]);
  assert.equal(r.columns[1].type, "vector");
  assert.deepEqual(
    r.rows.map((x) => x[0]),
    [3, 1],
  );
  assert.deepEqual(r.rows[1][1], new Float32Array([1, 2, 3]));
  // The same values in batches.
  for await (const b of await db.batches(`SELECT v FROM ${t} ORDER BY id`)) {
    assert.deepEqual(b.column("v").get(2), new Float32Array([1, 2, 3.5]));
    assert.ok(b.column("v").isNull(3));
  }
  assert.equal(await db.load(t, { id: [5, 6], v: [new Float32Array([0, 0, 1]), new Float32Array([0, 1, 0])] }), 2);
  assert.deepEqual((await db.query(`SELECT id FROM ${t} WHERE v <-> '[0,0,1]' < 1.5 ORDER BY id`)).rows, [[5], [6]]);
  await assert.rejects(db.query(`INSERT INTO ${t} VALUES (7, $1)`, [new Float32Array([1, 2])]), (e: NucleusError) => e.code === "22000");
  await db.close();
});

test("memory", async () => {
  const db = await connect(options);
  const t = table();
  await db.query(`CREATE MODEL ${t}_h USING hashing WITH (dimensions = 64)`);
  await db.query(`CREATE MEMORY STORE ${t} USING ${t}_h WITH (merge = 0.99)`);
  await db.query("SET embedding.pending = wait");
  const a = await db.remember(t, "u1", "likes green tea", { kind: "preference", confidence: 0.6 });
  assert.equal(a.action, "inserted");
  assert.deepEqual(await db.remember(t, "u1", "likes green tea"), { id: a.id, action: "merged" });
  await db.remember(t, "u1", "lives in Budapest", { source: "chat" });
  await db.remember(t, "u1", "a one-off code", { expires: new Date(Date.now() - 60_000) });
  await db.remember(t, "u1", "meeting on Friday", { expires: "1 day" });
  const old = (await db.recall(t, "u1", "Budapest", 1))[0].id as string;
  assert.equal((await db.remember(t, "u1", "lives in Szeged", { replaces: old })).action, "replaced");
  const found = await db.recall(t, "u1", "where does the user live");
  assert.deepEqual(found.map((m) => m.content).sort(), ["likes green tea", "lives in Szeged", "meeting on Friday"]);
  const tea = found.find((m) => m.content === "likes green tea")!;
  assert.deepEqual([tea.id, tea.kind, tea.seen], [a.id, "preference", 2]);
  assert.deepEqual(await db.recall(t, "u2", "tea"), []);
  assert.equal(await db.forget(t, a.id), true);
  assert.equal(await db.forget(t, a.id), false);
  assert.equal((await db.recall(t, "u1", "tea", 1)).length, 1);
  await db.remember(t, `${t}-s`, "a secret of hers");
  await db.remember(t, `${t}-s`, "another one");
  const e = await db.forgetSubject(`${t}-s`);
  assert.equal(e.rows, 2);
  assert.equal(e.scrubbed, true);
  assert.equal(e.found, 0);
  const r = await db.query("SELECT rows FROM nc_catalog.erasures WHERE erasure = $1", [e.erasure]);
  assert.equal(Number(r.rows[0][0]), 2);
  await db.query(`DROP TABLE ${t}`);
  await db.query(`DROP MODEL ${t}_h`);
  await db.close();
});

test("sparsevec", async () => {
  const db = await connect(options);
  const t = table();
  await db.query(`CREATE TABLE ${t} (id INT PRIMARY KEY, v sparsevec(100000))`);
  const a = SparseVector.of({ 0: 1, 99999: 2 }, 100000);
  const rows: Value[][] = [
    [1, a],
    [2, SparseVector.of(new Map([[5, -3.5]]), 100000)],
    [3, null],
  ];
  assert.equal(await db.executeMany(`INSERT INTO ${t} VALUES ($1, $2)`, rows), 3);
  const q = `SELECT id, v FROM ${t} WHERE v IS NOT NULL ORDER BY v <-> $1 LIMIT 1`;
  const r = await db.query(q, [new SparseVector(100000, [0, 99999], [1, 2.5])]);
  assert.equal(r.columns[1].type, "sparsevec");
  assert.equal(r.rows[0][0], 1);
  assert.deepEqual(r.rows[0][1], a);
  assert.equal(String(r.rows[0][1]), "{1:1,100000:2}/100000");
  for await (const b of await db.batches(`SELECT v FROM ${t} ORDER BY id`)) {
    assert.deepEqual(b.column("v").get(1), new SparseVector(100000, [5], [-3.5]));
    assert.ok(b.column("v").isNull(2));
  }
  // A position past the dimensions: the server's check refuses it.
  await assert.rejects(db.query(`INSERT INTO ${t} VALUES (7, $1)`, [new SparseVector(3, [3], [1])]), (e: NucleusError) => e.code === "22000");
  await db.close();
});

test("encrypted columns", async () => {
  // The format's vectors, shared by every driver (nucleus PLAN.md §M14.30
  // K5), then a column through the database.
  // (Beside the driver in its own repository, nucleus-js; in nucleus's,
  // drivers/ holds it.)
  const vectors =
    process.env.NUCLEUS_VECTORS ??
    ["../encrypted-columns.txt", "../../encrypted-columns.txt"]
      .map((p) => new URL(p, import.meta.url))
      .find((u) => existsSync(u))!;
  const text = readFileSync(vectors, "utf8");
  const lines = text.split("\n").filter((l) => l !== "" && !l.startsWith("#")).map((l) => l.split(" "));
  const master = Buffer.from(lines[0][1], "hex");
  for (const [name, kind, raw, nonce, sealed, index] of lines.slice(1)) {
    const value = raw === "-" ? "" : raw;
    const v = kind === "bytes" ? Buffer.from(value, "hex") : kind === "text" ? Buffer.from(value, "hex").toString("utf8") : BigInt(value);
    const k = await ColumnKey.create(master, name);
    assert.equal(k.encrypt(v, Buffer.from(nonce, "hex")).toString("hex"), sealed, name);
    assert.equal((await k.blindIndex(v)).toString("hex"), index, name);
    const back = k.decrypt(Buffer.from(sealed, "hex"));
    assert.deepEqual(typeof back === "number" ? BigInt(back) : back, v);
  }
  const email = await ColumnKey.create(Buffer.alloc(32, 0x5a), "users.email");
  const balance = await ColumnKey.create(Buffer.alloc(32, 0x5a), "users.balance");
  const phone = await ColumnKey.create(Buffer.alloc(32, 0x5a), "users.phone");
  assert.throws(() => phone.decrypt(email.encrypt("x")), TypeError);
  const db = await connect(options);
  const t = table();
  await db.query(`CREATE TABLE ${t} (id BIGINT PRIMARY KEY, email BYTEA, email_index BYTEA, balance BYTEA)`);
  for (const [i, who, money] of [[1, "ann@example.com", 100], [2, "bob@example.com", -5], [3, "ann@example.com", 7]] as const) {
    await db.query(`INSERT INTO ${t} VALUES ($1, $2, $3, $4)`, [i, email.encrypt(who), await email.blindIndex(who), balance.encrypt(money)]);
  }
  const { rows } = await db.query(`SELECT id, email, balance FROM ${t} WHERE email_index = $1 ORDER BY id`, [
    await email.blindIndex("ann@example.com"),
  ]);
  assert.deepEqual(
    rows.map((r) => [r[0], email.decrypt(r[1] as Buffer), balance.decrypt(r[2] as Buffer)]),
    [[1, "ann@example.com", 100], [3, "ann@example.com", 7]],
  );
  await db.close();
});

test("a subject's key", { skip: overHttp }, async (t) => {
  // A sealed table's rows of a subject whose key its user holds open only
  // for a session that presents it (the k message, protocol 8).
  const name = table();
  const who = `js-${randomBytes(4).toString("hex")}`;
  const secret = Uint8Array.from({ length: 32 }, (_, i) => i);
  const admin = await connect(options);
  const other = await connect(options);
  try {
    await admin.query(`CREATE TABLE ${name} (id INT PRIMARY KEY, owner TEXT, body TEXT) WITH (storage = sealed)`);
    await admin.query(`ALTER TABLE ${name} SET SUBJECT (owner)`);
    await admin.query(`INSERT INTO ${name} VALUES (1, $1, 'held')`, [who]);
    await admin.holdSubjectKey(who, secret);
  } catch (e) {
    if ((e as NucleusError).code === "55000") {
      t.skip("no store of subject keys here");
      await admin.close();
      await other.close();
      return;
    }
    throw e;
  }
  await assert.rejects(other.query(`SELECT body FROM ${name}`), (e: NucleusError) => e.code === "28000");
  await assert.rejects(other.presentSubjectKey(who, new Uint8Array(32).fill(1)), (e: NucleusError) => e.code === "28000");
  await other.presentSubjectKey(who, secret);
  assert.deepEqual((await other.query(`SELECT body FROM ${name}`)).rows, [["held"]]);
  await admin.close();
  await other.close();
});

test("errors", async () => {
  const db = await connect(options);
  await assert.rejects(db.query("SELECT * FROM nosuch"), (e: NucleusError) => e.code === "42P01");
  await assert.rejects(db.query("SELECT 1 / 0"), (e: NucleusError) => e.code === "22012");
  const t = table();
  await db.query(`CREATE TABLE ${t} (id INT PRIMARY KEY)`);
  await db.query(`INSERT INTO ${t} VALUES (1)`);
  await assert.rejects(db.query(`INSERT INTO ${t} VALUES (1)`), (e: NucleusError) => e.code === "23505");
  // What to do about it: the hint (protocol version 5).
  await assert.rejects(db.query(`SELECT ib FROM ${t}`), (e: NucleusError) => e.hint === 'Perhaps you meant column "id".');
  await assert.rejects(db.query("SELECT 'x'::integer"), (e: NucleusError) => e.hint === null);
  assert.equal((await db.queryAll("SELECT 1; SELECT 2")).length, 2);
  // Queries issued together run one after another.
  const all = await Promise.all([1, 2, 3].map((i) => db.query("SELECT $1", [i])));
  assert.deepEqual(all.map((r) => r.rows[0][0]), [1, 2, 3]);
  await db.close();
});

test("statements nested too deep", async () => {
  const db = await connect(options);
  // Fails with 54001, the session (and the server) going on.
  const deep = 50_000;
  await assert.rejects(db.query(`SELECT ${"(".repeat(deep)}1${")".repeat(deep)}`), (e: NucleusError) => e.code === "54001");
  const or = "SELECT 1 WHERE " + Array(deep).fill("1=0").join(" OR ");
  await assert.rejects(db.query(or), (e: NucleusError) => e.code === "54001");
  // 400 levels run everywhere (WebAssembly's limit is 500, a server's 1000).
  assert.deepEqual((await db.query(`SELECT ${"(".repeat(400)}7${")".repeat(400)}`)).rows, [[7]]);
  assert.deepEqual((await db.query(`SELECT ${"CASE WHEN true THEN ".repeat(400)}1${" END".repeat(400)}`)).rows, [[1]]);
  await db.close();
});

test("streams", { skip: overHttp }, async () => {
  // A stream appended, a group's batches processed exactly once with their
  // work, waits (protocol 10).
  const db = await connect(options);
  const t = table();
  await db.query("CREATE STREAM " + t + " (name TEXT NOT NULL, n INT)");
  await db.query("CREATE TABLE " + t + "_done (seq BIGINT PRIMARY KEY, name TEXT)");
  const s = db.streamOf(t);
  assert.equal(await s.wait(0, 20), 0);
  for (let i = 0; i < 5; i++) await s.append({ name: "job" + i, n: i });
  assert.equal(await s.wait(0, 20), 5);
  const done: number[] = [];
  const work = async (entries: Record<string, Value>[]) => {
    for (const e of entries) {
      await db.query("INSERT INTO " + t + "_done VALUES ($1, $2)", [e.seq, e.name]);
      done.push(Number(e.seq));
    }
  };
  assert.equal(await s.process("workers", work, { limit: 3 }), 3);
  assert.equal(await s.process("workers", work, { limit: 3 }), 2);
  assert.equal(await s.process("workers", work, { limit: 3, timeoutMs: 20 }), 0);
  assert.deepEqual(done, [1, 2, 3, 4, 5]);
  assert.equal(await s.position("workers"), 5);
  // The work failing: all rolled back, the error thrown.
  await s.append({ name: "bad" });
  await assert.rejects(
    s.process("workers", async () => {
      await db.query("INSERT INTO " + t + "_done VALUES (99, 'x')");
      throw new Error("the work failed");
    }),
    /the work failed/,
  );
  assert.equal(db.status, "idle");
  assert.equal(await s.position("workers"), 5);
  assert.equal(Number((await db.query("SELECT count(*) FROM " + t + "_done")).rows[0][0]), 5);
  // consume in the caller's transaction; another group apart.
  await db.query("BEGIN");
  assert.deepEqual(
    (await s.consume("audit", 2)).map((e) => Number(e.n)),
    [0, 1],
  );
  await db.query("ROLLBACK");
  assert.equal(await s.position("audit"), 0);
  await assert.rejects(db.waitStream("js_nosuch", 0, 10), (e: NucleusError) => e.code === "42P01");
  await db.close();
});

test("queues", { skip: overHttp }, async () => {
  // Tasks added, a priority first, taken under a lease, finished with
  // their work, failed into a retry and a dead letter; process doing each
  // once.
  const db = await connect(options);
  const t = table();
  await db.query("CREATE QUEUE " + t + " (kind TEXT NOT NULL) WITH (max_attempts = 2, backoff = '1 millisecond')");
  await db.query("CREATE TABLE " + t + "_worked (id BIGINT PRIMARY KEY, kind TEXT)");
  const q = db.queueOf(t);
  const first = await q.add({ kind: "one" });
  const urgent = await q.add({ kind: "urgent", priority: -1 });
  const [task] = await q.take(1, 60_000);
  assert.deepEqual([Number(task.id), Number(task.attempt), task.kind], [urgent, 1, "urgent"]);
  await q.finish(task);
  const [next] = await q.take(5);
  assert.equal(Number(next.id), first);
  assert.equal(await q.fail(next, "try later", 0), "retry");
  const [again] = await q.take();
  assert.equal(Number(again.attempt), 2);
  await assert.rejects(q.finish(next), (e: NucleusError) => e.code === "55000");
  assert.equal(await q.fail(again), "dead");
  for (let i = 0; i < 6; i++) await q.add({ kind: i === 2 ? "bad" : "t" + i });
  const work = async (task: Record<string, Value>) => {
    await db.query("INSERT INTO " + t + "_worked VALUES ($1, $2)", [task.id, task.kind]);
    if (task.kind === "bad") throw new Error("bad work");
  };
  let finished = 0;
  for (let i = 0; i < 200; i++) {
    if (Number((await db.query("SELECT count(*) FROM " + t)).rows[0][0]) === 0) break;
    finished += await q.process(work, { limit: 4 });
    await new Promise((r) => setTimeout(r, 2));
  }
  assert.equal(finished, 5);
  assert.equal(Number((await db.query("SELECT count(*) FROM " + t + "_worked")).rows[0][0]), 5);
  assert.deepEqual(
    (await db.query("SELECT kind, attempts, error FROM " + t + "_dead ORDER BY seq")).rows.map((r) => [
      r[0],
      Number(r[1]),
      r[2],
    ]),
    [
      ["one", 2, "failed on attempt 2"],
      ["bad", 2, "bad work"],
    ],
  );
  await assert.rejects(db.queueOf("js_nosuch").take(), (e: NucleusError) => e.code === "42P01");
  await db.close();
});

test("a queue's conflict runs the work again", { skip: (embedded && "one connection to a database in the process") || overHttp }, async () => {
  // A conflict at the commit runs the task's work again; the task is
  // finished once, the first try's writes gone.
  const db = await connect(options);
  const other = await connect(options);
  const t = table();
  await db.query("CREATE QUEUE " + t + " (kind TEXT)");
  await db.query("CREATE TABLE " + t + "_count (id INT PRIMARY KEY, n INT)");
  await db.query("INSERT INTO " + t + "_count VALUES (1, 0)");
  const q = db.queueOf(t);
  await q.add({ kind: "counted" });
  const tries: number[] = [];
  const finished = await q.process(async (task) => {
    tries.push(Number(task.attempt));
    await db.query("UPDATE " + t + "_count SET n = n + 1 WHERE id = 1");
    if (tries.length === 1) await other.query("UPDATE " + t + "_count SET n = n + 100 WHERE id = 1");
  });
  assert.equal(finished, 1);
  assert.deepEqual(tries, [1, 1]);
  assert.equal(Number((await db.query("SELECT n FROM " + t + "_count")).rows[0][0]), 101);
  assert.equal(Number((await db.query("SELECT count(*) FROM " + t)).rows[0][0]), 0);
  await other.close();
  await db.close();
});

test("live queries", { skip: overHttp }, async () => {
  // A subscription's result kept as commits change it (DOCS.md 8.47).
  const db = await connect(options);
  const t = table();
  await db.query("CREATE TABLE " + t + " (id INT PRIMARY KEY, title TEXT, done BOOLEAN)");
  await db.query("INSERT INTO " + t + " VALUES (1, 'a', false), (2, 'b', true)");
  const s = await db.subscribe("SELECT id, title FROM " + t + " WHERE done = $1 ORDER BY id", [false]);
  assert.deepEqual(
    s.columns.map((c) => c.name),
    ["id", "title"],
  );
  assert.deepEqual(s.rows, [[1, "a"]]);
  assert.deepEqual(s.records(), [{ id: 1, title: "a" }]);
  const first = s.at;
  assert.deepEqual(await s.changes(), []);
  await db.query("INSERT INTO " + t + " VALUES (3, 'c', false)");
  await db.query("UPDATE " + t + " SET title = 'A' WHERE id = 1");
  const got = await s.changes(1000);
  assert.ok(got.some((c) => c.diff === -1 && c.row[1] === "a"));
  assert.ok(got.some((c) => c.diff === 1 && c.row[1] === "A"));
  assert.deepEqual(
    [...s.rows].sort((x, y) => Number(x[0]) - Number(y[0])),
    [
      [1, "A"],
      [3, "c"],
    ],
  );
  assert.ok(s.at > first);
  await s.close();
  await assert.rejects(db.query("CHANGES " + s.name), (e: NucleusError) => e.code === "42704");
  await db.close();
});

test("a live query wakes on another session's commit", { skip: (embedded && "one connection to a database in the process") || overHttp }, async () => {
  const db = await connect(options);
  const w = await connect(options);
  const t = table();
  await db.query("CREATE TABLE " + t + " (id INT PRIMARY KEY)");
  const s = await db.subscribe("SELECT count(*) FROM " + t);
  assert.equal(Number(s.rows[0][0]), 0);
  const began = Date.now();
  setTimeout(() => void w.query("INSERT INTO " + t + " VALUES (1)"), 50);
  const got = await s.changes(10000);
  assert.ok(Date.now() - began < 10000);
  assert.deepEqual(
    got.map((c) => [c.diff, Number(c.row[0])]),
    [
      [-1, 0],
      [1, 1],
    ],
  );
  await s.close();
  await w.close();
  await db.close();
});

test("a stream's wait wakes on a commit", { skip: embedded && "one connection to a database in the process" }, async () => {
  const db = await connect(options);
  const w = await connect(options);
  const t = table();
  await db.query("CREATE STREAM " + t + " (n INT)");
  const began = Date.now();
  const waited = w.waitStream(t, 0, 20000);
  await new Promise((r) => setTimeout(r, 50));
  await db.streamOf(t).append({ n: 1 });
  assert.equal(await waited, 1);
  assert.ok(Date.now() - began < 10000);
  await w.close();
  await db.close();
});

test("documents", async () => {
  // A collection's documents by MongoDB's requests (protocol 9).
  const db = await connect(options);
  const t = table();
  await db.query(`CREATE COLLECTION ${t}`);
  await db.query(`CREATE TABLE ${t}_audit (n INT)`);
  const p = db.collection(t);
  assert.equal(await p.insertOne({ _id: 1, name: "ann", age: 34 }), 1);
  assert.deepEqual(
    await p.insertMany([
      { _id: 2, name: "bob", age: 25, tags: ["x"] },
      { _id: 3, name: "cy", age: 40 },
    ]),
    [2, 3],
  );
  assert.deepEqual(await p.find({ age: { $gte: 25 } }, { projection: { name: 1, _id: 0 }, sort: { age: -1 }, skip: 1, limit: 1 }), [
    { name: "ann" },
  ]);
  assert.deepEqual(await p.find({}, { sort: [["age", 1]], projection: { _id: 1 } }), [{ _id: 2 }, { _id: 1 }, { _id: 3 }]);
  assert.equal(await p.countDocuments({ age: { $gt: 30 } }), 2);
  assert.deepEqual(await p.updateMany({}, { $max: { age: 30 } }), { matched: 3, modified: 1, upsertedId: null });
  const u = await p.updateOne({ name: "dan" }, { $set: { age: 5 } }, { upsert: true });
  assert.equal(u.matched + u.modified, 0);
  assert.notEqual(u.upsertedId, null);
  assert.deepEqual(await p.replaceOne({ _id: 3 }, { name: "cyrus" }), { matched: 1, modified: 1, upsertedId: null });
  assert.deepEqual(await p.findOne({ _id: 3 }), { _id: 3, name: "cyrus" });
  // An update needs operators; a replacement has none.
  await assert.rejects(p.updateOne({}, { name: "x" }), (e: NucleusError) => e.code === "22023");
  await assert.rejects(p.replaceOne({}, { $set: { a: 1 } }), (e: NucleusError) => e.code === "22023");
  assert.equal(await p.deleteOne({ age: { $gte: 30 } }), 1);
  assert.equal(await p.deleteMany({}), 3);
  // In a transaction with a table: rolled back, then committed (not over
  // HTTP: a transaction there is one request's).
  for (const commit of overHttp ? [] : [false, true]) {
    await db.query("BEGIN");
    await db.query(`INSERT INTO ${t}_audit VALUES (1)`);
    await p.insertOne({ _id: 9 });
    await db.query(commit ? "COMMIT" : "ROLLBACK");
    assert.equal(await p.countDocuments({}), commit ? 1 : 0);
    assert.equal(Number((await db.query(`SELECT count(*) FROM ${t}_audit`)).rows[0][0]), commit ? 1 : 0);
  }
  await assert.rejects(db.collection("js_nosuch").countDocuments({}), (e: NucleusError) => e.code === "42P01");
  await db.close();
});

test("transactions", { skip: overHttp }, async () => {
  const db = await connect(options);
  const t = table();
  await db.query(`CREATE TABLE ${t} (id INT PRIMARY KEY)`);
  await db.transaction(async (c) => {
    await c.query(`INSERT INTO ${t} VALUES (1)`);
    assert.equal(c.status, "transaction");
  });
  await assert.rejects(db.transaction(async (c) => {
    await c.query(`INSERT INTO ${t} VALUES (2)`);
    throw new Error("roll back");
  }));
  assert.equal(db.status, "idle");
  assert.deepEqual((await db.query(`SELECT id FROM ${t}`)).rows, [[1]]);
  await db.close();
});

test("streams", async () => {
  const db = await connect(options);
  const big = "SELECT a, b FROM generate_series(1, 100000) a, generate_series(1, 100000) b";
  // Ten billion rows: only what is read is produced (not in WebAssembly
  // or over HTTP: a session there runs its statement through, its result
  // bounded).
  if (!wasm && !overHttp) {
    const s = await db.stream(big, [], { fetch: 500 });
    assert.deepEqual(s.columns.map((c) => c.name), ["a", "b"]);
    let i = 0;
    for await (const _row of s) {
      if (++i === 1201) break;
    }
    assert.equal(s.count, 1500);
  }
  assert.deepEqual((await db.query("SELECT 1")).rows, [[1]]);
  const all = await db.stream("SELECT i FROM generate_series(1, 2500) i", [], { fetch: 100 });
  let n = 0;
  for await (const _row of all) n++;
  assert.equal(n, 2500);
  assert.equal(all.command, "SELECT");
  assert.equal(all.count, 2500);
  // An error before the first row rejects at once; after rows, from the
  // iteration.
  await assert.rejects(db.stream("SELECT nope"), (e: NucleusError) => e.code === "42703");
  const got: Value[][] = [];
  await assert.rejects(
    (async () => {
      for await (const row of await db.stream("SELECT 1 / (300 - i) FROM generate_series(1, 400) i", [], { fetch: 64 })) got.push(row);
    })(),
    (e: NucleusError) => e.code === "22012",
  );
  assert.equal(got.length, 299);
  // A stream left unread is closed by the next statement.  (Over HTTP the
  // whole result comes in the reply, so the ten billion rows would be
  // sent up to the reply's bound, 256 MB: not there either.)
  const unread = await db.stream(wasm || overHttp ? "SELECT i FROM generate_series(1, 100000) i" : big);
  assert.deepEqual((await db.query("SELECT 2")).rows, [[2]]);
  // Read after that, it throws: not an end that looks like its last row.
  await assert.rejects(unread.next(), /another statement ran on its connection/);
  await assert.rejects(db.stream("SELECT 1; SELECT 2"), (e: NucleusError) => e.code === "42601");
  assert.equal(db.status, "idle");
  await db.close();
});

test("columnar batches", async () => {
  const db = await connect(options);
  const t = table();
  await db.query(`CREATE TABLE ${t} (id INT PRIMARY KEY, b BOOLEAN, s SMALLINT, big BIGINT, r REAL, f FLOAT,
    n NUMERIC(10, 2), tx TEXT, ch CHAR(3), bt BYTEA, d DATE, tm TIME, ts TIMESTAMP, tz TIMESTAMPTZ,
    iv INTERVAL, u UUID, ip INET, net CIDR, arr INT[])`);
  await db.query(`INSERT INTO ${t} SELECT i, i % 2 = 0, i::smallint, i * 1000000000000, i / 4.0, i / 8.0, i / 3.0,
    'v' || i, 'c' || (i % 10), decode('ff00', 'hex'), DATE '2024-01-01' + i, TIME '12:00' + i * INTERVAL '1 second',
    TIMESTAMP '2024-01-01' + i * INTERVAL '1 hour', TIMESTAMPTZ '2024-01-01 00:00Z' + i * INTERVAL '1 minute',
    i * INTERVAL '1 day', gen_random_uuid(), '10.0.0.1'::inet, '10.0.0.0/8'::cidr, ARRAY[i, NULL]
    FROM generate_series(1, 300) i`);
  await db.query(`UPDATE ${t} SET b = NULL, s = NULL, big = NULL, r = NULL, f = NULL, n = NULL, tx = NULL, ch = NULL,
    bt = NULL, d = NULL, tm = NULL, ts = NULL, tz = NULL, iv = NULL, u = NULL, ip = NULL, net = NULL, arr = NULL
    WHERE id % 3 = 0`);
  const sql = `SELECT * FROM ${t} ORDER BY id`;
  const want = (await db.query(sql)).rows;
  const got: Value[][] = [];
  const sizes: number[] = [];
  const bs = await db.batches(sql, [], { rows: 128 });
  for await (const b of bs) {
    sizes.push(b.rows);
    got.push(...b.toRows());
  }
  assert.deepEqual(sizes, [128, 128, 44]);
  assert.equal(bs.count, 300);
  assert.deepEqual(got, want);
  // Typed arrays, read in place.
  for await (const b of await db.batches(`SELECT id, big, f, tx FROM ${t} ORDER BY id`)) {
    const ids = b.column("id").values;
    assert.ok(ids instanceof Int32Array);
    assert.deepEqual([...ids.subarray(0, 3)], [1, 2, 3]);
    assert.ok(b.column("big").values instanceof BigInt64Array);
    assert.equal(b.column("big").values[3], 4_000_000_000_000n);
    assert.ok(b.column("f").isNull(2));
    assert.equal((b.column("f").values as Float64Array)[3], 0.5);
    assert.equal(b.column("tx").get(0), "v1");
  }
  // Empty: no batch; an error after batches rejects the iteration.
  let n = 0;
  for await (const _b of await db.batches(`SELECT * FROM ${t} WHERE false`)) n++;
  assert.equal(n, 0);
  await assert.rejects(
    (async () => {
      for await (const b of await db.batches("SELECT 1 / (250 - i) FROM generate_series(1, 400) i", [], { rows: 100 })) n += b.rows;
    })(),
    (e: NucleusError) => e.code === "22012",
  );
  assert.equal(n, 249);
  await db.close();
});

test("copy and load", async () => {
  const db = await connect(options);
  const t = table();
  await db.query(`CREATE TABLE ${t} (id INT PRIMARY KEY, name TEXT DEFAULT 'none', x FLOAT, big BIGINT,
    at TIMESTAMPTZ, n NUMERIC(8, 2), ok BOOLEAN, u UUID, tags TEXT[])`);
  assert.equal(await db.copy(`COPY ${t} (id, name) FROM STDIN`, "1\tann\n2\t\\N\n"), 2);
  assert.equal(await db.copy(`COPY ${t} (id, x) FROM STDIN WITH (FORMAT csv, HEADER)`, ["id,x\n3,", Buffer.from("1.5\n")]), 1);
  await assert.rejects(db.copy(`COPY ${t} (id) FROM STDIN`, "9\n1\n"), (e: NucleusError) => e.code === "23505" && e.message.includes("line 2"));
  const at = new Date(Date.UTC(2024, 0, 2, 3, 4));
  const u = "0b9e1d7c-2a4b-4c5d-8e6f-7a8b9c0d1e2f";
  assert.equal(await db.load(t, [[10, "x", 0.5, 7n, at, Decimal.parse("1.25"), true, u, ["a", null]], [11, null, null, null, null, null, null, null, null]]), 2);
  const got = (await db.query(`SELECT name, x, big, at, n, ok, u, tags FROM ${t} WHERE id = 10`)).rows[0];
  assert.deepEqual(got, ["x", 0.5, 7, at, Decimal.parse("1.25"), true, u, ["a", null]]);
  // Columns as typed arrays, sent as they are; some columns only.
  const ids = new Int32Array(50_000).map((_, i) => 100 + i);
  const xs = new Float64Array(50_000).map((_, i) => i / 2);
  assert.equal(await db.load(t, { id: ids, x: xs }), 50_000);
  assert.deepEqual((await db.query(`SELECT count(*), sum(x), min(name) FROM ${t} WHERE id >= 100`)).rows, [[50_000, (49_999 * 50_000) / 4, "none"]]);
  await assert.rejects(db.load(t, { id: [7], big: ["no"] }), (e: NucleusError) => e.message.includes('"big"'));
  await assert.rejects(db.load(t, { id: [2 ** 40] }), (e: NucleusError) => e.message.includes("out of range"));
  // A COPY without data, through a plain query, is refused.
  await assert.rejects(db.query(`COPY ${t} FROM STDIN`), (e: NucleusError) => e.code === "57014");
  assert.deepEqual((await db.query("SELECT 1")).rows, [[1]]);
  await db.close();
});

test("another database of the server", { skip: loginSkip }, async (context) => {
  const here = await connect(options);
  const shop = table();
  try {
    await here.query(`CREATE DATABASE ${shop}`);
  } catch (e) {
    assert.equal((e as NucleusError).code, "42601");
    await here.close();
    return context.skip("a server from before 0.5.0 has one database");
  }
  try {
    const there = await connect({ ...options, database: shop });
    assert.deepEqual((await there.query("SELECT current_database()")).rows, [[shop]]);
    await there.query("CREATE TABLE sold (name TEXT)");
    await there.query("INSERT INTO sold VALUES ('Tihany')");
    await assert.rejects(here.query("SELECT * FROM sold"), (e: NucleusError) => e.code === "42P01");
    await there.close();
    assert.deepEqual((await here.query(`SELECT name FROM ${shop}.public.sold`)).rows, [["Tihany"]]);
  } finally {
    await here.query(`DROP DATABASE ${shop} WITH (FORCE)`);
  }
  await here.close();
});

test("authentication", { skip: loginSkip }, async () => {
  await assert.rejects(connect({ ...options, password: "wrong" }), (e: NucleusError) => e.code === "28P01");
});

// A server that asks for the password and never proves it knows it
// (scripts/fake-server.py).
test("impostor", { skip: loginSkip || overWeb || (process.env.NUCLEUS_IMPOSTOR === undefined && "no impostor") }, async () => {
  const port = Number(process.env.NUCLEUS_IMPOSTOR);
  await assert.rejects(connect({ host: "127.0.0.1", port, password: "nucleus" }), /could not prove/);
});

test("directory", { skip: loginSkip || overWeb || (process.env.NUCLEUS_LDAP_USER === undefined && "the server has no directory") }, async () => {
  const user = process.env.NUCLEUS_LDAP_USER as string;
  const password = process.env.NUCLEUS_LDAP_PASSWORD as string;
  const tlsCa = process.env.NUCLEUS_TLS_CA as string;
  const db = await connect({ ...options, user, password, tlsCa });
  assert.equal((await db.query("SELECT current_user")).rows[0][0], user);
  await db.close();
  await assert.rejects(connect({ ...options, user, password: "wrong", tlsCa }));
  await assert.rejects(connect({ ...options, user, password }));
});

test("token", { skip: loginSkip || (process.env.NUCLEUS_TOKEN === undefined && "the server has no issuer") }, async () => {
  const db = await connect({ ...options, user: "", token: process.env.NUCLEUS_TOKEN });
  const r = await db.query("SELECT current_user, current_setting('nucleus.claims.tenant')");
  assert.deepEqual(r.rows[0], ["drivers_oidc", "acme"]);
  await db.close();
  await assert.rejects(connect({ ...options, token: "not.a.token" }), (e: NucleusError) => e.code === "28000");
});

test("tls", { skip: loginSkip || overWeb || (process.env.NUCLEUS_TLS_CA === undefined && "the server has no TLS") }, async () => {
  const ca = process.env.NUCLEUS_TLS_CA as string;
  const db = await connect({ ...options, tlsCa: ca });
  assert.equal((await db.query("SELECT 'over tls'")).rows[0][0], "over tls");
  await db.close();
  const unverified = await connect({ ...options, tls: true, tlsVerify: false });
  assert.equal((await unverified.query("SELECT 'ok'")).rows[0][0], "ok");
  await unverified.close();
  // The test CA is not among Node's.
  await assert.rejects(connect({ ...options, tls: true }));
  // A client certificate naming the user stands in for its password.
  if (process.env.NUCLEUS_TLS_CERT !== undefined) {
    const byCert = await connect({
      ...options,
      tlsCa: ca,
      tlsCert: process.env.NUCLEUS_TLS_CERT,
      tlsKey: process.env.NUCLEUS_TLS_KEY,
      password: "wrong",
    });
    assert.equal((await byCert.query("SELECT current_user")).rows[0][0], "nucleus");
    await byCert.close();
  }
});

test("a Unix socket", { skip: loginSkip || overWeb || (process.env.NUCLEUS_SOCKET === undefined && "the server has no socket") }, async () => {
  const path = process.env.NUCLEUS_SOCKET as string;
  const db = await connect({ ...options, host: path });
  assert.equal((await db.query("SELECT 'by the socket'")).rows[0][0], "by the socket");
  await db.close();
  await assert.rejects(connect({ ...options, host: path, tls: true }), /TLS is not offered/);
});

test("a request at a time", { skip: !overHttp && "over HTTP only" }, async () => {
  const db = await connect(options);
  const t = table();
  await db.query(`CREATE TABLE ${t} (id INT PRIMARY KEY)`);
  // A transaction in one request: BEGIN … COMMIT in one query, a
  // pipeline, executeMany.
  await db.query(`BEGIN; INSERT INTO ${t} VALUES (1); COMMIT`);
  assert.equal(await db.executeMany(`INSERT INTO ${t} VALUES ($1)`, [[2], [3]]), 2);
  await assert.rejects(db.executeMany(`INSERT INTO ${t} VALUES ($1)`, [[4], [1]]), (e: NucleusError) => e.code === "23505");
  // Across requests: refused, never run outside the transaction meant.
  await db.query("BEGIN");
  await assert.rejects(db.query(`INSERT INTO ${t} VALUES (5)`), (e: NucleusError) => e.code === "25000");
  assert.equal(db.status, "idle");
  // Every request refused so, a collection's too.
  await db.query(`CREATE COLLECTION ${t}_docs`);
  await db.query("BEGIN");
  await assert.rejects(db.collection(`${t}_docs`).insertOne({ _id: 1 }), (e: NucleusError) => e.code === "25000");
  assert.equal(await db.collection(`${t}_docs`).countDocuments({}), 0);
  await assert.rejects(
    db.transaction(async (c) => {
      await c.query(`INSERT INTO ${t} VALUES (6)`);
    }),
    (e: NucleusError) => e.code === "25000",
  );
  assert.deepEqual((await db.query(`SELECT id FROM ${t} ORDER BY id`)).rows, [[1], [2], [3]]);
  await assert.rejects(db.subscribe(`SELECT id FROM ${t}`), (e: NucleusError) => e.code === "0A000");
  // Queries at once: each answered in its place.
  const many = await Promise.all(Array.from({ length: 20 }, (_, i) => db.query("SELECT $1::int", [i])));
  assert.deepEqual(
    many.map((r) => r.rows[0][0]),
    Array.from({ length: 20 }, (_, i) => i),
  );
  await db.close();
});

test("pipelines and executeMany", async () => {
  const db = await connect(options);
  const t = table();
  await db.query(`CREATE TABLE ${t} (k INT PRIMARY KEY, v TEXT)`);
  const ins = `INSERT INTO ${t} VALUES ($1, $2)`;
  const rows: Value[][] = [];
  for (let i = 0; i < 3000; i++) rows.push([i, "x"]);
  assert.equal(await db.executeMany(ins, rows), 3000);
  assert.equal(db.status, "idle");
  const reads: (string | [string, Value[]])[] = [];
  for (let i = 2999; i >= 0; i--) reads.push([`SELECT k FROM ${t} WHERE k = $1`, [i]]);
  reads.splice(10, 0, "SELECT * FROM nosuch");
  reads.splice(20, 0, "");
  const r = await db.pipeline(reads);
  assert.equal(r.length, 3002);
  assert.ok(r[10] instanceof NucleusError && r[10].code === "42P01");
  assert.equal((r[20] as { command: string }).command, "");
  const keys = r.filter((_, i) => i !== 10 && i !== 20).map((x) => (x as { rows: Value[][] }).rows[0][0]);
  assert.deepEqual(keys, Array.from({ length: 3000 }, (_, i) => 2999 - i));
  // A duplicate key in the middle: none of them stays.
  const more: Value[][] = [];
  for (let i = 3000; i < 4000; i++) more.push([i, "y"]);
  more[500][0] = 10;
  await assert.rejects(db.executeMany(ins, more), (e: NucleusError) => e.code === "23505");
  assert.equal(db.status, "idle");
  assert.deepEqual((await db.query(`SELECT count(*) FROM ${t}`)).rows, [[3000]]);
  await db.close();
});

test("a script as text", async () => {
  const db = await connect(options);
  const t = table();
  // Every statement's result, values as the server writes them; the first
  // error ends the script and comes back beside the results before it.
  const { results, error } = await db.queryText(
    `CREATE TABLE ${t} (k INT PRIMARY KEY, n NUMERIC(6, 2), d DATE); INSERT INTO ${t} VALUES (1, 2.5, '2026-01-02'), (2, NULL, NULL); SELECT * FROM ${t} ORDER BY k`);
  assert.equal(error, null);
  assert.deepEqual(results.map((r) => r.command), ["CREATE TABLE", "INSERT", "SELECT"]);
  assert.equal(results[1].count, 2);
  assert.deepEqual(results[2].rows, [["1", "2.50", "2026-01-02"], ["2", null, null]]);
  assert.deepEqual(results[2].columns.map((c) => c.name), ["k", "n", "d"]);
  const failed = await db.queryText(`SELECT 1; SELECT nosuch FROM ${t}; SELECT 2`);
  assert.equal(failed.results.length, 1);
  assert.equal(failed.error?.code, "42703");
  // The connection goes on.
  assert.deepEqual((await db.query("SELECT 3")).rows, [[3]]);
  await db.close();
});

test("a database under a key", { skip: !embedded && "of a database in the process" }, async () => {
  const [key, other] = [new Uint8Array(32).fill(1), randomBytes(32)];
  const dir = wasm ? "sealed" : mkdtempSync(join(tmpdir(), "nucleus-key-"));
  // (In WebAssembly a directory needs the pool of files; else in memory.)
  const files = !wasm || url!.startsWith("file:");
  const at = files ? `file:${dir}/${randomBytes(4).toString("hex")}` : ":memory:";
  const refused = (code: string | null, k?: Uint8Array) =>
    assert.rejects(connectTo(at, { encryptionKey: k }), (e: NucleusError) => e.code === code || assert.fail(e));
  await refused(null, new Uint8Array(31));
  await refused(null, new Uint8Array(0));
  await assert.rejects(connectTo(at, { encryptionKey: "k".repeat(32) as unknown as Uint8Array }));
  const db = await connectTo(at, { encryptionKey: key });
  await db.query("CREATE TABLE t (v text)");
  await db.query("INSERT INTO t VALUES ('SECRETWORD')");
  if (files) {
    await refused("28000");
    await refused("28P01", other);
  }
  if (!wasm) {
    const backup = `BACKUP TO '${dir}/backup'`;
    await assert.rejects(db.query(backup), (e: NucleusError) => e.code === "55000");
    const { Database } = await import("../src/index.ts");
    assert.throws(() => Database.setBackupKey(new Uint8Array(5)));
    Database.setBackupKey(other);
    await db.query(backup);
    Database.setBackupKey(null);
  }
  await db.close();
  if (files) {
    await refused("28000");
    await refused("28P01", other);
    const again = await connectTo(at, { encryptionKey: key });
    assert.deepEqual((await again.query("SELECT v FROM t")).rows, [["SECRETWORD"]]);
    await again.close();
    const plain = `file:${dir}/${randomBytes(4).toString("hex")}`;
    await (await connectTo(plain)).close();
    await assert.rejects(connectTo(plain, { encryptionKey: key }), (e: NucleusError) => e.code === "55000");
  }
  if (!wasm) {
    for (const name of readdirSync(dir, { recursive: true }) as string[]) {
      const path = join(dir, name);
      if (statSync(path).isFile()) assert.ok(!readFileSync(path).includes("SECRETWORD"), name);
    }
    rmSync(dir, { recursive: true });
  }
  await assert.rejects(connectTo("ws://127.0.0.1:1/ncp", { encryptionKey: key }), /in th(is|e) (process|page)/);
});

test("sync: a device in the process and a server", { skip: !embedded && "the device is a database in the process" }, async () => {
  const server = await connect(options);
  const device = await connectTo(":memory:");
  try {
  const t = table();
  // A key past 2^53: the request and the answer go as text.
  await server.query(`CREATE TABLE ${t} (id BIGINT PRIMARY KEY, title TEXT, done BOOLEAN)`);
  await server.query(`INSERT INTO ${t} VALUES ($1, 'milk', false), (2, 'eggs', false)`, [2n ** 62n + 1n]);
  await device.query(`SYNC SHAPE s AS SELECT * FROM ${t}`);
  await device.sync(server);
  assert.deepEqual((await device.query(`SELECT * FROM ${t} ORDER BY id`)).rows,
    [[2, "eggs", false], [2n ** 62n + 1n, "milk", false]]);
  // Offline on both sides; the server's write wins the row both changed.
  await device.query(`UPDATE ${t} SET done = true WHERE id = $1`, [2n ** 62n + 1n]);
  await device.query(`UPDATE ${t} SET title = 'mine' WHERE id = 2`);
  await server.query(`UPDATE ${t} SET title = 'theirs' WHERE id = 2`);
  assert.equal(await device.syncPending(), 2);
  assert.equal(await device.syncSettle(server), true);
  const want = [[2, "theirs", false], [2n ** 62n + 1n, "milk", true]];
  assert.deepEqual((await server.query(`SELECT * FROM ${t} ORDER BY id`)).rows, want);
  assert.deepEqual((await device.query(`SELECT * FROM ${t} ORDER BY id`)).rows, want);
  assert.deepEqual((await device.query("SELECT code FROM nc_sync_refused")).rows, [["23N01"]]);
  } finally {
    await device.close();
    await server.close();
  }
});

test("sync: one round takes a copy in parts", { skip: !embedded && "the device is a database in the process" }, async () => {
  const server = await connect(options);
  const device = await connectTo(":memory:");
  try {
    const t = table();
    await server.query(`CREATE TABLE ${t} (id INT PRIMARY KEY)`);
    await server.query(`INSERT INTO ${t} SELECT g FROM generate_series(1, 20) g`);
    // (Parts of a few rows, for tests: else a shape past 100,000 is.)
    await server.query("SET sync_changes = 'parts'");
    await device.query(`SYNC SHAPE s AS SELECT * FROM ${t}`);
    await device.sync(server);
    assert.deepEqual((await device.query(`SELECT count(*)::int, max(id) FROM ${t}`)).rows, [[20, 20]]);
    assert.deepEqual((await device.query("SELECT whole FROM nc_catalog.sync_shapes")).rows, [[true]]);
  } finally {
    await device.close();
    await server.close();
  }
});

test("a target settles or refuses", { skip: url !== undefined && "over TCP to one server" }, async () => {
  await assert.rejects(connect({ ...options, target: "replica" }), (e: NucleusError) => e.message.includes("is a primary"));
  const p = await connect({ ...options, target: "prefer-replica" });
  assert.equal(p.role, ROLE_PRIMARY);
  await p.close();
  const any = await connect({ ...options, target: "any" });
  assert.deepEqual((await any.query("SELECT 1")).rows, [[1]]);
  await any.close();
  await assert.rejects(connect({ ...options, target: "neither" }), (e: NucleusError) => e.code === "22023");
  assert.deepEqual(parseTarget("nucleus://u:p@a:1,b:2,[::1]:3/db?target=replica&load_balance=random"), {
    host: "a", port: 1, hosts: "b:2,[::1]:3", user: "u", password: "p", database: "db", target: "replica", loadBalance: true,
  });
});

const cluster = process.env.NUCLEUS_CLUSTER;

// A primary and two replicas (scripts/cluster-tests.sh): the target settled
// on whatever the order, one's writes read on a replica by the commit token,
// the new primary found after the primary is killed, and a transaction the
// kill cut off not continued there.
test("a failover", { skip: cluster === undefined && "no cluster (scripts/cluster-tests.sh)" }, async () => {
  const servers = cluster!.split(",");
  const [primaryHost, primaryPort] = [servers[0].split(":")[0], Number(servers[0].split(":")[1])];
  const at = { host: primaryHost, user: "nucleus", password: "nucleus", database: "nucleus" };
  const backwards = [...servers].reverse();
  const first = Number(backwards[0].split(":")[1]);
  const writer = await connectNode({ ...at, port: first, hosts: backwards.slice(1).join(",") });
  // The reader from the primary: passed by.
  const reader = await connectNode({ ...at, port: primaryPort, hosts: servers.slice(1).join(","), target: "replica" });
  const txn = await connectNode({ ...at, port: first, hosts: backwards.slice(1).join(",") });
  const undo = await connectNode({ ...at, port: first, hosts: backwards.slice(1).join(",") });
  assert.equal(writer.serverPort, primaryPort);
  assert.equal(writer.role, ROLE_PRIMARY);
  assert.equal(reader.role, ROLE_REPLICA);
  const t = table();
  await writer.query(`CREATE TABLE ${t} (id bigint PRIMARY KEY)`);
  await writer.query(`INSERT INTO ${t} VALUES (1)`);
  let token = writer.lastCommit;
  assert.ok(token > 0n);
  assert.equal(await reader.waitCommit(token, 5000), true);
  assert.equal(Number((await reader.query(`SELECT count(*) FROM ${t}`)).rows[0][0]), 1);
  const had = reader.lastCommit;
  await reader.reconnect();
  assert.equal(reader.lastCommit, had, "the token outlives the session");
  await txn.query("BEGIN");
  await undo.query("BEGIN");
  await txn.query(`INSERT INTO ${t} VALUES (100)`);
  token = writer.lastCommit;
  process.kill(Number(process.env.NUCLEUS_CLUSTER_PRIMARY_PID), "SIGKILL");
  let ok = false;
  for (let i = 2; i < 5 && !ok; i++) {
    try {
      await writer.query(`INSERT INTO ${t} VALUES (${i})`);
      ok = true;
    } catch (e) {
      console.log("after the kill:", (e as Error).message);
    }
  }
  assert.ok(ok);
  assert.notEqual(writer.serverPort, primaryPort);
  assert.equal(writer.role, ROLE_PRIMARY);
  assert.ok(writer.lastCommit > token);
  // The transaction the kill cut off: the statement that found it gone
  // fails, the next is refused (its work is gone), the one after runs.
  await assert.rejects(txn.query(`INSERT INTO ${t} VALUES (101)`), (e: NucleusError) => e.code === "08006");
  await assert.rejects(txn.query(`INSERT INTO ${t} VALUES (102)`), (e: NucleusError) => e.code === "08007");
  assert.equal(txn.status, "idle");
  await txn.query(`INSERT INTO ${t} VALUES (103)`);
  assert.equal(txn.serverPort, writer.serverPort);
  // A ROLLBACK passes.
  await assert.rejects(undo.query(`INSERT INTO ${t} VALUES (104)`), (e: NucleusError) => e.code === "08006");
  await undo.query(" rollback");
  assert.deepEqual((await writer.query(`SELECT id FROM ${t} WHERE id >= 100 ORDER BY id`)).rows.map((r) => Number(r[0])), [103]);
  // The new primary alone: the last replica killed, it loses its lease and
  // refuses writes (25006). A statement refused so runs again on the
  // primary looked for anew — there is none, so after the failover timeout
  // the error says that.
  const pids = process.env.NUCLEUS_CLUSTER_PIDS!.split(",");
  const other = [1, 2].find((n) => Number(servers[n].split(":")[1]) !== writer.serverPort)!;
  const lone = await connectNode({ ...at, port: first, hosts: backwards.slice(1).join(","), failoverTimeoutMs: 1500 });
  assert.equal(lone.serverPort, writer.serverPort);
  process.kill(Number(pids[other]), "SIGKILL");
  let code: string | null | undefined;
  for (let i = 0; i < 100 && code === undefined; i++) {
    try {
      await lone.query(`INSERT INTO ${t} VALUES (${1000 + i})`);
      await new Promise((r) => setTimeout(r, 100));
    } catch (e) {
      code = (e as NucleusError).code;
      console.log("alone:", (e as Error).message);
    }
  }
  assert.ok(code !== undefined && code !== "25006", `no primary found, not the refusal: ${code}`);
  await lone.close();
  await Promise.all([writer.close(), reader.close(), txn.close(), undo.close()]);
});
