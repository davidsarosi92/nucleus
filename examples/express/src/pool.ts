// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// A few connections shared by the requests: a connection runs one query
// at a time, so each request borrows one and gives it back.  Made as
// needed, up to `size`; one that failed is closed rather than given back.

import { connect, type Client, type ConnectOptions } from "nucleus-db";

export class Pool {
  private idle: Client[] = [];
  private waiting: { resolve: (c: Client) => void; reject: (e: unknown) => void }[] = [];
  private open = 0;

  private url: string;
  private options: ConnectOptions;
  readonly size: number;

  constructor(url: string, options: ConnectOptions, size: number) {
    this.url = url;
    this.options = options;
    this.size = size;
  }

  async use<T>(f: (db: Client) => Promise<T>): Promise<T> {
    const db = await this.take();
    try {
      const out = await f(db);
      this.give(db);
      return out;
    } catch (e) {
      this.drop(db);
      throw e;
    }
  }

  private async take(): Promise<Client> {
    const c = this.idle.pop();
    if (c) return c;
    if (this.open < this.size) return this.made();
    return new Promise((resolve, reject) => this.waiting.push({ resolve, reject }));
  }

  private async made(): Promise<Client> {
    this.open++;
    try {
      return await connect(this.url, this.options);
    } catch (e) {
      this.open--;
      throw e;
    }
  }

  private give(db: Client) {
    const next = this.waiting.shift();
    if (next) next.resolve(db);
    else this.idle.push(db);
  }

  private drop(db: Client) {
    this.open--;
    db.close().catch(() => {});
    // The first one waiting gets a new connection instead (or its error).
    const next = this.waiting.shift();
    if (next) this.made().then(next.resolve, next.reject);
  }

  async close() {
    await Promise.all(this.idle.splice(0).map((c) => c.close()));
  }
}
