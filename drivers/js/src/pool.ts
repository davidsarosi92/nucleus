// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// A pool of connections, as Python's `nucleus.Pool` (the driver's
// README, "A pool"):
//
//   const pool = new Pool("nucleus://app:secret@db.internal/app", { maxSize: 10 });
//   await pool.query("INSERT INTO t VALUES ($1)", [1]);      // a connection for a statement
//   await pool.transaction(async (c) => {                    // … for a transaction
//     await c.query("UPDATE t SET n = n + 1");
//   });
//   await pool.connection(async (c) => { … });              // … for the function
//
// A connection given back is left as its login left it before it is lent
// again: a stream left unread stopped, its transaction rolled back, then
// `DISCARD ALL` (a server before 0.4.6: `RESET ALL`, `RESET ROLE`,
// `UNSUBSCRIBE ALL`).  One that broke, cannot be left clean or has lived
// `maxLifetimeMs` is closed instead; one idle past `maxIdleMs` beyond
// `minSize` is closed when next seen.  A wait past `timeoutMs` throws
// `PoolTimeout` (53300).

import { NucleusError } from "./core.ts";
import type { Client, Result, Value } from "./core.ts";

/** No connection came free within the pool's `timeoutMs` (53300). */
export class PoolTimeout extends NucleusError {
  constructor(message: string) {
    super(message, "53300");
    this.name = "PoolTimeout";
  }
}

/** The pool is closed. */
export class PoolClosed extends NucleusError {
  constructor() {
    super("the pool is closed");
    this.name = "PoolClosed";
  }
}

export interface PoolOptions {
  /** Connections kept open (0). */
  minSize?: number;
  /** The most open or being made at once (10). */
  maxSize?: number;
  /** The longest wait for one, in milliseconds (30 000). */
  timeoutMs?: number;
  /** A connection's life (3 600 000 ms; null: no limit): closed when given back after it. */
  maxLifetimeMs?: number | null;
  /** An idle connection's beyond `minSize` (600 000 ms; null: no limit). */
  maxIdleMs?: number | null;
  /** false: a connection given back only rolled back, its session as the borrower left it. */
  reset?: boolean;
  /** How a connection is made (instead of the pool's target). */
  connect?: () => Promise<Client>;
}

/** Milliseconds on a clock that only goes forward (the wall clock's
 *  steps would end connections early, or a wait). */
const now = (): number => performance.now();

/** The longest a timer waits at once (setTimeout's: longer fires at once). */
const LONGEST_TIMER = 2_147_483_647;

class Slot {
  readonly client: Client;
  readonly born = now();
  idleSince = now();
  constructor(client: Client) {
    this.client = client;
  }
}

async function quietClose(c: Client): Promise<void> {
  try {
    await c.close();
  } catch {
    // Broken already.
  }
}

/** The pool itself, given how to make a connection (`Pool` in
 *  `nucleus-db`'s Node entry makes them from a target). */
export class PoolOf {
  readonly minSize: number;
  readonly maxSize: number;
  readonly timeoutMs: number;
  readonly maxLifetimeMs: number | null;
  readonly maxIdleMs: number | null;
  readonly reset: boolean;
  private readonly make: () => Promise<Client>;
  /** The most recently used last. */
  private idle: Slot[] = [];
  private lent = new Map<Client, Slot>();
  private making = 0;
  private waiters: (() => void)[] = [];
  private closed = false;
  /** Until a server says it has none. */
  private discardAll = true;
  /** What closes with the pool (an embedded database it opened). */
  protected owned: { close(): unknown } | null = null;

  constructor(make: () => Promise<Client>, options: PoolOptions = {}) {
    this.make = options.connect ?? make;
    this.minSize = options.minSize ?? 0;
    this.maxSize = options.maxSize ?? 10;
    this.timeoutMs = options.timeoutMs ?? 30_000;
    this.maxLifetimeMs = options.maxLifetimeMs === undefined ? 3_600_000 : options.maxLifetimeMs;
    this.maxIdleMs = options.maxIdleMs === undefined ? 600_000 : options.maxIdleMs;
    this.reset = options.reset ?? true;
    if (!(this.maxSize >= 1 && this.minSize >= 0 && this.minSize <= this.maxSize)) {
      throw new RangeError("a pool needs 0 <= minSize <= maxSize and maxSize >= 1");
    }
    if (this.minSize > 0) void this.topUp();
  }

  // --- lending -------------------------------------------------------------

  /** A connection, the caller's until `release`: one idle, a new one while
   *  the pool is under `maxSize`, or the first given back within
   *  `timeoutMs` (the pool's by default). */
  async acquire(timeoutMs = this.timeoutMs): Promise<Client> {
    const deadline = now() + timeoutMs;
    for (;;) {
      if (this.closed) throw new PoolClosed();
      const at = now();
      let slot: Slot | undefined;
      let stale = false;
      while ((slot = this.idle.pop()) !== undefined) {
        if (slot.client.closedError !== null || this.expired(slot, at)) {
          void quietClose(slot.client);
          stale = true;
          continue;
        }
        this.lent.set(slot.client, slot);
        if (stale) void this.topUp();
        return slot.client;
      }
      if (stale) void this.topUp();
      if (this.size() < this.maxSize) {
        this.making++;
        let c: Client;
        try {
          c = await this.make();
        } catch (e) {
          this.making--;
          this.wake();
          throw e;
        }
        this.making--;
        if (this.closed) {
          void quietClose(c);
          throw new PoolClosed();
        }
        this.lent.set(c, new Slot(c));
        return c;
      }
      const left = deadline - at;
      if (left <= 0) {
        throw new PoolTimeout(
          `no connection came free within ${timeoutMs} ms ` +
            `(${this.maxSize} lent; raise maxSize, or give them back sooner)`,
        );
      }
      await this.wait(left);
    }
  }

