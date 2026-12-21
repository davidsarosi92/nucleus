// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The application with its settings from the environment, as deployed,
// against a nucleus server, asked over HTTP: `npm test`.

import { test, after, before } from "node:test";
import assert from "node:assert/strict";
import type { AddressInfo } from "node:net";
import type { Server } from "node:http";
import { settings } from "../src/config.ts";
import { application } from "../src/app.ts";

let server: Server;
let close: () => Promise<unknown>;
let base = "";

before(async () => {
  const s = settings();
  const a = await application(s);
  close = a.close;
  server = a.app.listen(0);
  await new Promise((r) => server.once("listening", r));
  base = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
});

after(async () => {
  await new Promise((r) => server.close(r));
  await close();
});

test("books go in and come back", async () => {
  const author = `Author ${process.hrtime.bigint()}`;
  const added = await fetch(`${base}/books`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ title: "Égig érő fa", author, published: "1976-05-01" }),
  });
  assert.equal(added.status, 201);
  const location = added.headers.get("location")!;
  const one = await (await fetch(base + location)).json();
  assert.equal(one.title, "Égig érő fa");
  assert.equal(one.published, "1976-05-01");
  const found = await (await fetch(`${base}/books?author=${encodeURIComponent(author)}`)).json();
  assert.deepEqual(found.map((b: { id: number }) => b.id), [one.id]);
  assert.equal((await fetch(`${base}/books/0`)).status, 404);
  // Many at once: more requests than connections, each waits its turn.
  const many = await Promise.all(
    Array.from({ length: 25 }, (_, i) => fetch(`${base}/books?author=${encodeURIComponent(author)}&n=${i}`)),
  );
  assert.ok(many.every((r) => r.status === 200));
  // What the request got wrong: 400, with the SQLSTATE.
  const bad = await fetch(`${base}/books`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ author }),
  });
  assert.equal(bad.status, 400);
  assert.equal((await bad.json()).code, "23502");
});

test("/about shows the settings", async () => {
  const about = await (await fetch(`${base}/about`)).json();
  const s = settings();
  assert.equal(about.writes.role, "primary");
  assert.equal(about.writes.pool, s.poolSize);
  assert.equal(about.tls, Boolean(process.env.NUCLEUS_TLS_CA) || process.env.NUCLEUS_TLS === "1");
  if (process.env.BOOKSHELF_EXPECT_HOST) assert.equal(about.writes.host, process.env.BOOKSHELF_EXPECT_HOST);
});
