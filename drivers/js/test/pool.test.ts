// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The pool (src/pool.ts): against a server (NUCLEUS_HOST, NUCLEUS_PORT),
// or NUCLEUS_URL — `file:…` / `:memory:` a database the pool opens.

import { test } from "node:test";
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";

import { NucleusError, Pool, PoolClosed, PoolTimeout } from "../src/index.ts";
import type { PoolOptions } from "../src/index.ts";

const url = process.env.NUCLEUS_URL;
const server = {
  host: process.env.NUCLEUS_HOST ?? "127.0.0.1",
  port: Number(process.env.NUCLEUS_PORT ?? 20035),
};
const pool = (o: PoolOptions = {}) => (url !== undefined ? new Pool(url, o) : new Pool(server, o));
const table = () => `jspool_${randomBytes(4).toString("hex")}`;

test("a connection is lent again, left as its login left it", async () => {
  const p = pool({ maxSize: 2 });
  const first = await p.acquire();
  await first.query("SET statement_timeout = '5s'");
  await first.query("BEGIN");
  await p.release(first);
  const again = await p.acquire();
  assert.equal(again, first, "the idle connection is lent again");
  assert.equal(again.status, "idle", "its transaction rolled back");
  await assert.rejects(again.query("SHOW statement_timeout"), (e: NucleusError) => e.code === "42704");
  await p.release(again);
  assert.deepEqual(p.stats(), { size: 1, idle: 1, lent: 0, waiting: 0 });
  await p.close();
});

test("a transaction commits, or rolls back when its function throws", async () => {
  const p = pool();
  const t = table();
  await p.query(`CREATE TABLE ${t} (id int PRIMARY KEY)`);
  await p.transaction(async (c) => {
    await c.query(`INSERT INTO ${t} VALUES (1)`);
  });
  await assert.rejects(
    p.transaction(async (c) => {
      await c.query(`INSERT INTO ${t} VALUES (2)`);
      throw new Error("no");
    }),
    /no/,
  );
  assert.equal((await p.query(`SELECT count(*) FROM ${t}`)).rows[0][0], 1);
  await p.query(`DROP TABLE ${t}`);
  await p.close();
});

test("no more than maxSize; a wait past timeoutMs throws, a release ends one", async () => {
  const p = pool({ maxSize: 2, timeoutMs: 5_000 });
  const t = table();
  await p.query(`CREATE TABLE ${t} (n int PRIMARY KEY)`);
  let most = 0;
  await Promise.all(
    Array.from({ length: 40 }, (_, i) =>
      p.connection(async (c) => {
        most = Math.max(most, p.stats().size);
        await c.query(`INSERT INTO ${t} VALUES ($1)`, [i]);
      }),
    ),
  );
  assert.ok(most <= 2, `at most 2 connections, ${most} seen`);
  assert.equal((await p.query(`SELECT count(*) FROM ${t}`)).rows[0][0], 40);
  const [a, b] = [await p.acquire(), await p.acquire()];
  await assert.rejects(p.acquire(100), (e: unknown) => e instanceof PoolTimeout && e.code === "53300");
  const waiting = p.acquire(5_000);
  await p.release(a);
  const c = await waiting;
  assert.equal(c, a);
  await p.release(b);
  await p.release(c);
  await p.query(`DROP TABLE ${t}`);
  await p.close();
  await assert.rejects(p.acquire(), (e: unknown) => e instanceof PoolClosed);
});

test("a stream left unread is stopped before the connection is lent again", async () => {
  const p = pool({ maxSize: 1 });
  const unread = await p.connection((c) => c.stream("SELECT g FROM generate_series(1, 100000) g", [], { fetch: 10 }));
  assert.equal((await p.query("SELECT 7")).rows[0][0], 7);
  await assert.rejects(unread.next(), /another statement ran on its connection/);
  await p.close();
});
