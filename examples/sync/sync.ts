// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// Sync (PLAN.md section M16.7): two devices — a phone and a laptop, each
// a database in this process — hold a server's to-do list, write it
// offline, and reach the same rows when they sync.  The same program as
// sync.py.
//
//     node examples/sync/sync.ts                      # the local server
//     node examples/sync/sync.ts file:server.db       # a server in this process too
//
// 1. Each device keeps a shape — the rows of one query — and reads and
//    writes it locally, connected or not.
// 2. Both change one row offline: the last writer by its clock wins
//    (`sync_conflict = 'last_writer_wins'`), whatever order they come back in.
// 3. A write the server refuses (its CHECK) is undone on the device and
//    kept in `nc_sync_refused` for the application.

import { deepStrictEqual as same } from "node:assert";
import { connect, type Client } from "../../drivers/js/src/index.ts";

const port = process.env.NUCLEUS_PORT ?? "20035";
const url = process.argv[2] ?? `nucleus://nucleus:nucleus@127.0.0.1:${port}/nucleus`;

// The server holds every list; a device, its shape's.
const todos = async (c: Client) =>
  (await c.query("SELECT id, title, done FROM sync_todos WHERE list = 1 ORDER BY id")).rows;

const server = await connect(url);
const phone = await connect(":memory:");
const laptop = await connect(":memory:");
try {
  console.log("server:", server.serverVersion);
  await server.query("DROP TABLE IF EXISTS sync_todos");
  await server.query(
    "CREATE TABLE sync_todos (id int PRIMARY KEY, list int NOT NULL, " +
      "title text NOT NULL CHECK (length(title) <= 40), done bool NOT NULL DEFAULT false)",
  );
  await server.query("ALTER TABLE sync_todos SET (sync_conflict = 'last_writer_wins')");
  await server.query(
    "INSERT INTO sync_todos VALUES (1, 1, 'milk', false), (2, 1, 'eggs', false), (3, 2, 'not on this list', false)",
  );

  // ------------------------------------------- 1. shapes, read and written
  for (const device of [phone, laptop]) {
    await device.query("SYNC SHAPE groceries AS SELECT * FROM sync_todos WHERE list = 1");
    await device.sync(server);
  }
  console.log("the phone holds:", await todos(phone));
  same(await todos(phone), [[1, "milk", false], [2, "eggs", false]]);
  same(await todos(laptop), await todos(phone));

  // Offline: each writes what it likes, and reads its own writes.
  await phone.query("INSERT INTO sync_todos VALUES (10, 1, 'bread', false)");
  await phone.query("UPDATE sync_todos SET done = true WHERE id = 1");
  await laptop.query("INSERT INTO sync_todos VALUES (11, 1, 'tea', false)");
  console.log("the phone's writes waiting:", await phone.syncPending());

  // --------------------------------- 2. one row changed on both, offline
  await phone.query("UPDATE sync_todos SET title = 'brown eggs' WHERE id = 2");
  await laptop.query("UPDATE sync_todos SET title = 'free-range eggs' WHERE id = 2"); // later
  // --------------------------------------- 3. a write the server refuses
  await laptop.query("UPDATE sync_todos SET title = 'a title far too long for the server to keep' WHERE id = 11");

  // Back online, the phone last: the laptop's later write still wins.
  for (let i = 0; i < 2; i++) {
    for (const device of [laptop, phone]) await device.syncSettle(server);
  }
  const held = await todos(server);
  console.log("the server holds:", held);
  same(await todos(phone), held);
  same(await todos(laptop), held);
  same(held.find((r) => r[0] === 2)?.[1], "free-range eggs");
  const refused = (await laptop.query("SELECT seq, op, code FROM nc_sync_refused")).rows;
  console.log("refused on the laptop:", refused);
  same(refused.map((r) => r[2]), ["23514"]);
  await laptop.query("DELETE FROM nc_sync_refused"); // handled
  await server.query("DROP TABLE sync_todos");
  console.log("ok");
} finally {
  await phone.close();
  await laptop.close();
  await server.close();
}
