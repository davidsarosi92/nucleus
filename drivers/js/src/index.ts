// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// JavaScript/TypeScript driver for nucleus: the nucleus protocol (ncp,
// DOCS.md section 10).  Node.js (Bun, Deno), no dependencies; in a
// browser, browser.ts is the package's entry.
//
//   import { connect } from "nucleus-db";
//   const db = await connect();            // 127.0.0.1:20035, user/password "nucleus"
//   await db.query("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)");
//   await db.query("INSERT INTO t VALUES ($1, $2)", [1, "one"]);
//   const { rows } = await db.query("SELECT id, name FROM t");
//   for await (const row of await db.stream("SELECT id FROM t")) {
//     console.log(row);                    // a large result, as it arrives
//   }
//   for await (const batch of await db.batches("SELECT id FROM t")) {
//     const ids = batch.column(0).values;  // an Int32Array, a column at a time
//   }
//   await db.load("t", { id: new Int32Array([2, 3]), name: ["two", "three"] });
//   await db.copy("COPY t FROM STDIN WITH (FORMAT csv)", createReadStream("t.csv"));
//   await db.close();
//
// Values: boolean, smallint / integer as number, bigint as number (bigint
// beyond 2^53), real (its shortest digits) and double as number, numeric
// as Decimal (exact), text, char(n) and enums as string, bytea as Buffer,
// date / timestamp / timestamptz as Date (UTC; read with millisecond
// precision), time as Time, interval as Interval, inet as Inet, cidr as
// Cidr, uuid as its canonical string, vector as Float32Array, sparsevec
// as SparseVector, arrays as arrays, NULL as null;
// another registered type as Ext (its name and binary form).

import { existsSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import net from "node:net";
import { Duplex } from "node:stream";
import tls from "node:tls";

import { Buffer } from "./bytes.ts";
import { Client, NucleusError, DEFAULT_PORT, parseTarget, setTransport } from "./core.ts";
import type { ConnectOptions } from "./core.ts";
import { PoolOf } from "./pool.ts";
import type { PoolOptions } from "./pool.ts";

export * from "./core.ts";
export { PoolOf, PoolTimeout, PoolClosed } from "./pool.ts";
export type { PoolOptions } from "./pool.ts";

// ------------------------------------------------------------------ a server

/** A TCP connection (TLS from the first byte when asked: DOCS §10) — or,
 * when the host is a path, the server's Unix socket on this machine
 * (`nucleus server --socket`), without TLS. */
setTransport(
  (options) =>
    new Promise<net.Socket>((resolve, reject) => {
      const host = options.host ?? "127.0.0.1";
      const port = options.port ?? DEFAULT_PORT;
      const secure = options.tls === true || options.tlsCa !== undefined;
      const local = host.startsWith("/");
      if (local && secure) {
        reject(new NucleusError("TLS is not offered on a Unix socket"));
        return;
      }
      const s = local
        ? net.createConnection({ path: host })
        : secure
        ? tls.connect({
            host,
            port,
            servername: net.isIP(host) ? undefined : host,
            ca: options.tlsCa === undefined ? undefined : readFileSync(options.tlsCa),
            rejectUnauthorized: options.tlsVerify ?? true,
            cert: options.tlsCert === undefined ? undefined : readFileSync(options.tlsCert),
            key: options.tlsKey === undefined ? undefined : readFileSync(options.tlsKey),
          })
        : net.createConnection({ host, port });
      if (!local) s.setNoDelay(true);
      s.setTimeout(options.timeoutMs ?? 10_000, () =>
        s.destroy(new NucleusError(`cannot connect to ${host}:${port}: timed out`, "08001")),
      );
      s.once(secure ? "secureConnect" : "connect", () => {
        s.setTimeout(0);
        resolve(s);
      });
      s.once("error", (e) => reject(e instanceof NucleusError ? e : new NucleusError(`cannot connect to ${host}:${port}: ${e.message}`, "08001")));
    }),
);

// ----------------------------------------------------- in this process

/** The embedded edition's addon (native/addon.c, PLAN.md §M14.23). */
interface Addon {
  version(): string;
  open(path: string, options: string): object;
  openKey?(path: string, options: string, key: Uint8Array | null): object;
  setBackupKey?(key: Uint8Array | null): void;
  close(db: object): void;
  connect(db: object, onData: (chunk: Buffer | null) => void): object;
  send(conn: object, data: Buffer): boolean;
  end(conn: object): void;
}

let addon: Addon | null = null;

/** The addon: `NUCLEUS_EMBEDDED_ADDON` (a path), the package made for
 *  this platform (`nucleus-db-<platform>-<arch>`), or one built here
 *  (`native/build.sh`). */
function loadAddon(): Addon {
  if (addon) return addon;
  const require = createRequire(import.meta.url);
  const platform = `${process.platform}-${process.arch}`;
  const given = process.env.NUCLEUS_EMBEDDED_ADDON;
  const here = new URL(`../native/${platform}/nucleus.node`, import.meta.url);
  const tried: string[] = [];
  for (const candidate of [given, `nucleus-db-${platform}`, here.pathname]) {
    if (!candidate) continue;
    tried.push(candidate);
    if (candidate.startsWith("/") && !existsSync(candidate)) continue;
    try {
      addon = require(candidate) as Addon;
      return addon;
    } catch (e) {
      if (candidate === given) throw e;
    }
  }
  throw new NucleusError(
    `the embedded edition is not installed (tried ${tried.join(", ")}): install nucleus-db-${platform}, ` +
      "build it (native/build.sh), or set NUCLEUS_EMBEDDED_ADDON",
  );
}

/** Where the addon is an older one than this driver. */
function noKeys(native: Addon): NucleusError {
  return new NucleusError(`the embedded engine ${native.version()} takes no key: 0.5.5 is needed`);
}

/** A session's bytes in this process, as a socket carries them. */
class Session extends Duplex {
  conn: object;
  native: Addon;

  constructor(native: Addon, db: object) {
    super();
    this.native = native;
    this.conn = native.connect(db, (chunk) => {
      if (chunk === null) {
        this.push(null);
        this.destroy();
      } else this.push(chunk);
    });
  }

  override _read(): void {}

  override _write(chunk: Buffer, _encoding: BufferEncoding, done: (e?: Error | null) => void): void {
    done(this.native.send(this.conn, chunk) ? null : new NucleusError("the session has ended"));
  }

  override _final(done: (e?: Error | null) => void): void {
    this.native.end(this.conn);
    done();
  }

  override _destroy(e: Error | null, done: (e?: Error | null) => void): void {
    this.native.end(this.conn);
    done(e);
  }
}

/**
 * A database in this process — the embedded edition (no server): in
 * directory `path` (made if missing) or, for `":memory:"`, in memory,
 * gone when closed.  Each `connect()` is a session on it with the API a
 * server's connection has.  A directory this process has open already is
 * shared; another process's is refused.  There is no login: the
 * directory's file permissions guard it.
 */
export class Database {
  readonly path: string;
  private db: object | null;
  private native: Addon;

  private constructor(native: Addon, path: string, db: object) {
    this.native = native;
    this.path = path;
    this.db = db;
  }

  /**
   * Opens it; `options` as `"cache=64MB; sync=full"`.
   *
   * `encryptionKey` (32 bytes) keeps everything written to the directory
   * encrypted: a new database is made under it, an existing one opens with
   * its own alone.  The error's `code` says what is wrong with it: `28000`
   * (one is needed), `28P01` (another is), `55000` (the database is not
   * encrypted).  Keep the key: without it the data is lost.
   */
  static open(path = ":memory:", options = "", { encryptionKey }: { encryptionKey?: Uint8Array } = {}): Database {
    const native = loadAddon();
    if (encryptionKey !== undefined && native.openKey === undefined) throw noKeys(native);
    try {
      const db = native.openKey?.(path, options, encryptionKey ?? null) ?? native.open(path, options);
      return new Database(native, path, db);
    } catch (e) {
      const code = (e as { code?: unknown }).code;
      throw new NucleusError(
        `cannot open ${path}: ${e instanceof Error ? e.message : String(e)}`,
        typeof code === "string" && /^[0-9A-Z]{5}$/.test(code) ? code : null,
      );
    }
  }

  /** The key (32 bytes) `BACKUP` seals what it writes under, for the
   *  databases in this process; `null`: none any more.  An encrypted
   *  database is not backed up without one (`55000`).  `nucleus restore`
   *  takes it as `--backup-key`, a file of its 64 hexadecimal digits. */
  static setBackupKey(key: Uint8Array | null): void {
    const native = loadAddon();
    if (native.setBackupKey === undefined) throw noKeys(native);
    native.setBackupKey(key);
  }

  /** A new session, as `user` (who it runs as: there is no login). */
  async connect(options: { user?: string; database?: string; clientName?: string } = {}): Promise<Client> {
    const dial = async () => {
      if (this.db === null) throw new NucleusError("the database is closed");
      return new Session(this.native, this.db);
    };
    const c = await Client.hello(await dial(), options);
    c.dial = dial;
    return c;
  }

  /** Closes it: its sessions end (each after its statement), and a
   *  directory is checkpointed and free for others again. */
  close(): void {
    const db = this.db;
    this.db = null;
    if (db !== null) this.native.close(db);
  }
}

/**
 * Opens a connection (the defaults reach a local server as it starts).
 *
 * A connection string instead moves a program between a server and a
 * database in its own process by changing only that string:
 * `"nucleus://user:password@host:port/database?tls=true"` (a server;
 * `tls`, `tls_ca`, `tls_verify`, `tls_cert`, `tls_key`, `token` and
 * `timeout` as parameters), `"file:app.db"` (a database in directory
 * `app.db` in this process, made if missing: the embedded edition; its
 * options as parameters, `file:app.db?cache=64MB`; `encryptionKey` only in
 * `options`) or `":memory:"`.
 * `options` override what the string says.
 */
export async function connect(target: string | ConnectOptions = {}, options: ConnectOptions = {}): Promise<Client> {
  const t = typeof target === "string" ? parseTarget(target) : target;
  if ("file" in t) {
    const db = Database.open(t.file, options.options ?? t.options, options);
    try {
      const c = await db.connect(options);
      c.owned = db;
      return c;
    } catch (e) {
      db.close();
      throw e;
    }
  }
  const all = typeof target === "string" ? { ...t, ...options } : target;
  if (all.encryptionKey !== undefined) throw new NucleusError("encryptionKey is for a database in this process");
  return Client.connect(all);
}

/**
 * A pool of connections to `target` — what `connect` takes: a server's
 * string or options, or `"file:app.db"` / `":memory:"`, a database this
 * process opens once for the pool (closed with it), each connection a
 * session of it.  The pool's options beside the connection's (the
 * driver's README, "A pool").
 */
export class Pool extends PoolOf {
  constructor(target: string | ConnectOptions = {}, options: PoolOptions & ConnectOptions = {}) {
    const { minSize, maxSize, timeoutMs, maxLifetimeMs, maxIdleMs, reset, connect: make, ...conn } = options;
    const pool = { minSize, maxSize, timeoutMs, maxLifetimeMs, maxIdleMs, reset, connect: make };
    let db: Database | null = null;
    if (make === undefined && typeof target === "string") {
      const t = parseTarget(target);
      if ("file" in t) db = Database.open(t.file, conn.options ?? t.options, conn);
    }
    super(db !== null ? () => db.connect(conn) : () => connect(target, conn), pool);
    this.owned = db;
  }
}