  /** Gives back a connection `acquire` lent: left clean and kept for the
   *  next borrower — or closed, if it broke, cannot be left clean, or has
   *  lived its `maxLifetimeMs`.  Lent until then: counted in the size
   *  while it is cleaned. */
  async release(c: Client): Promise<void> {
    const slot = this.lent.get(c);
    if (slot === undefined) throw new NucleusError("this connection is not one the pool lent");
    let keep = !this.closed && (await this.clean(c));
    if (keep && this.maxLifetimeMs !== null && now() - slot.born >= this.maxLifetimeMs) keep = false;
    this.lent.delete(c);
    if (keep && !this.closed) {
      slot.idleSince = now();
      this.idle.push(slot);
      this.wake();
      return;
    }
    this.wake();
    await quietClose(c);
    void this.topUp();
  }

  // --- for a statement, a transaction, a function ----------------------------

  /** `Client.query` on a connection lent for that statement. */
  query(sql: string, params: Value[] = []): Promise<Result> {
    return this.connection((c) => c.query(sql, params));
  }

  /** `Client.queryAll` on a connection lent for those statements. */
  queryAll(sql: string, params: Value[] = []): Promise<Result[]> {
    return this.connection((c) => c.queryAll(sql, params));
  }

  /** `fn` with a connection for as long as it runs (session mode: what it
   *  sets holds until it returns), given back after. */
  async connection<T>(fn: (c: Client) => Promise<T>, timeoutMs?: number): Promise<T> {
    const c = await this.acquire(timeoutMs);
    try {
      return await fn(c);
    } finally {
      await this.release(c);
    }
  }

  /** `fn` with a connection in a transaction block: committed when it
   *  returns, rolled back if it throws, then given back (transaction mode). */
  transaction<T>(fn: (c: Client) => Promise<T>, timeoutMs?: number): Promise<T> {
    return this.connection(async (c) => {
      await c.query("BEGIN");
      let value: T;
      try {
        value = await fn(c);
      } catch (e) {
        if (c.status !== "idle" && c.closedError === null) await c.query("ROLLBACK").catch(() => {});
        throw e;
      }
      if (c.status !== "idle") await c.query("COMMIT");
      return value;
    }, timeoutMs);
  }

  // --- the pool itself -------------------------------------------------------

  /** `size` (open or being made), `idle`, `lent`, `waiting`. */
  stats(): { size: number; idle: number; lent: number; waiting: number } {
    return { size: this.size(), idle: this.idle.length, lent: this.lent.size, waiting: this.waiters.length };
  }

  /** Closes the idle connections now and each lent one when it is given
   *  back; `acquire` throws `PoolClosed` from then on. */
  async close(): Promise<void> {
    this.closed = true;
    const idle = this.idle;
    this.idle = [];
    for (const w of this.waiters.splice(0)) w();
    await Promise.all(idle.map((s) => quietClose(s.client)));
    const owned = this.owned;
    this.owned = null;
    if (owned !== null) {
      // Its lent sessions end with it.
      await owned.close();
    }
  }

  private size(): number {
    return this.idle.length + this.lent.size + this.making;
  }

  private expired(slot: Slot, at: number): boolean {
    if (this.maxLifetimeMs !== null && at - slot.born >= this.maxLifetimeMs) return true;
    return this.maxIdleMs !== null && at - slot.idleSince >= this.maxIdleMs && this.size() > this.minSize;
  }

  /** Waits until a connection is given back, or `ms` passes. */
  private wait(ms: number): Promise<void> {
    return new Promise((resolve) => {
      const done = () => {
        clearTimeout(timer);
        const at = this.waiters.indexOf(done);
        if (at >= 0) this.waiters.splice(at, 1);
        resolve();
      };
      // A longer wait wakes early and waits again (acquire's loop).
      const timer = setTimeout(done, Math.min(ms, LONGEST_TIMER));
      this.waiters.push(done);
    });
  }

  private wake(): void {
    this.waiters[0]?.();
  }

  /** Whether `c` was left as its login left it. */
  private async clean(c: Client): Promise<boolean> {
    if (c.closedError !== null) return false;
    try {
      // A stream left unread: stopped (read again, it throws).
      if (c.active !== null) await c.active.interrupt();
      if (c.status !== "idle") await c.query("ROLLBACK");
      if (this.reset) await this.resetSession(c);
      return c.status === "idle";
    } catch {
      return false;
    }
  }

  private async resetSession(c: Client): Promise<void> {
    if (this.discardAll) {
      try {
        await c.query("DISCARD ALL");
        return;
      } catch (e) {
        // A server before 0.4.6: no DISCARD ALL.
        if (!(e instanceof NucleusError && (e.code === "42601" || e.code === "0A000"))) throw e;
        this.discardAll = false;
      }
    }
    await c.query("RESET ALL");
    await c.query("RESET ROLE");
    await c.query("UNSUBSCRIBE ALL");
  }

  /** Back to `minSize`. */
  private async topUp(): Promise<void> {
    while (!this.closed && this.size() < this.minSize) {
      this.making++;
      let c: Client;
      try {
        c = await this.make();
      } catch {
        this.making--;
        return;
      }
      this.making--;
      if (this.closed) {
        await quietClose(c);
        return;
      }
      this.idle.unshift(new Slot(c));
      this.wake();
    }
  }
}
