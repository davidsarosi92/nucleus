// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

// The TypeScript nucleus codegen makes (scripts/driver-tests.sh codegen):
// it type-checks (tsc --strict) and its values are what the types say.
import assert from "node:assert/strict";
import { connect, Decimal, Interval, Time, Inet, Cidr, SparseVector } from "nucleus-db";
import { CgEvery, CgEvents } from "./schema.ts";
import { addEvent, everyById, everyByMood, everyIds, kindsAfter, renameEvent } from "./queries.ts";

const db = await connect({ port: Number(process.env.NUCLEUS_PORT) });
const rows = (await db.query(CgEvery.select + " ORDER BY id")).rows.map(CgEvery.fromRow);
const [a, b] = rows;
assert.equal(a.id, 1);
assert.equal(a.b, true);
assert.equal(a.s, 2);
assert.equal(a.i, 3);
assert.equal(a.r, 1.5);
assert.equal(a.d, 2.5);
assert.ok(a.n instanceof Decimal && a.n.toString() === "12.34");
assert.equal(a.t, "x");
assert.equal(a.c, "abc");
const mood: "sad" | "ok" | "happy" | null = a.m;
assert.equal(mood, "happy");
assert.ok(a.bin instanceof Uint8Array && a.bin.length === 2);
assert.ok(a.dt instanceof Date && a.ts instanceof Date && a.tz instanceof Date);
assert.ok(a.iv instanceof Interval);
assert.ok(a.tm instanceof Time);
assert.ok(a.ip instanceof Inet && a.net instanceof Cidr);
assert.equal(a.u, "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11");
assert.deepEqual(a.j, { a: [1, 2] });
assert.ok(a.vec instanceof Float32Array && a.vec.length === 3);
assert.ok(a.sv instanceof SparseVector);
assert.deepEqual(a.ia, [1, null, 3]);
assert.deepEqual(a.ta, ["a", "b"]);
assert.equal(a.select, "sel");
assert.equal(a["Two Words"], "tw");
assert.equal(b.i, 7);
assert.equal(b.n, null);
assert.equal(b.ia, null);
const ev = (await db.query(CgEvents.select)).rows.map(CgEvents.fromRow);
assert.ok(ev.some((e) => e.kind === "start"));
// The queries' functions (PLAN.md §M14.16 M6).
const e = await everyById(db, 1);
assert.ok(e !== null && e.n instanceof Decimal && e.m === "happy" && e["Two Words"] === "tw");
assert.ok(e.bin instanceof Uint8Array && e.tz instanceof Date && e.vec instanceof Float32Array);
assert.equal(await everyById(db, 99), null);
assert.deepEqual((await everyIds(db, 0, 10)).map((r) => r.i), [3, 7]);
assert.deepEqual((await everyByMood(db, "happy")).map((r) => Number(r.id)), [1]);
assert.equal(await addEvent(db, new Date("2025-06-01"), 10, "ts"), 1);
const renamed = await renameEvent(db, 10, null);
assert.ok(renamed !== null && renamed.id === 10 && renamed.kind === null);
const kinds = await kindsAfter(db, new Date("2025-01-01"));
assert.ok(kinds.some((k) => k.kind === "start" && Number(k.n) === 1 && k.t === "x"), JSON.stringify(kinds));
await db.close();
console.log("codegen ts: ok");
