// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// Live queries (PLAN.md section M16.6): a query's result kept current by
// the commits that change it, in two patterns.  live.py is the same
// program in Python.
//
//   node examples/live/live.ts                    # the local server
//   node examples/live/live.ts file:live.db       # in this process
//   node examples/live/live.ts nucleus://nucleus:nucleus@127.0.0.1:20035/nucleus
//
// 1. A live dashboard — orders by status, a count and a total, kept as
//    other connections commit orders and change their status.
// 2. An agent watching its task table — it is told of each task given to
//    it, does it, and sees it go: done, or given to someone else.
//
// Each subscription waits on the server holding no transaction (`CHANGES
// … WAIT`), and is told only of commits that change its result.

import { deepStrictEqual as same, ok } from "node:assert";
import { connect, type Change, type Value } from "../../drivers/js/src/index.ts";

const port = process.env.NUCLEUS_PORT ?? "20035";
const url = process.argv[2] ?? `nucleus://nucleus:nucleus@127.0.0.1:${port}/nucleus`;

const BOARD = "SELECT status, count(*) AS orders, sum(amount) AS total FROM live_orders GROUP BY status";

/** A board's rows by status: [orders, total]. */
const board = (rows: Value[][]) =>
  Object.fromEntries(
    rows
      .map((r) => [String(r[0]), [Number(r[1]), Number(r[2])]] as const)
      .sort(([a], [b]) => (a < b ? -1 : 1)),
  );

/** A batch as [diff, ...row], sorted: to compare. */
const sorted = (batch: Change[]) =>
  batch.map((c) => [c.diff, ...c.row.map((v) => (typeof v === "bigint" ? Number(v) : v))]).sort((a, b) =>
    JSON.stringify(a) < JSON.stringify(b) ? -1 : 1,
  );

const db = await connect(url);
const shop = await connect(url);
console.log("connected:", db.serverVersion);
for (const t of ["live_orders", "live_tasks"]) await db.query(`DROP TABLE IF EXISTS ${t}`);
await db.query("CREATE TABLE live_orders (id int PRIMARY KEY, status text NOT NULL, amount int NOT NULL)");
await db.query(
  "CREATE TABLE live_tasks (id int PRIMARY KEY, title text NOT NULL, " +
    "assignee text NOT NULL, done bool NOT NULL DEFAULT false)",
);

// --------------------------------------------------- 1. a live dashboard
const dash = await db.subscribe(BOARD);
same(dash.rows, []);
// The shop commits; the dashboard is told what changed.
for (const sql of [
  "INSERT INTO live_orders VALUES (1, 'new', 40), (2, 'new', 25), (3, 'new', 10)",
  "UPDATE live_orders SET status = 'paid' WHERE id IN (1, 2)",
  "INSERT INTO live_orders VALUES (4, 'new', 99)",
  "UPDATE live_orders SET status = 'shipped' WHERE id = 1",
  "DELETE FROM live_orders WHERE id = 3",
]) {
  await shop.query(sql);
  const batch = await dash.changes(5000);
  ok(batch.length > 0, sql);
  console.log(`after ${JSON.stringify(sql)}:`);
  for (const { diff, row } of batch) console.log(`    ${diff > 0 ? "+" : "-"}${Math.abs(diff)} ${JSON.stringify(row, (_, v) => (typeof v === "bigint" ? Number(v) : v))}`);
  // The kept result is the query's now.
  same(board(dash.rows), board((await db.query(BOARD)).rows));
}
same(board(dash.rows), { new: [1, 99], paid: [1, 25], shipped: [1, 40] });
// A commit that changes nothing it answers is no batch.
await shop.query("UPDATE live_orders SET amount = amount WHERE id = 4");
same(await dash.changes(200), []);
console.log("dashboard:", board(dash.rows));
await dash.close();

// -------------------------------------- 2. an agent watching its tasks
const mine = await db.subscribe("SELECT id, title FROM live_tasks WHERE assignee = $1 AND NOT done", ["agent"]);
const planner = shop;
const done: number[] = [];

/** The tasks that came: done, each committed. */
async function work(batch: Change[]) {
  for (const { diff, row } of batch) {
    if (diff > 0) {
      const task = Number(row[0]);
      console.log(`agent: doing task ${task} (${row[1]})`);
      await db.query("UPDATE live_tasks SET done = true WHERE id = $1", [task]);
      done.push(task);
    }
  }
}

await planner.query(
  "INSERT INTO live_tasks (id, title, assignee) VALUES " +
    "(1, 'summarize the report', 'agent'), (2, 'draft a reply', 'agent'), " +
    "(3, 'call the customer', 'ann')",
);
let batch = await mine.changes(5000);
same(sorted(batch), [
  [1, 1, "summarize the report"],
  [1, 2, "draft a reply"],
]);
// The agent takes the first; the planner gives the second to Ann and adds
// another.
await work(batch.filter((c) => Number(c.row[0]) === 1));
await planner.query("UPDATE live_tasks SET assignee = 'ann' WHERE id = 2");
await planner.query("INSERT INTO live_tasks (id, title, assignee) VALUES (4, 'file the notes', 'agent')");
batch = await mine.changes(5000);
// Gone first: the task done, the task given away; then the new one.
same(sorted(batch), [
  [-1, 1, "summarize the report"],
  [-1, 2, "draft a reply"],
  [1, 4, "file the notes"],
]);
await work(batch);
same(sorted(await mine.changes(5000)), [[-1, 4, "file the notes"]]);
same(mine.rows, []);
same(done, [1, 4]);
await mine.close();
console.log("agent: done", done);

for (const t of ["live_orders", "live_tasks"]) await db.query(`DROP TABLE ${t}`);
await shop.close();
await db.close();
console.log("ok");
