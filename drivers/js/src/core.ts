// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// JavaScript/TypeScript driver for nucleus: the nucleus protocol (ncp,
// DOCS.md section 10) — the part that runs anywhere (Node, Bun, Deno, a
// browser): values, the client, results.  index.ts adds Node's sockets
// and the embedded edition's addon; browser.ts the edition in
// WebAssembly.  No dependencies.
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
// as SparseVector, json as what JSON.parse makes (a plain object as a
// parameter is json; Json(x) sends any value as json), arrays as arrays,
// NULL as null;
// another registered type as Ext (its name and binary form).

import { Buffer } from "./bytes.ts";

export { ColumnKey, COLUMN_FORMAT } from "./columns.ts";
export type { PlainValue } from "./columns.ts";

// 2: registered types (uuid, modules' types) arrive in their binary form;
// 3: smallint, integer, real, bytea, time, inet and cidr in theirs;
// 4: the password is proved by SCRAM-SHA-256, never sent; 5: errors carry
// a hint; 6: results stream, fetched in batches; 7: columnar results; 8: a
// subject's key presented (presentSubjectKey); 9: requests on a
// collection's documents (collection); 10: waiting on a stream
// (waitStream, streamOf).
export const PROTOCOL_VERSION = 17;

/** A server's role, from the Welcome (protocol version 12). */
export const ROLE_PRIMARY = 0;
export const ROLE_REPLICA = 1;
/** A primary taking no writes (no lease, stepped down; a witness). */
export const ROLE_READ_ONLY = 2;
/** Rows a stream asks the server for at a time. */
export const DEFAULT_FETCH = 1000;
/** Rows a columnar batch holds when none is given. */
export const DEFAULT_BATCH = 65536;
const EXT = 11;
const ENUM = 20;
export const DEFAULT_PORT = 20035;
/** Bytes of statements a pipeline sends before it reads their replies:
 *  less than the sockets' buffers hold (DOCS.md section 10, Pipelining). */
export const PIPELINE_WINDOW = 32 << 10;

const EPOCH_MS = Date.UTC(2000, 0, 1);
const DAY_MS = 86_400_000;
const TYPE_NAMES = [
  "unknown", "boolean", "bigint", "double precision", "text", "numeric",
  "date", "timestamp", "timestamptz", "interval", "array", "", "smallint",
  "integer", "real", "bytea", "time", "character", "inet", "cidr",
];

/**
 * An error from the server (`code` is the SQLSTATE; `hint`, what to do about
 * it — the name meant, the cast that would work) or the driver.
 */
export class NucleusError extends Error {
  readonly code: string | null;
  readonly hint: string | null;
  constructor(message: string, code: string | null = null, hint: string | null = null) {
    super(code ? `${message} (${code})` : message);
    this.name = "NucleusError";
    this.code = code;
    this.hint = hint;
  }
}

/** An exact decimal: `mantissa × 10^-scale`. */
export class Decimal {
  readonly mantissa: bigint;
  readonly scale: number;

  constructor(mantissa: bigint, scale: number) {
    this.mantissa = mantissa;
    this.scale = scale;
  }

  /** Parses `"-12.50"`, `"1e3"`. */
  static parse(text: string): Decimal {
    const m = /^\s*([+-]?)(\d*)(?:\.(\d*))?(?:[eE]([+-]?\d+))?\s*$/.exec(text);
    if (!m || (m[2] === "" && (m[3] ?? "") === "")) {
      throw new NucleusError(`invalid numeric: ${JSON.stringify(text)}`, "22P02");
    }
    const frac = m[3] ?? "";
    let mantissa = BigInt((m[2] || "0") + frac);
    let scale = frac.length - Number(m[4] ?? 0);
    if (scale < 0) {
      mantissa *= 10n ** BigInt(-scale);
      scale = 0;
    }
    return new Decimal(m[1] === "-" ? -mantissa : mantissa, scale);
  }

  toString(): string {
    const neg = this.mantissa < 0n;
    const digits = (neg ? -this.mantissa : this.mantissa).toString();
    if (this.scale === 0) return (neg ? "-" : "") + digits;
    const padded = digits.padStart(this.scale + 1, "0");
    const cut = padded.length - this.scale;
    return `${neg ? "-" : ""}${padded.slice(0, cut)}.${padded.slice(cut)}`;
  }

  toNumber(): number {
    return Number(this.toString());
  }

  toJSON(): string {
    return this.toString();
  }
}

/** An interval: months, days and microseconds, kept apart. */
export class Interval {
  readonly months: number;
  readonly days: number;
  readonly micros: bigint;

  constructor(months: number, days: number, micros: bigint) {
    this.months = months;
    this.days = days;
    this.micros = micros;
  }
}

/** A time of day: microseconds since midnight (`24:00:00` included). */
export class Time {
  readonly micros: number;

  constructor(micros: number) {
    this.micros = micros;
  }

  /** Parses `"12:34:56.5"`. */
  static parse(text: string): Time {
    const m = /^(\d{1,2}):(\d{2})(?::(\d{2})(?:\.(\d{1,6}))?)?$/.exec(text.trim());
    if (!m) throw new NucleusError(`invalid time: ${JSON.stringify(text)}`, "22007");
    const us = Number((m[4] ?? "").padEnd(6, "0"));
    return new Time(((Number(m[1]) * 60 + Number(m[2])) * 60 + Number(m[3] ?? 0)) * 1e6 + us);
  }

  toString(): string {
    const p = (n: number) => String(n).padStart(2, "0");
    const s = Math.floor(this.micros / 1e6);
    const us = this.micros % 1e6;
    const frac = us ? "." + String(us).padStart(6, "0").replace(/0+$/, "") : "";
    return `${p(Math.floor(s / 3600))}:${p(Math.floor(s / 60) % 60)}:${p(s % 60)}${frac}`;
  }
}

/** An address's text: dotted IPv4, or IPv6 with the longest run of zero
 * groups as `::` (as nucleus prints it, mapped IPv4 dotted). */
function addressText(b: Buffer): string {
  if (b.length === 4) return Array.from(b).join(".");
  const w = Array.from({ length: 8 }, (_, i) => b.readUInt16BE(2 * i));
  let best = -1;
  let len = 0;
  for (let i = 0; i < 8; ) {
    if (w[i] !== 0) {
      i++;
      continue;
    }
    const start = i;
    while (i < 8 && w[i] === 0) i++;
    if (i - start > len) {
      best = start;
      len = i - start;
    }
  }
  if (len < 2) best = -1;
  if (best === 0 && (len === 6 || (len === 5 && w[5] === 0xffff))) {
    return (len === 5 ? "::ffff:" : "::") + Array.from(b.subarray(12)).join(".");
  }
  let out = "";
  for (let i = 0; i < 8; ) {
    if (i === best) {
      out += "::";
      i += len;
      continue;
    }
    if (out && !out.endsWith(":")) out += ":";
    out += w[i].toString(16);
    i++;
  }
  return out;
}

/** An address's bytes from its text (IPv4 dotted, or IPv6). */
function addressBytes(text: string): Buffer {
  const bad = () => new NucleusError(`invalid address: ${JSON.stringify(text)}`, "22P02");
  if (!text.includes(":")) {
    const parts = text.split(".").map(Number);
    if (parts.length !== 4 || parts.some((n) => !Number.isInteger(n) || n < 0 || n > 255)) throw bad();
    return Buffer.from(parts);
  }
  // An embedded IPv4 tail (`::ffff:1.2.3.4`) as its two groups.
  let t = text;
  const v4 = /(\d+\.\d+\.\d+\.\d+)$/.exec(t);
  if (v4) {
    const b = addressBytes(v4[1]);
    t = t.slice(0, -v4[1].length) + `${b.readUInt16BE(0).toString(16)}:${b.readUInt16BE(2).toString(16)}`;
  }
  const groups = (s: string) => (s === "" ? [] : s.split(":").map((g) => {
    if (!/^[0-9a-fA-F]{1,4}$/.test(g)) throw bad();
    return parseInt(g, 16);
  }));
  const halves = t.split("::");
  if (halves.length > 2) throw bad();
  const head = groups(halves[0]);
  const rest = halves.length === 2 ? groups(halves[1]) : [];
  const fill = 8 - head.length - rest.length;
  if (halves.length === 1 ? fill !== 0 : fill < 1) throw bad();
  const words = [...head, ...Array(halves.length === 2 ? fill : 0).fill(0), ...rest];
  const b = Buffer.alloc(16);
  words.forEach((w, i) => b.writeUInt16BE(w, 2 * i));
  return b;
}

/** An `inet`: an address and its mask length (32 or 128: a host). */
export class Inet {
  readonly bytes: Buffer;
  readonly bits: number;

  constructor(bytes: Buffer, bits?: number) {
    this.bytes = bytes;
    this.bits = bits ?? bytes.length * 8;
  }

  /** Parses `"10.1.2.3/8"`, `"::1"`. */
  static parse(text: string): Inet {
    const [addr, bits] = text.trim().split("/");
    return new Inet(addressBytes(addr), bits === undefined ? undefined : Number(bits));
  }

  /** The address alone. */
  get address(): string {
    return addressText(this.bytes);
  }

  toString(): string {
    return this.bits === this.bytes.length * 8 ? this.address : `${this.address}/${this.bits}`;
  }
}

/** A `cidr`: a network. */
export class Cidr extends Inet {
  static parse(text: string): Cidr {
    const i = Inet.parse(text);
    return new Cidr(i.bytes, i.bits);
  }

  toString(): string {
    return `${this.address}/${this.bits}`;
  }
}

/** A real's 4 bytes as the number of its shortest digits. */
function realOf(f: number): number {
  if (!Number.isFinite(f)) return f;
  for (let p = 1; p <= 9; p++) {
    const n = Number(f.toPrecision(p));
    if (Math.fround(n) === f) return n;
  }
  return f;
}

/** A value of a registered type this driver has no JavaScript type for:
 * the type's name and the value's binary (canonical) form. */
export class Ext {
  readonly typeName: string;
  readonly data: Buffer;

  constructor(typeName: string, data: Buffer) {
    this.typeName = typeName;
    this.data = data;
  }
}

/** A JSON value, as `JSON.parse` makes it. */
export type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };

/** A value to send as `json`: a plain object goes as json by itself; an
 * array goes as an array and a string as text unless wrapped —
 * `new Json([1, 2])`, `new Json("a")`. */
export class Json {
  readonly value: unknown;

  constructor(value: unknown) {
    this.value = value;
  }
}

/** Whether `v` is a plain object (`{…}`, `Object.create(null)`): json. */
function isPlainObject(v: unknown): v is Record<string, unknown> {
  if (typeof v !== "object" || v === null) return false;
  const proto = Object.getPrototypeOf(v);
  return proto === Object.prototype || proto === null;
}

function jsonBytes(v: unknown): Buffer {
  const text = JSON.stringify(v);
  if (text === undefined) throw new NucleusError(`cannot send ${typeof v} as json`);
  return Buffer.from(text, "utf8");
}

/** A `sparsevec`: its dimensions and its non-zero components — positions
 * from 0, ascending, each with its value (the text form counts from 1:
 * `{1:0.5,4:2}/10`). */
export class SparseVector {
  readonly dims: number;
  readonly indices: Uint32Array;
  readonly values: Float32Array;

  constructor(dims: number, indices: ArrayLike<number>, values: ArrayLike<number>) {
    if (indices.length !== values.length) {
      throw new NucleusError("a sparse vector's indices and values differ in number");
    }
    this.dims = dims;
    this.indices = Uint32Array.from(indices);
    this.values = Float32Array.from(values);
  }

  /** From a map of position (from 0) to value; zeros left out. */
  static of(components: Map<number, number> | Record<number, number>, dims: number): SparseVector {
    const pairs = (components instanceof Map ? [...components] : Object.entries(components).map(([k, v]) => [Number(k), v]))
      .filter(([, v]) => v !== 0)
      .sort((a, b) => a[0] - b[0]);
    return new SparseVector(dims, pairs.map((p) => p[0]), pairs.map((p) => p[1]));
  }

  /** The dense components. */
  toArray(): Float32Array {
    const out = new Float32Array(this.dims);
    this.indices.forEach((at, i) => (out[at] = this.values[i]));
    return out;
  }

  toString(): string {
    const body = Array.from(this.indices, (at, i) => `${at + 1}:${realOf(this.values[i])}`).join(",");
    return `{${body}}/${this.dims}`;
  }
}

/** A sparse vector's binary form: dimensions, count, positions, values. */
function sparseBytes(v: SparseVector): Buffer {
  const n = v.indices.length;
  const b = Buffer.alloc(8 + 8 * n);
  b.writeUInt32LE(v.dims, 0);
  b.writeUInt32LE(n, 4);
  for (let i = 0; i < n; i++) {
    b.writeUInt32LE(v.indices[i], 8 + 4 * i);
    b.writeFloatLE(v.values[i], 8 + 4 * n + 4 * i);
  }
  return b;
}

/** A sparse vector from its binary form (`null`: not one). */
function sparseOf(b: Buffer): SparseVector | null {
  if (b.length < 8) return null;
  const n = b.readUInt32LE(4);
  if (b.length !== 8 + 8 * n) return null;
  const at = new Uint32Array(n);
  const vs = new Float32Array(n);
  for (let i = 0; i < n; i++) {
    at[i] = b.readUInt32LE(8 + 4 * i);
    vs[i] = b.readFloatLE(8 + 4 * n + 4 * i);
  }
  return new SparseVector(b.readUInt32LE(0), at, vs);
}

/** A vector's binary form: its components as little-endian float32s. */
function vectorBytes(v: Float32Array): Buffer {
  const b = Buffer.alloc(v.length * 4);
  for (let i = 0; i < v.length; i++) b.writeFloatLE(v[i], i * 4);
  return b;
}

/** A vector from its binary form. */
function vectorOf(b: Buffer): Float32Array {
  const v = new Float32Array(b.length / 4);
  for (let i = 0; i < v.length; i++) v[i] = b.readFloatLE(i * 4);
  return v;
}

/** A uuid's canonical text (`8-4-4-4-12`, lower case) from its 16 bytes. */
export function uuidText(b: Buffer): string {
  const h = b.toString("hex");
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`;
}

export type Value =
  | null
  | boolean
  | number
  | bigint
  | string
  | Decimal
  | Date
  | Interval
  | Time
  | Inet
  | Buffer
  | Uint8Array
  | Float32Array
  | SparseVector
  | Ext
  | Json
  | { [key: string]: JsonValue }
  | Value[];

export interface Column {
  name: string;
  type: string;
  /** The protocol's type tag (tells an enum from a registered type). */
  tag?: number;
}

/** One statement's result. */
export class Result {
  readonly columns: Column[];
  readonly rows: Value[][];
  /** `SELECT`, `INSERT`, `CREATE TABLE`, … */
  readonly command: string;
  /** Rows returned or affected. */
  readonly count: number;

  constructor(columns: Column[], rows: Value[][], command: string, count: number) {
    this.columns = columns;
    this.rows = rows;
    this.command = command;
    this.count = count;
  }

  /** The rows as objects by column name. */
  records(): Record<string, Value>[] {
    return this.rows.map((r) =>
      Object.fromEntries(this.columns.map((c, i) => [c.name, r[i]])),
    );
  }
}

export interface ConnectOptions {
  /** A host name or address — or a path, the server's Unix socket on this
   * machine (`nucleus server --socket`). */
  host?: string;
  port?: number;
  user?: string;
  password?: string;
  database?: string;
  clientName?: string;
  timeoutMs?: number;
  /** TLS, the server's certificate checked against Node's CA certificates
   *  — or against `tlsCa`'s (a PEM file; giving it implies `tls`). */
  tls?: boolean;
  tlsCa?: string;
  /** `false`: encrypt without checking the certificate (anyone can pose as
   *  the server). */
  tlsVerify?: boolean;
  /** A client certificate and its key (PEM files): one naming the user logs
   *  it in without a password, if the server accepts its CA. */
  tlsCert?: string;
  tlsKey?: string;
  /** An OpenID Connect identity token to log in with instead of the
   *  password: it names the user. */
  token?: string;
  /** A database in this process (`connect("file:...")`): how it opens —
   *  `"cache=64MB; sync=full"` (`cache`; `sync` `ordered` or `full`;
   *  `wal` `minimal` or `full`). */
  options?: string;
  /** A database in this process: the key (32 bytes) it is encrypted under,
   *  as `Database.open` takes it. */
  encryptionKey?: Uint8Array;
  /** A server reached over WebSocket (the `web` front end): its URL,
   *  `ws://host:20039/ncp` or `wss://…` — from a browser, Node 22+, Deno
   *  or Bun.  `host`, `port` and `tls` are not used then. */
  webSocket?: string;
  /** A cluster: more servers, `"host:port,host:port"` (`[v6]:port`), tried
   *  after `host` in turn.  With them, outside a transaction block, a
   *  statement a former primary refused (25006) or sent on a connection
   *  that had closed runs again on the server found anew; one whose
   *  connection died while it ran rejects (its outcome unknown) and the
   *  next statement connects anew — inside a transaction block, the next
   *  statement is refused (08007: the transaction is gone) and the one
   *  after connects anew.  What the session set does not come along. */
  hosts?: string;
  /** Which server to settle on: `"primary"` (the default), `"any"`,
   *  `"replica"`, `"prefer-replica"`. */
  target?: string;
  /** Shuffles the servers first: reads spread over the replicas. */
  loadBalance?: boolean;
  /** How long to look for a server again after a failover. */
  failoverTimeoutMs?: number;
  /** A server reached a request at a time over HTTP (the `web` front end):
   *  its URL, `http://host:20039/ncp` or `https://…` — with `fetch`, where
   *  even a WebSocket cannot stay open (serverless and edge functions).
   *  Each request is a session of its own: no transaction across
   *  requests, no live query.  `host`, `port` and `tls` are not used. */
  http?: string;
}

// ------------------------------------------------------------------ values

class Writer {
  parts: Buffer[] = [];

  u8(v: number): this {
    this.parts.push(Buffer.from([v]));
    return this;
  }
  u16(v: number): this {
    const b = Buffer.alloc(2);
    b.writeUInt16LE(v);
    this.parts.push(b);
    return this;
  }
  u32(v: number): this {
    const b = Buffer.alloc(4);
    b.writeUInt32LE(v);
    this.parts.push(b);
    return this;
  }
  i32(v: number): this {
    const b = Buffer.alloc(4);
    b.writeInt32LE(v);
    this.parts.push(b);
    return this;
  }
  i64(v: bigint): this {
    const b = Buffer.alloc(8);
    b.writeBigInt64LE(v);
    this.parts.push(b);
    return this;
  }
  f64(v: number): this {
    const b = Buffer.alloc(8);
    b.writeDoubleLE(v);
    this.parts.push(b);
    return this;
  }
  str(s: string): this {
    const b = Buffer.from(s, "utf8");
    this.u32(b.length);
    this.parts.push(b);
    return this;
  }
  bytes(): Buffer {
    return Buffer.concat(this.parts);
  }

  value(v: Value): this {
    if (v === null || v === undefined) return this.u8(0);
    if (typeof v === "boolean") return this.u8(1).u8(v ? 1 : 0);
    if (typeof v === "bigint") return this.u8(2).i64(BigInt.asIntN(64, v));
    if (typeof v === "number") {
      return Number.isSafeInteger(v) ? this.u8(2).i64(BigInt(v)) : this.u8(3).f64(v);
    }
    if (typeof v === "string") return this.u8(4).str(v);
    if (v instanceof Decimal) {
      const b = Buffer.alloc(16);
      const u = BigInt.asUintN(128, v.mantissa);
      b.writeBigUInt64LE(u & 0xffffffffffffffffn, 0);
      b.writeBigUInt64LE(u >> 64n, 8);
      this.u8(5);
      this.parts.push(b);
      return this.u8(v.scale);
    }
    if (v instanceof Date) {
      // A Date is an instant: timestamptz.
      return this.u8(8).i64(BigInt(v.getTime() - EPOCH_MS) * 1000n);
    }
    if (v instanceof Interval) return this.u8(9).i32(v.months).i32(v.days).i64(v.micros);
    if (v instanceof Time) return this.u8(16).i64(BigInt(v.micros));
    if (v instanceof Inet) {
      // (A Cidr is an Inet too.)
      this.u8(v instanceof Cidr ? 19 : 18).u8(v.bytes.length === 4 ? 4 : 6).u8(v.bits);
      this.parts.push(v.bytes);
      return this;
    }
    if (v instanceof Float32Array) {
      const data = vectorBytes(v);
      this.u8(EXT).str("vector").u32(data.length);
      this.parts.push(data);
      return this;
    }
    if (v instanceof SparseVector) {
      const data = sparseBytes(v);
      this.u8(EXT).str("sparsevec").u32(data.length);
      this.parts.push(data);
      return this;
    }
    if (v instanceof Uint8Array) {
      // A Buffer is one too: bytea.
      this.u8(15).u32(v.length);
      this.parts.push(Buffer.from(v));
      return this;
    }
    if (v instanceof Ext) {
      this.u8(EXT).str(v.typeName).u32(v.data.length);
      this.parts.push(v.data);
      return this;
    }
    if (v instanceof Json || isPlainObject(v)) {
      const data = jsonBytes(v instanceof Json ? v.value : v);
      this.u8(EXT).str("json").u32(data.length);
      this.parts.push(data);
      return this;
    }
    if (Array.isArray(v)) {
      this.u8(10).u32(v.length);
      for (const item of v) this.value(item);
      return this;
    }
    throw new NucleusError(`cannot send ${typeof v} as a nucleus value`);
  }
}

class Reader {
  b: Buffer;
  at = 0;

  constructor(b: Buffer) {
    this.b = b;
  }

  /** An `E` message: SQLSTATE, message and (from version 5) the hint. */
  serverError(): NucleusError {
    const code = this.str();
    const message = this.str();
    const hint = this.at < this.b.length ? this.str() : "";
    return new NucleusError(message, code, hint === "" ? null : hint);
  }
  need(n: number): void {
    if (this.at + n > this.b.length) throw new NucleusError("message too short");
  }
  u8(): number {
    this.need(1);
    return this.b[this.at++];
  }
  u16(): number {
    this.need(2);
    const v = this.b.readUInt16LE(this.at);
    this.at += 2;
    return v;
  }
  u32(): number {
    this.need(4);
    const v = this.b.readUInt32LE(this.at);
    this.at += 4;
    return v;
  }
  i32(): number {
    this.need(4);
    const v = this.b.readInt32LE(this.at);
    this.at += 4;
    return v;
  }
  i64(): bigint {
    this.need(8);
    const v = this.b.readBigInt64LE(this.at);
    this.at += 8;
    return v;
  }
  u64(): bigint {
    this.need(8);
    const v = this.b.readBigUInt64LE(this.at);
    this.at += 8;
    return v;
  }
  str(): string {
    const n = this.u32();
    this.need(n);
    const s = this.b.toString("utf8", this.at, this.at + n);
    this.at += n;
    return s;
  }

  value(): Value {
    const tag = this.u8();
    switch (tag) {
      case 0:
        return null;
      case 1:
        return this.u8() !== 0;
      case 2: {
        const v = this.i64();
        return v >= BigInt(Number.MIN_SAFE_INTEGER) && v <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(v) : v;
      }
      case 3: {
        this.need(8);
        const v = this.b.readDoubleLE(this.at);
        this.at += 8;
        return v;
      }
      case 4:
        return this.str();
      case 5: {
        this.need(17);
        const lo = this.b.readBigUInt64LE(this.at);
        const hi = this.b.readBigUInt64LE(this.at + 8);
        this.at += 16;
        return new Decimal(BigInt.asIntN(128, (hi << 64n) | lo), this.u8());
      }
      case 6:
        return new Date(EPOCH_MS + this.i32() * DAY_MS);
      case 7:
      case 8:
        return new Date(EPOCH_MS + Number(this.i64() / 1000n));
      case 9:
        return new Interval(this.i32(), this.i32(), this.i64());
      case 12: {
        this.need(2);
        const v = this.b.readInt16LE(this.at);
        this.at += 2;
        return v;
      }
      case 13:
        return this.i32();
      case 14: {
        this.need(4);
        const v = this.b.readFloatLE(this.at);
        this.at += 4;
        return realOf(v);
      }
      case 15: {
        const n = this.u32();
        this.need(n);
        const data = Buffer.from(this.b.subarray(this.at, this.at + n));
        this.at += n;
        return data;
      }
      case 16:
        return new Time(Number(this.i64()));
      case 18:
      case 19: {
        const family = this.u8();
        const bits = this.u8();
        const n = family === 4 ? 4 : 16;
        this.need(n);
        const data = Buffer.from(this.b.subarray(this.at, this.at + n));
        this.at += n;
        return tag === 18 ? new Inet(data, bits) : new Cidr(data, bits);
      }
      case 10: {
        const n = this.u32();
        const items: Value[] = [];
        for (let i = 0; i < n; i++) items.push(this.value());
        return items;
      }
      case EXT: {
        const name = this.str();
        const n = this.u32();
        this.need(n);
        const data = Buffer.from(this.b.subarray(this.at, this.at + n));
        this.at += n;
        if (name === "vector") return vectorOf(data);
        if (name === "json") return JSON.parse(data.toString("utf8")) as Value;
        if (name === "sparsevec") {
          const sv = sparseOf(data);
          if (sv) return sv;
        }
        return name === "uuid" && n === 16 ? uuidText(data) : new Ext(name, data);
      }
      default:
        throw new NucleusError(`unknown value tag ${tag}`);
    }
  }
}

/** The client's side of a SCRAM-SHA-256 exchange (RFC 5802). */
/** One DER element: its tag, its contents, and what follows. */
function der(b: Buffer): [number, Buffer, Buffer] {
  let n = b[1];
  let i = 2;
  if (n & 0x80) {
    const k = n & 0x7f;
    n = b.subarray(2, 2 + k).reduce((a, x) => a * 256 + x, 0);
    i = 2 + k;
  }
  return [b[0], b.subarray(i, i + n), b.subarray(i + n)];
}

/** Signature algorithm OIDs (hex DER) → the hash of their
 *  tls-server-end-point (RFC 5929: SHA-256 for MD5 and SHA-1). */
const END_POINT_HASHES: Record<string, string> = {
  "2a864886f70d010104": "sha256",
  "2a864886f70d010105": "sha256",
  "2a864886f70d01010b": "sha256",
  "2a864886f70d01010c": "sha384",
  "2a864886f70d01010d": "sha512",
  "2a8648ce3d0401": "sha256",
  "2a8648ce3d040302": "sha256",
  "2a8648ce3d040303": "sha384",
  "2a8648ce3d040304": "sha512",
};

const subtle = () => globalThis.crypto.subtle;
/** Bytes as WebCrypto takes them. */
const source = (b: Uint8Array) => b as Uint8Array<ArrayBuffer>;
const HASHES: Record<string, string> = { sha256: "SHA-256", sha384: "SHA-384", sha512: "SHA-512" };

/** A certificate's tls-server-end-point value, or null. */
async function serverEndPoint(cert: Buffer): Promise<Buffer | null> {
  let hash: string | undefined;
  try {
    const body = der(cert)[1];
    const algorithm = der(der(body)[2])[1];
    hash = END_POINT_HASHES[der(algorithm)[1].toString("hex")];
  } catch {
    return null;
  }
  if (hash === undefined) return null;
  return Buffer.from(await subtle().digest(HASHES[hash], source(cert)));
}

async function hmac(key: Uint8Array, data: Uint8Array | string): Promise<Buffer> {
  const k = await subtle().importKey("raw", source(key), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  return Buffer.from(await subtle().sign("HMAC", k, source(typeof data === "string" ? Buffer.from(data) : data)));
}

/** The client's side of SCRAM-SHA-256 (RFC 5802), on WebCrypto; over TLS
 *  bound to the session (SCRAM-SHA-256-PLUS) when the server offers it,
 *  else saying it could have been ("y"), so a stripped offer is caught. */
class Scram {
  private readonly password: Buffer;
  private readonly bare: string;
  private readonly gs2: string;
  private readonly binding: Buffer;
  private auth: Buffer = Buffer.alloc(0);
  private serverKey: Buffer = Buffer.alloc(0);

  constructor(password: string, binding: Buffer | null = null, offered = false) {
    this.password = Buffer.from(password, "utf8");
    const nonce = globalThis.crypto.getRandomValues(new Uint8Array(18));
    this.bare = `n=,r=${Buffer.from(nonce).toString("base64")}`;
    this.gs2 = binding === null ? "n,," : offered ? "p=tls-server-end-point,," : "y,,";
    this.binding = binding !== null && offered ? binding : Buffer.alloc(0);
  }

  first(): string {
    return `${this.gs2}${this.bare}`;
  }

  async respond(serverFirst: string): Promise<string> {
    const attrs = new Map(serverFirst.split(",").map((p) => [p[0], p.slice(2)] as [string, string]));
    const nonce = attrs.get("r") ?? "";
    const own = this.bare.slice(5);
    // More iterations than a second's work: a server holding the client in
    // the key derivation (the engine's SCRAM_MAX_ITERATIONS).
    const iterations = Number(attrs.get("i"));
    if (!nonce.startsWith(own) || nonce.length === own.length || !Number.isInteger(iterations) || iterations < 1 || iterations > 1_000_000)
      throw new NucleusError("malformed SCRAM message");
    const key = await subtle().importKey("raw", source(this.password), "PBKDF2", false, ["deriveBits"]);
    const salt = source(Buffer.from(attrs.get("s") ?? "", "base64"));
    const salted = Buffer.from(
      await subtle().deriveBits({ name: "PBKDF2", hash: "SHA-256", salt, iterations }, key, 256),
    );
    const clientKey = await hmac(salted, "Client Key");
    const stored = Buffer.from(await subtle().digest("SHA-256", source(clientKey)));
    this.serverKey = await hmac(salted, "Server Key");
    const c = Buffer.concat([Buffer.from(this.gs2, "utf8"), this.binding]).toString("base64");
    const withoutProof = `c=${c},r=${nonce}`;
    this.auth = Buffer.from(`${this.bare},${serverFirst},${withoutProof}`, "utf8");
    const signature = await hmac(stored, this.auth);
    const proof = Buffer.from(clientKey.map((b, i) => b ^ signature[i]));
    return `${withoutProof},p=${proof.toString("base64")}`;
  }

  async verify(serverFinal: string): Promise<void> {
    const want = await hmac(this.serverKey, this.auth);
    const got = Buffer.from(serverFinal.slice(2), "base64");
    // Compared in full, whatever differs first.
    let diff = got.length ^ want.length;
    for (let i = 0; i < want.length; i++) diff |= (got[i] ?? 0) ^ want[i];
    if (diff !== 0) throw new NucleusError("the server could not prove it knows the password");
  }
}

function frame(kind: string, body: Buffer): Buffer {
  const h = Buffer.alloc(5);
  h.write(kind, 0, "latin1");
  h.writeUInt32LE(body.length, 1);
  return Buffer.concat([h, body]);
}

// -------------------------------------------------------------- the client

/** What a connection runs over: a Node socket or stream (a TCP or TLS
 *  socket, the embedded edition's session) or the browser edition's
 *  session — the part of a Duplex the client uses. */
export interface Socket {
  write(b: Uint8Array): boolean;
  end(b: Uint8Array, done: () => void): void;
  destroy(): void;
  on(event: "data", f: (chunk: Buffer) => void): unknown;
  on(event: "error", f: (e: Error) => void): unknown;
  on(event: "close", f: () => void): unknown;
  once(event: "drain", f: () => void): unknown;
  /** A TLS socket's: true. */
  encrypted?: boolean;
  /** A TLS socket's: the server's certificate. */
  getPeerCertificate?(): { raw?: Buffer };
  /** A session that cannot wait mid-statement (the browser's): COPY data
   *  goes with its COPY, and a stream's batches come without being asked
   *  for (its result bounded: 256 MB). */
  eager?: boolean;
}

/** How `Client.connect` reaches a server (Node's sockets: index.ts). */
let transport: ((options: ConnectOptions) => Promise<Socket>) | null = null;

/** The nucleus protocol over a WebSocket to `url` (`ws://…/ncp`, the
 * server's `web` front end, PLAN.md section M16.6b): its binary messages
 * carry the protocol's bytes, as a TCP connection would.  The platform's
 * `WebSocket` (a browser's, Node 22+'s, Deno's, Bun's).  Over `wss://` the
 * connection counts as encrypted (a password a directory checks may be
 * sent), with no channel binding: a page cannot see the certificate. */
export function openWebSocket(url: string, timeoutMs = 10_000): Promise<Socket> {
  const WS = (globalThis as { WebSocket?: new (url: string, protocol: string) => WebSocketLike }).WebSocket;
  if (WS === undefined) return Promise.reject(new NucleusError("no WebSocket here: Node 22 or later, a browser, Deno or Bun"));
  return new Promise<Socket>((resolve, reject) => {
    const ws = new WS(url, "ncp");
    ws.binaryType = "arraybuffer";
    const on: { data: ((c: Buffer) => void)[]; error: ((e: Error) => void)[]; close: (() => void)[] } = {
      data: [],
      error: [],
      close: [],
    };
    let open = false;
    const timer = setTimeout(() => {
      ws.close();
      reject(new NucleusError(`cannot connect to ${url}: timed out`, "08001"));
    }, timeoutMs);
    const socket: Socket = {
      write(b: Uint8Array) {
        ws.send(b);
        return true;
      },
      end(b: Uint8Array, done: () => void) {
        if (b.length > 0) ws.send(b);
        ws.close(1000);
        done();
      },
      destroy() {
        ws.close();
      },
      on(event: "data" | "error" | "close", f: never) {
        (on[event] as unknown[]).push(f);
      },
      once() {
        // A write never waits (WebSocket buffers it): no "drain".
      },
      encrypted: url.startsWith("wss:"),
    } as Socket;
    ws.onopen = () => {
      open = true;
      clearTimeout(timer);
      resolve(socket);
    };
    ws.onmessage = (e: { data: unknown }) => {
      const chunk = Buffer.from(new Uint8Array(e.data as ArrayBuffer));
      for (const f of on.data) f(chunk);
    };
    ws.onerror = () => {
      if (!open) {
        clearTimeout(timer);
        reject(new NucleusError(`cannot connect to ${url}`, "08001"));
      } else for (const f of on.error) f(new NucleusError(`the WebSocket to ${url} failed`));
    };
    ws.onclose = () => {
      if (open) for (const f of on.close) f();
    };
  });
}

/** The nucleus protocol a request at a time over HTTP to `url`
 * (`http://…/ncp`, the server's `web` front end, PLAN.md section M16.6b
 * W2), with the platform's `fetch`: what the client writes in one turn of
 * the event loop is one `POST`, its body the messages; the reply's body is
 * the server's answers, in a session of its own that ends with the
 * request.  The caller is named in each: `Authorization: Basic` (the
 * server takes a password only over TLS or from its own machine) or
 * `Bearer` (`token`).  Eager, as a session that cannot wait mid-statement:
 * COPY data goes with its COPY, results come whole.  A refused login (a
 * `401`) is the connection's error. */
export function openHttp(url: string, options: ConnectOptions): Socket {
  const fetchFn = (globalThis as { fetch?: FetchLike }).fetch;
  if (fetchFn === undefined) throw new NucleusError("no fetch here: Node 18 or later, a browser, Deno or Bun");
  const query = new URLSearchParams({ version: String(PROTOCOL_VERSION), database: options.database ?? "nucleus" });
  if (options.clientName !== undefined) query.set("client", options.clientName);
  const headers: Record<string, string> = { "Content-Type": "application/vnd.nucleus.ncp" };
  if (options.token !== undefined) {
    headers.Authorization = `Bearer ${options.token}`;
    if (options.user !== undefined) query.set("user", options.user);
  } else if (options.password !== undefined || options.user !== undefined) {
    const pair = Buffer.from(`${options.user ?? "nucleus"}:${options.password ?? "nucleus"}`);
    headers.Authorization = `Basic ${pair.toString("base64")}`;
  } else {
    headers.Authorization = `Basic ${Buffer.from("nucleus:nucleus").toString("base64")}`;
  }
  const target = `${url}?${query}`;
  const on: { data: ((c: Buffer) => void)[]; error: ((e: Error) => void)[]; close: (() => void)[] } = {
    data: [],
    error: [],
    close: [],
  };
  let pending: Uint8Array[] = [];
  let scheduled = false;
  let failed: Error | null = null;
  // Requests answered in the order they went.
  let chain: Promise<void> = Promise.resolve();
  const fail = (e: Error) => {
    failed = e;
    for (const f of on.error) f(e);
  };
  // The last request ended in a transaction block, which ended with it.
  let leftOpen = false;
  const send = () => {
    scheduled = false;
    const body = Buffer.concat(pending);
    pending = [];
    chain = chain.then(async () => {
      if (failed !== null) return;
      if (leftOpen) {
        // What went on after BEGIN would run outside the transaction it
        // was meant for: refused, each message answered with the error.
        leftOpen = false;
        const refused = refuseAll(body, socket.version);
        if (refused.length > 0) for (const f of on.data) f(refused);
        return;
      }
      let reply: Awaited<ReturnType<FetchLike>>;
      try {
        reply = await fetchFn(target, { method: "POST", headers, body });
      } catch (e) {
        return fail(new NucleusError(`cannot reach ${url}: ${(e as Error).message}`));
      }
      const bytes = Buffer.from(new Uint8Array(await reply.arrayBuffer()));
      if (reply.status !== 200) {
        const text = bytes.toString("utf8").trim();
        const m = /^([0-9A-Z]{5}): ([\s\S]*)$/.exec(text);
        return fail(m ? new NucleusError(m[2], m[1]) : new NucleusError(`${url} answered ${reply.status}: ${text}`));
      }
      socket.version = Number(reply.headers.get("Nucleus-Protocol") ?? PROTOCOL_VERSION);
      leftOpen = lastStatus(bytes) !== 0;
      if (bytes.length > 0) for (const f of on.data) f(bytes);
    });
  };
  const socket: Socket & { version: number; ask(): Promise<void> } = {
    write(b: Uint8Array) {
      pending.push(b);
      if (!scheduled) {
        scheduled = true;
        queueMicrotask(send);
      }
      return true;
    },
    end(_b: Uint8Array, done: () => void) {
      // Bye: there is no session to end.
      done();
    },
    destroy() {
      failed ??= new NucleusError("closed");
    },
    on(event: "data" | "error" | "close", f: never) {
      (on[event] as unknown[]).push(f);
    },
    once() {
      // A write never waits: no "drain".
    },
    encrypted: url.startsWith("https:"),
    eager: true,
    version: PROTOCOL_VERSION,
    /** An empty request: the login checked, the version learnt. */
    ask() {
      send();
      return chain.then(() => {
        if (failed !== null) throw failed;
      });
    },
  } as Socket & { version: number; ask(): Promise<void> };
  return socket;
}

/** The transaction status of the last Ready among `bytes`' messages (0
 *  idle; none: 0). */
function lastStatus(bytes: Buffer): number {
  let status = 0;
  for (let at = 0; at + 5 <= bytes.length; ) {
    const n = bytes.readUInt32LE(at + 1);
    if (bytes[at] === 0x52 /* R */) status = bytes[at + 5];
    at += 5 + n;
  }
  return status;
}

/** The answer to each message among `body` that is answered (a query, a
 *  request on documents, a wait, a subject's key): the error that a
 *  transaction cannot span requests over HTTP, and Ready. */
function refuseAll(body: Buffer, version: number): Buffer {
  const out: Buffer[] = [];
  const error = new Writer()
    .str("25000")
    .str(
      "over HTTP each request is a session of its own: the transaction begun in the last one " +
        "ended with it, rolled back — send BEGIN … COMMIT in one request (one query, a pipeline, executeMany)",
    );
  if (version >= 5) error.str("");
  const e = frame("E", error.bytes());
  const ready = frame("R", Buffer.from([0]));
  for (let at = 0; at + 5 <= body.length; ) {
    if ("QOwk".includes(String.fromCharCode(body[at]))) out.push(e, ready);
    at += 5 + body.readUInt32LE(at + 1);
  }
  return Buffer.concat(out);
}

/** What of `fetch` the driver uses. */
type FetchLike = (
  url: string,
  init: { method: string; headers: Record<string, string>; body: Uint8Array },
) => Promise<{ status: number; headers: { get(name: string): string | null }; arrayBuffer(): Promise<ArrayBuffer> }>;

/** What of a WebSocket the driver uses. */
interface WebSocketLike {
  binaryType: string;
  send(b: Uint8Array): void;
  close(code?: number): void;
  onopen: (() => void) | null;
  onmessage: ((e: { data: unknown }) => void) | null;
  onerror: (() => void) | null;
  onclose: (() => void) | null;
}

/** Sets how `Client.connect` reaches a server. */
export function setTransport(t: (options: ConnectOptions) => Promise<Socket>): void {
  transport = t;
}

/** How one statement runs (`Client.query`, `queryAll`). */
export interface QueryOptions {
  /** Aborted, it cancels this statement — and no other of the
   *  connection's, whenever it comes: not sent yet, it is not sent;
   *  running, the server is asked, over a connection of its own, to stop
   *  it (protocol version 17); ended, nothing.  A cancelled statement
   *  rejects with `57014`, and the connection goes on.  A database in this
   *  process, HTTP and an older server cannot stop one that runs: it goes
   *  to its end. */
  signal?: AbortSignal;
}

const cancelled = () => new NucleusError("canceling statement due to user request", "57014");

type Message = { kind: string; body: Buffer };
type Status = "idle" | "transaction" | "failed";

/** A connection to a nucleus server, or to a database in this process. */
export class Client {
  socket: Socket;
  /** A database this connection closes with it (`connect("file:...")`). */
  owned: { close(): unknown } | null = null;
  /** COPY data sent with its COPY (see `Socket`). */
  eager: boolean;
  /** Bytes received and not yet delivered: chunks, joined only once a
   *  whole frame is in (joining at every chunk would copy a large frame
   *  over and over — quadratic in its size). */
  chunks: Buffer[] = [];
  received = 0;
  waiting: ((m: Message | Error) => void) | null = null;
  closedError: Error | null = null;
  queue: Promise<unknown> = Promise.resolve();
  /** The transaction status after the last query. */
  status: Status = "idle";
  serverVersion = "";
  sessionId = 0;
  /** A second connection to its server (null: none can be made). */
  dial: (() => Promise<Socket>) | null = null;
  /** The session's secret, for a cancellation (protocol version 17). */
  secret: Buffer | null = null;
  /** `Q`, `O`, `w` and `k` messages sent, as the server counts them. */
  requests = 0;
  /** The protocol version agreed with the server. */
  version = PROTOCOL_VERSION;
  /** A stream the server is still sending. */
  active: Stream<unknown> | null = null;
  /** In eager mode, a COPY's data gathered to go with it. */
  collected: Buffer[] | null = null;
  /** Over HTTP: each request a session of its own (no live query). */
  stateless = false;
  /** The server's role (`ROLE_*`; null before protocol version 12). */
  role: number | null = null;
  /** The newest commit token a Ready brought (kept across reconnects). */
  lastCommit = 0n;
  /** The server settled on. */
  serverHost = "";
  serverPort = 0;
  /** A cluster's settings (several servers), for reconnecting. */
  again: ConnectOptions | null = null;
  /** It failed inside a transaction block: the next statement is refused
   *  (08007), not run alone on another server. */
  lostTransaction = false;

  constructor(socket: Socket) {
    this.socket = socket;
    this.eager = socket.eager === true;
    this.attach(socket);
  }

  /** Takes `socket`'s events (those of a socket no longer its own are
   *  dropped: a reconnect's). */
  private attach(socket: Socket): void {
    socket.on("data", (chunk: Buffer) => {
      if (this.socket !== socket) return;
      this.chunks.push(chunk);
      this.received += chunk.length;
      this.deliver();
    });
    const fail = (e: Error) => {
      if (this.socket !== socket) return;
      this.closedError = e;
      const w = this.waiting;
      this.waiting = null;
      w?.(e);
    };
    socket.on("error", (e: Error) => fail(e instanceof NucleusError ? e : new NucleusError(e.message, "08006")));
    socket.on("close", () => fail(new NucleusError("the server closed the connection", "08006")));
  }

  /** The first chunk holding at least `n` bytes (the chunks joined if
   *  they must be). */
  head(n: number): Buffer {
    if (this.chunks[0].length < n) this.chunks = [Buffer.concat(this.chunks, this.received)];
    return this.chunks[0];
  }

  deliver(): void {
    if (!this.waiting || this.received < 5) return;
    const n = this.head(5).readUInt32LE(1);
    if (this.received < 5 + n) return;
    const b = this.head(5 + n);
    const m = {
      kind: b.toString("latin1", 0, 1),
      body: b.subarray(5, 5 + n),
    };
    if (b.length === 5 + n) this.chunks.shift();
    else this.chunks[0] = b.subarray(5 + n);
    this.received -= 5 + n;
    const w = this.waiting;
    this.waiting = null;
    w(m);
  }

  read(): Promise<Message> {
    return new Promise((resolve, reject) => {
      if (this.closedError && this.received < 5) return reject(this.closedError);
      this.waiting = (m) => (m instanceof Error ? reject(m) : resolve(m));
      this.deliver();
    });
  }

  setStatus(body: Buffer): void {
    this.status = body[0] === 1 ? "transaction" : body[0] === 2 ? "failed" : "idle";
    // Version 12: the session's commit token.
    if (body.length >= 9) {
      const t = body.readBigUInt64LE(1);
      if (t > this.lastCommit) this.lastCommit = t;
    }
  }

  /** The first of the servers (`hosts`) that is what `target` asks for. */
  static async connectCluster(options: ConnectOptions): Promise<Client> {
    const target = options.target ?? "primary";
    if (!["primary", "any", "replica", "prefer-replica"].includes(target)) {
      throw new NucleusError(`target ${target}: primary, any, replica or prefer-replica`, "22023");
    }
    const servers: [string, number][] = [[options.host ?? "127.0.0.1", options.port ?? DEFAULT_PORT]];
    for (const one of (options.hosts ?? "").split(",")) if (one.trim()) servers.push(parseServer(one.trim()));
    if (options.loadBalance) {
      for (let i = servers.length - 1; i > 0; i--) {
        const j = Math.floor(Math.random() * (i + 1));
        [servers[i], servers[j]] = [servers[j], servers[i]];
      }
    }
    let last: Error = new NucleusError("no server to connect to", "08006");
    let fallback: Client | null = null;
    for (const [host, port] of servers) {
      let c: Client;
      try {
        c = await Client.connect({ ...options, host, port, hosts: undefined, target: undefined });
      } catch (e) {
        last = e as Error;
        continue;
      }
      // Without a role (an older server): taken for a primary.
      const role = c.role ?? ROLE_PRIMARY;
      if (target === "any" || (target === "primary" && role === ROLE_PRIMARY) || (target.endsWith("replica") && role === ROLE_REPLICA)) {
        await fallback?.close();
        c.again = options;
        return c;
      }
      if (target === "prefer-replica" && role === ROLE_PRIMARY && fallback === null) {
        fallback = c;
        continue;
      }
      const what = role === ROLE_REPLICA ? "a replica" : role === ROLE_PRIMARY ? "a primary" : "a primary taking no writes";
      last = new NucleusError(`${host}:${port} is ${what}`, "08006");
      await c.close();
    }
    if (fallback !== null) {
      fallback.again = options;
      return fallback;
    }
    throw last;
  }

  /** Connects anew to the server the target asks for, looking for up to
   *  `failoverTimeoutMs` (a replica being elected).  What the session set
   *  does not come along; the commit token does. */
  async reconnect(): Promise<void> {
    const options = this.again;
    if (options === null) throw new NucleusError("reconnect: the connection was made with one host");
    const until = Date.now() + (options.failoverTimeoutMs ?? 30_000);
    let wait = 50;
    let n: Client;
    for (;;) {
      try {
        n = await Client.connectCluster(options);
        break;
      } catch (e) {
        if (Date.now() + wait >= until) throw e;
        await new Promise((r) => setTimeout(r, wait));
        wait = Math.min(wait * 2, 1000);
      }
    }
    // Its socket made this one's; the old one closed.
    const old = this.socket;
    const socket = n.socket;
    n.socket = old;
    this.socket = socket;
    old.destroy();
    this.chunks = n.chunks;
    this.received = n.received;
    this.closedError = n.closedError;
    this.waiting = null;
    this.attach(socket);
    this.status = n.status;
    this.version = n.version;
    this.serverVersion = n.serverVersion;
    this.sessionId = n.sessionId;
    this.dial = n.dial;
    this.secret = n.secret;
    this.requests = n.requests;
    this.role = n.role;
    this.serverHost = n.serverHost;
    this.serverPort = n.serverPort;
    this.eager = n.eager;
    this.active = null;
    if (n.lastCommit > this.lastCommit) this.lastCommit = n.lastCommit;
    this.lostTransaction = false;
  }

  /** Waits until this server's snapshot has commit `token`, at most
   *  `timeoutMs`: whether it does. */
  async waitCommit(token: bigint, timeoutMs: number): Promise<boolean> {
    return (await this.query("SELECT nc_wait_commit($1, $2)", [token, timeoutMs])).rows[0][0] === true;
  }

  static async connect(options: ConnectOptions = {}): Promise<Client> {
    if (options.http === undefined && options.webSocket === undefined && (options.hosts || (options.target ?? "primary") !== "primary")) {
      return Client.connectCluster(options);
    }
    if (options.http !== undefined) {
      // No Hello: each request logs in by its Authorization; an empty one
      // first, so a wrong password fails here as anywhere.
      const socket = openHttp(options.http, options) as Socket & { version: number; ask(): Promise<void> };
      const c = new Client(socket);
      c.stateless = true;
      await socket.ask();
      c.version = socket.version;
      return c;
    }
    if (options.webSocket !== undefined) {
      const url = options.webSocket;
      const dial = () => openWebSocket(url, options.timeoutMs);
      const c = await Client.hello(await dial(), options);
      c.dial = dial;
      return c;
    }
    if (transport === null) {
      throw new NucleusError("no network here: a browser reaches a database in the page (file:, :memory:), not a server");
    }
    const open = transport;
    const c = await Client.hello(await open(options), options);
    c.dial = () => open(options);
    c.serverHost = options.host ?? "127.0.0.1";
    c.serverPort = options.port ?? DEFAULT_PORT;
    return c;
  }

  /** Says Hello over `socket`, a connection already made (a server's, or
   *  a session's in this process), and logs in. */
  static async hello(socket: Socket, options: ConnectOptions): Promise<Client> {
    const c = new Client(socket);
    const hello = new Writer()
      .u16(PROTOCOL_VERSION)
      .str(options.user ?? "nucleus")
      .str(options.database ?? "nucleus")
      .str("")
      .str(options.clientName ?? "nucleus-js")
      .bytes();
    socket.write(frame("H", hello));
    let scram: Scram | null = null;
    let proven = false;
    for (;;) {
      const m = await c.read();
      const r = new Reader(m.body);
      if (m.kind === "A") {
        const msg = r.str();
        let reply: string | null;
        if (scram === null && options.token !== undefined) {
          // OAUTHBEARER's initial response (RFC 7628).
          if (!msg.split(" ").includes("OAUTHBEARER")) throw new NucleusError("the server does not take bearer tokens");
          socket.write(frame("a", new Writer().str(`n,,\x01auth=Bearer ${options.token}\x01\x01`).bytes()));
          continue;
        }
        if (scram === null && msg.split(" ").includes("PLAIN") && !msg.split(" ").includes("SCRAM-SHA-256")) {
          // A directory checks this role's password: the password itself
          // (RFC 4616), never without TLS.
          if (socket.encrypted !== true) throw new NucleusError("the server asks for the password itself, which needs TLS");
          socket.write(frame("a", new Writer().str(`\0${options.user ?? "nucleus"}\0${options.password ?? ""}`).bytes()));
          continue;
        }
        if (scram === null) {
          const offered = msg.split(" ");
          if (!offered.includes("SCRAM-SHA-256")) throw new NucleusError(`unsupported authentication ${msg}`);
          const cert = socket.encrypted === true ? socket.getPeerCertificate?.().raw : undefined;
          const binding = cert === undefined ? null : await serverEndPoint(cert);
          scram = new Scram(options.password ?? "nucleus", binding, offered.includes("SCRAM-SHA-256-PLUS"));
          reply = scram.first();
        } else if (msg.startsWith("v=")) {
          await scram.verify(msg);
          proven = true;
          reply = null;
        } else {
          reply = await scram.respond(msg);
        }
        if (reply !== null) socket.write(frame("a", new Writer().str(reply).bytes()));
      } else if (m.kind === "W") {
        // A server that asked for the password proves it knows it, or it is
        // another's (RFC 5802 §5).
        if (scram !== null && !proven) {
          socket.destroy();
          throw new NucleusError("the server could not prove it knows the password");
        }
        c.version = r.u16();
        c.serverVersion = r.str();
        c.sessionId = r.u32();
        if (c.version >= 12) c.role = r.u8();
        if (c.version >= 17) c.secret = Buffer.from(m.body.subarray(m.body.length - 16));
      } else if (m.kind === "R") {
        c.setStatus(m.body);
        return c;
      } else if (m.kind === "E") {
        const e = r.serverError();
        socket.destroy();
        throw e;
      } else {
        throw new NucleusError(`unexpected message ${m.kind}`);
      }
    }
  }

  /** Asks the server, over a connection of its own, to stop this session's
   *  request `n` alone: whether it was still to be answered. */
  private async cancelRequest(n: number): Promise<boolean> {
    if (this.dial === null || this.secret === null) return false;
    const body = new Writer().u16(PROTOCOL_VERSION).u32(this.sessionId).bytes();
    const number = new Writer().i64(BigInt(n)).bytes();
    const c = new Client(await this.dial());
    try {
      c.socket.write(frame("q", Buffer.concat([body, this.secret, number])));
      const m = await c.read();
      const r = new Reader(m.body);
      if (m.kind === "E") throw r.serverError();
      r.str();
      return r.u64() !== 0n;
    } finally {
      c.socket.destroy();
    }
  }

  /** Runs `sql`; the result of each statement.  A failing statement
   * rejects with its error.  `options.signal` cancels it: see
   * `QueryOptions`. */
  queryAll(sql: string, params: Value[] = [], options: QueryOptions = {}): Promise<Result[]> {
    const signal = options.signal;
    if (signal?.aborted) return Promise.reject(cancelled());
    // A stream left unfinished is closed first: one result at a time.
    void this.active?.interrupt();
    const run = async (): Promise<Result[]> => {
      if (signal === undefined) return whole();
      // Aborted while it waited its turn: not sent.
      if (signal.aborted) throw cancelled();
      // While it runs, `requests` is this statement's number.
      const stop = () => void this.cancelRequest(this.requests).catch(() => undefined);
      signal.addEventListener("abort", stop, { once: true });
      try {
        return await whole();
      } finally {
        signal.removeEventListener("abort", stop);
      }
    };
    const whole = async (): Promise<Result[]> => {
      if (this.again === null) {
        this.sendQuery(sql, params, 0, 0);
        const [results, error] = await this.replies();
        if (error) throw error;
        return results;
      }
      // A cluster: the failover's rules (`hosts`).
      if (this.lostTransaction) {
        // Its transaction went with the connection: not run alone on the
        // new server (but a ROLLBACK, which has nothing left to do).
        await this.reconnect();
        if (!/^\s*(rollback|abort)\b/i.test(sql)) {
          throw new NucleusError("the connection was lost inside a transaction block: its work is gone", "08007");
        }
      }
      const idle = this.status === "idle";
      // Closed while idle — before this statement was sent (nothing ran)
      // or under the one before (which failed): connect anew.  A failed
      // read always leaves the socket closed, so this is the whole rule.
      if (idle && this.closedError !== null) await this.reconnect();
      this.sendQuery(sql, params, 0, 0);
      let results: Result[];
      let error: NucleusError | null;
      try {
        [results, error] = await this.replies();
      } catch (e) {
        if (!idle) this.lostTransaction = true;
        throw e;
      }
      if (error !== null && error.code === "25006" && idle && results.length === 0 && (this.again.target ?? "primary") === "primary") {
        // The first statement refused by a former primary: nothing ran.
        await this.reconnect();
        this.sendQuery(sql, params, 0, 0);
        [results, error] = await this.replies();
      }
      if (error) throw error;
      return results;
    };
    // One query at a time on a connection.
    const next = this.queue.then(run, run);
    this.queue = next.catch(() => undefined);
    return next;
  }

  /** Runs `sql`'s statements with every value as its text — the
   * server's rendering, as `ncsql` shows it — and resolves with the
   * results of those that ran and the error that stopped them (`null`
   * if none): for tools that show what a script did, such as the
   * console's playground.  Never rejects for a statement's error. */
  queryText(sql: string): Promise<{ results: Result[]; error: NucleusError | null }> {
    void this.active?.interrupt();
    const run = async () => {
      this.sendQuery(sql, [], 1, 0);
      const [results, error] = await this.replies();
      return { results, error };
    };
    const next = this.queue.then(run, run);
    this.queue = next.catch(() => undefined);
    return next;
  }

  /**
   * Runs each of `statements` — `[sql, params]` pairs, or SQL alone —
   * sent without waiting for the replies before (pipelined): a round trip
   * for many.  In each one's place its `Result` (a text of several
   * statements: its last one's) or its error (a `NucleusError`, not
   * thrown).  Each runs as if sent alone: one that fails does not stop
   * the rest (inside a transaction block the rest fail as the block has).
   * No COPY FROM STDIN.  They go out `PIPELINE_WINDOW` bytes at a time,
   * the replies read before more is sent.
   */
  pipeline(statements: (string | [string, Value[]])[]): Promise<(Result | NucleusError)[]> {
    void this.active?.interrupt();
    const run = async (): Promise<(Result | NucleusError)[]> => {
      const out: (Result | NucleusError)[] = [];
      let at = 0;
      while (at < statements.length) {
        const window: Buffer[] = [];
        let size = 0;
        let end = at;
        while (end < statements.length) {
          const s = statements[end];
          const [sql, params] = typeof s === "string" ? [s, []] : s;
          const m = frame("Q", this.queryBody(sql, params, 0, 0));
          // Over HTTP a request is a session: the whole pipeline in one.
          if (end > at && size + m.length > PIPELINE_WINDOW && !this.stateless) break;
          window.push(m);
          size += m.length;
          end++;
        }
        this.requests += window.length;
        this.socket.write(Buffer.concat(window, size));
        for (; at < end; at++) {
          const [results, error] = await this.replies();
          out.push(error ?? results[results.length - 1] ?? new Result([], [], "", 0));
        }
      }
      return out;
    };
    const next = this.queue.then(run, run);
    this.queue = next.catch(() => undefined);
    return next;
  }

  /**
   * Runs `sql` once for each of `rows` (its parameters), pipelined, all
   * or none: outside a transaction block in one of their own (one commit
   * for all), inside one in it.  The rows affected or returned, all told;
   * the first failure rejects — nothing it ran outside a block stays (a
   * block it ran in has failed).
   */
  async executeMany(sql: string, rows: Value[][]): Promise<number> {
    if (rows.length === 0) return 0;
    const own = this.status === "idle";
    const statements: [string, Value[]][] = rows.map((r) => [sql, r]);
    if (own) {
      statements.unshift(["BEGIN", []]);
      statements.push(["COMMIT", []]);
    }
    let count = 0;
    for (const r of await this.pipeline(statements)) {
      if (r instanceof NucleusError) throw r;
      count += r.count;
    }
    return count;
  }

  /** The replies to one `Q`, up to its `R`: the results, and the error
   *  that ended them (or null). */
  private async replies(): Promise<[Result[], NucleusError | null]> {
    {
      const results: Result[] = [];
      let error: NucleusError | null = null;
      let columns: Column[] | null = null;
      let rows: Value[][] = [];
      for (;;) {
        const m = await this.read();
        const r = new Reader(m.body);
        switch (m.kind) {
          case "C":
            columns = readColumns(r);
            rows = [];
            break;
          case "D": {
            const row: Value[] = [];
            for (let i = 0; i < (columns?.length ?? 0); i++) row.push(r.value());
            rows.push(row);
            break;
          }
          case "K": {
            const command = r.str();
            const count = Number(r.u64());
            results.push(new Result(columns ?? [], columns ? rows : [], command, count));
            columns = null;
            rows = [];
            break;
          }
          case "E":
            error = r.serverError();
            break;
          case "I":
            // A COPY wants data this call has none of.
            this.refuseCopy();
            break;
          case "R":
            this.setStatus(m.body);
            return [results, error];
          default:
            throw new NucleusError(`unexpected message ${m.kind}`);
        }
      }
    }
  }

  /** Presents `secret` — 32 bytes only the user has (a passkey's PRF
   * output, a device's key) — for `subject`: this session then reads and
   * writes the subject's sealed rows whose key its user holds (nucleus
   * DOCS.md §8.40).  A message of its own, never a statement's text; the
   * server keeps it in the session's memory only.  A secret that does not
   * open the subject's key rejects with 28000. */
  presentSubjectKey(subject: string, secret: Uint8Array): Promise<void> {
    return this.subjectKey(0, subject, secret);
  }

  /** Gives `subject`'s key into its user's keeping, wrapped under `secret`
   * (32 bytes; an administrator's call): from then on only a session that
   * presents it opens the subject's sealed rows. */
  holdSubjectKey(subject: string, secret: Uint8Array): Promise<void> {
    return this.subjectKey(1, subject, secret);
  }

  private subjectKey(action: number, subject: string, secret: Uint8Array): Promise<void> {
    if (secret.length !== 32) return Promise.reject(new NucleusError("a subject's secret is 32 bytes"));
    if (this.version < 8) {
      return Promise.reject(
        new NucleusError(`the server speaks version ${this.version} of the protocol; subject keys need 8`, "0A000"),
      );
    }
    void this.active?.interrupt();
    const run = async (): Promise<void> => {
      const body = new Writer().u8(action).str(subject).u32(32).bytes();
      this.requests++;
      this.socket.write(frame("k", Buffer.concat([body, Buffer.from(secret)])));
      let error: NucleusError | null = null;
      for (;;) {
        const m = await this.read();
        if (m.kind === "E") error = new Reader(m.body).serverError();
        else if (m.kind === "R") {
          this.setStatus(m.body);
          if (error) throw error;
          return;
        } else throw new NucleusError(`unexpected message ${m.kind}`);
      }
    };
    const next = this.queue.then(run, run);
    this.queue = next.catch(() => undefined);
    return next;
  }

  /** A collection's documents (nucleus DOCS.md section 10, *Documents*):
   * MongoDB's requests — find, count, insert, update, replace, delete —
   * each one message, run by the server as one statement in this
   * connection's transaction. */
  collection(name: string): Collection {
    return new Collection(this, name);
  }

  /** A stream's entries (`CREATE STREAM`, nucleus DOCS.md section 8.43):
   * appended, consumed by a group in this connection's transaction,
   * waited for. */
  streamOf(name: string): StreamOf {
    return new StreamOf(this, name);
  }

  /** A task queue's tasks (`CREATE QUEUE`, nucleus DOCS.md section 8.45):
   * added, taken under a lease, finished with their work, failed. */
  queueOf(name: string): QueueOf {
    return new QueueOf(this, name);
  }

  /** Subscribes to a query (`SUBSCRIBE`, nucleus DOCS.md section 8.47):
   * its result now, kept by `Subscription.changes` as commits change it.
   * `params` are bound now.  Not inside a transaction. */
  async subscribe(sql: string, params: Value[] = []): Promise<Subscription> {
    if (this.stateless) {
      throw new NucleusError("a live query needs a connection that stays open: ws://, wss:// or nucleus://, not http://", "0A000");
    }
    const name = "nc_live_" + ++subscriptions;
    const r = await this.query("SUBSCRIBE " + name + " AS " + sql, params);
    const s = new Subscription(this, name, r.columns.slice(2));
    s.apply(r.rows);
    return s;
  }

  /**
   * One round of sync (nucleus DOCS.md section 8.48), this client the
   * device — usually a database in this process — and `server` the
   * server: the device's request (`SYNC REQUEST`), the server's answer
   * (`SYNC $1`), the answer applied here (`SYNC APPLY $1`).  With
   * `waitMs`, a server with nothing to send waits up to that long for a
   * change to the device's shapes.  Both go as their text, so no number
   * passes through a JavaScript number.  A failure on the way loses
   * nothing: run the round again.
   *
   * A large shape's first copy comes in parts: then this is as many
   * exchanges as it takes, each part kept as it comes.
   */
  async sync(server: Client, waitMs?: number): Promise<void> {
    let req = waitMs == null ? "SYNC REQUEST" : `SYNC REQUEST WAIT ${Math.max(0, Math.trunc(waitMs))}`;
    for (;;) {
      const request = await this.textValue(req, []);
      const answer = await server.textValue("SYNC $1", [request]);
      const r = await this.query("SYNC APPLY $1", [answer]);
      if (r.command !== "SYNC APPLY MORE") return;
      req = "SYNC REQUEST";
    }
  }

  /** Rounds of `sync` until this device has nothing left to send (at
   * most `rounds`); whether it got there. */
  async syncSettle(server: Client, rounds = 10): Promise<boolean> {
    for (let i = 0; i < rounds; i++) {
      await this.sync(server);
      if ((await this.syncPending()) === 0) return true;
    }
    return false;
  }

  /** This device's writes not yet answered by the server. */
  async syncPending(): Promise<number> {
    const r = await this.query("SELECT count(*)::int FROM nc_catalog.sync_outbox");
    return Number(r.rows[0][0]);
  }

  /** The one value of a one-row statement, as its text. */
  private textValue(sql: string, params: Value[]): Promise<string> {
    void this.active?.interrupt();
    const run = async (): Promise<string> => {
      this.sendQuery(sql, params, 1, 0);
      const [results, error] = await this.replies();
      if (error) throw error;
      const v = results[results.length - 1]?.rows[0]?.[0];
      if (typeof v !== "string") throw new NucleusError(`${sql}: no text`);
      return v;
    };
    const next = this.queue.then(run, run);
    this.queue = next.catch(() => undefined);
    return next;
  }

  /** Waits until stream `stream` has an entry after `after`, or
   * `timeoutMs` has passed — one message, the server waiting without
   * holding a transaction.  The stream's newest `seq`. */
  waitStream(stream: string, after: number | bigint, timeoutMs: number): Promise<number> {
    if (this.version < 10) {
      return Promise.reject(
        new NucleusError(`the server speaks version ${this.version} of the protocol; waiting on a stream needs 10`, "0A000"),
      );
    }
    void this.active?.interrupt();
    const run = async (): Promise<number> => {
      const w = new Writer().str(stream).i64(BigInt(after)).u32(timeoutMs);
      this.requests++;
      this.socket.write(frame("w", w.bytes()));
      const [results, error] = await this.replies();
      if (error) throw error;
      return Number(results[results.length - 1].rows[0][0]);
    };
    const next = this.queue.then(run, run);
    this.queue = next.catch(() => undefined);
    return next;
  }

  /** Sends a document request (`O`) and reads its result. */
  document(op: number, name: string, parts: DocumentParts): Promise<Result> {
    if (this.version < 9) {
      return Promise.reject(
        new NucleusError(`the server speaks version ${this.version} of the protocol; document requests need 9`, "0A000"),
      );
    }
    void this.active?.interrupt();
    const run = async (): Promise<Result> => {
      const w = new Writer()
        .u8(op)
        .u8((parts.many ? 1 : 0) | (parts.upsert ? 2 : 0))
        .str(name)
        .str(documentText(parts.filter))
        .str(documentText(parts.body))
        .str(documentText(parts.sort))
        .i64(BigInt(parts.skip ?? 0))
        .i64(BigInt(parts.limit ?? 0));
      this.requests++;
      this.socket.write(frame("O", w.bytes()));
      const [results, error] = await this.replies();
      if (error) throw error;
      return results[results.length - 1];
    };
    const next = this.queue.then(run, run);
    this.queue = next.catch(() => undefined);
    return next;
  }

  /** Sends `Q`: rows `fetch` at a time (0: all at once; from version 6). */
  sendQuery(sql: string, params: Value[], format: number, fetch: number): void {
    this.requests++;
    this.socket.write(frame("Q", this.queryBody(sql, params, format, fetch)));
  }

  /** The body of a `Q`. */
  queryBody(sql: string, params: Value[], format: number, fetch: number): Buffer {
    const w = new Writer().str(sql).u8(format);
    if (this.version >= 6) w.u32(fetch);
    w.u16(params.length);
    for (const p of params) w.value(p);
    return w.bytes();
  }

  /**
   * Runs one statement and returns a `Stream` of its rows, read as they
   * arrive (`for await`): the server sends `fetch` rows, then waits until
   * they are read, so a result of any size takes a batch of memory.
   * Closing it early — leaving the loop, `close()`, or running another
   * statement — stops the statement; stopped by another statement, its
   * next read throws (it does not end as if its rows were all read).  An
   * error before the first row rejects here; after rows, from the
   * iteration.
   */
  stream(sql: string, params: Value[] = [], options: { fetch?: number } = {}): Promise<Stream> {
    return this.open(new Stream(this, options.fetch || DEFAULT_FETCH), sql, params);
  }

  /**
   * Runs one statement and returns its result as `Batches`: `Batch` after
   * `Batch` of `rows` rows, each column a typed array (`Int32Array`,
   * `Float64Array`, `BigInt64Array`, …) read in place, without a value
   * per cell (protocol version 7).  As `stream` otherwise.
   */
  batches(sql: string, params: Value[] = [], options: { rows?: number } = {}): Promise<Batches> {
    if (this.version < 7) return Promise.reject(new NucleusError("columnar results need protocol version 7"));
    return this.open(new Batches(this, options.rows || DEFAULT_BATCH), sql, params);
  }

  private open<S extends Stream<unknown>>(s: S, sql: string, params: Value[]): Promise<S> {
    void this.active?.interrupt();
    let release: () => void = () => {};
    const held = new Promise<void>((resolve) => (release = resolve));
    s.release = release;
    this.active = s;
    const run = () => s.start(sql, params);
    const started = this.queue.then(run, run);
    s.op = started.catch(() => undefined);
    // The connection is the stream's until it ends.
    this.queue = started.then(() => held, () => undefined);
    return started.then(() => s);
  }

  /** Answers a `COPY` that wants data with `f`. */
  refuseCopy(): void {
    this.socket.write(
      frame("f", new Writer().str("this call sends no data: use Client.copy or load for COPY FROM STDIN").bytes()),
    );
  }

  /**
   * Runs `COPY … FROM STDIN` (`sql`) with `data` — a string, bytes, or an
   * (async) iterable of them such as a file's read stream — in the text or
   * CSV format the statement names; the rows stored.  One statement: a bad
   * row stores nothing (its error names the line).
   */
  copy(sql: string, data: CopyData): Promise<number> {
    return this.copyWith(sql, async () => [], async () => {
      for await (const chunk of chunksOf(data)) if (chunk.length) await this.write(frame("d", chunk));
    });
  }

  /**
   * Loads `data` into `table` in one statement (`COPY … FROM STDIN` as
   * columnar batches): rows (arrays of values), or columns by name (typed
   * arrays — `Int32Array`, `Float64Array`, `BigInt64Array`, … — or arrays,
   * `null` for NULL).  `options.columns` names the table's columns the data
   * fills (default: the columns' names; every column, in order, for rows).
   * Returns the rows stored; a bad row stores nothing.
   */
  load(table: string, data: Value[][] | Record<string, ArrayLike<Value> | ColumnValues>, options: { columns?: string[] } = {}): Promise<number> {
    const { names, cols, rows } = columnsOf(data, options.columns);
    const target = names ? ` (${names.map((n) => ident(n)).join(", ")})` : "";
    const columnsFor = () => this.columnsOf(`SELECT ${names ? names.map((n) => ident(n)).join(", ") : "*"} FROM ${ident(table, true)} LIMIT 0`);
    return this.copyWith(`COPY ${ident(table, true)}${target} FROM STDIN`, columnsFor, async (announced) => {
      if (announced.length !== cols.length) {
        throw new NucleusError(`${cols.length} columns of data for ${announced.length} columns`);
      }
      for (let start = 0; start < rows; start += DEFAULT_BATCH) {
        await this.write(frame("B", encodeBatch(announced, cols, start, Math.min(rows, start + DEFAULT_BATCH))));
      }
    });
  }

  /** Writes, waiting while the connection is full. */
  private async write(b: Buffer): Promise<void> {
    if (this.collected !== null) this.collected.push(b);
    else if (!this.socket.write(b)) await new Promise<void>((resolve) => this.socket.once("drain", resolve));
  }

  /** A query's columns, its rows not read (a `LIMIT 0` query). */
  private async columnsOf(sql: string): Promise<Column[]> {
    this.sendQuery(sql, [], 0, 0);
    const [results, error] = await this.replies();
    if (error) throw error;
    return results[results.length - 1]?.columns ?? [];
  }

  /** Sends a COPY, then `send(columns)` its data, then `e` (or `f` when
   *  sending failed); the rows stored.  Eager (a session that cannot wait
   *  mid-statement): the data gathered first — its columns from
   *  `columnsFor` — and sent with the COPY in one write. */
  private copyWith(sql: string, columnsFor: () => Promise<Column[]>, send: (columns: Column[]) => Promise<void>): Promise<number> {
    void this.active?.interrupt();
    const run = async (): Promise<number> => {
      if (this.version < 7) throw new NucleusError("COPY FROM STDIN needs protocol version 7");
      if (this.eager) {
        const columns = await columnsFor();
        this.collected = [];
        try {
          await send(columns);
          this.requests++;
          const all = [frame("Q", this.queryBody(sql, [], 0, 0)), ...this.collected, frame("e", Buffer.alloc(0))];
          this.socket.write(Buffer.concat(all));
        } finally {
          this.collected = null;
        }
      } else this.sendQuery(sql, [], 0, 0);
      let first: Message | null = await this.read();
      let failure: unknown = null;
      if (this.eager && first.kind === "I") first = null;
      else if (first.kind === "I") {
        const columns = readColumns(new Reader(first.body));
        first = null;
        try {
          await send(columns);
          this.socket.write(frame("e", Buffer.alloc(0)));
        } catch (e) {
          failure = e;
          const why = `the client could not send its data: ${e instanceof Error ? e.message : String(e)}`;
          this.socket.write(frame("f", new Writer().str(why).bytes()));
        }
      }
      let count = 0;
      let error: NucleusError | null = null;
      for (;;) {
        const m = first ?? (await this.read());
        first = null;
        const r = new Reader(m.body);
        if (m.kind === "K") {
          r.str();
          count = Number(r.u64());
        } else if (m.kind === "E") error = r.serverError();
        else if (m.kind === "R") {
          this.setStatus(m.body);
          // The client's own failure, before the server's answer to it.
          if (failure) throw failure;
          if (error) throw error;
          return count;
        } else if (m.kind !== "C" && m.kind !== "D") throw new NucleusError(`unexpected message ${m.kind}`);
      }
    };
    const next = this.queue.then(run, run);
    this.queue = next.catch(() => undefined);
    return next;
  }

  /** Runs one statement (or several: the last one's result).
   * `options.signal` cancels it: see `QueryOptions`. */
  async query(sql: string, params: Value[] = [], options: QueryOptions = {}): Promise<Result> {
    const all = await this.queryAll(sql, params, options);
    return all[all.length - 1] ?? new Result([], [], "", 0);
  }

  /**
   * Keeps a memory in a memory store (`CREATE MEMORY STORE`) for
   * `subject` — `REMEMBER`: merged into a current memory of the subject
   * with the same or nearly the same text, else added.  `expires`: a
   * `Date`, or an interval from now (an `Interval` or a text such as
   * `"7 days"`).  `replaces`: the id of the memory this one contradicts,
   * which is closed (kept as history).  The memory's id, and what was
   * done: `"inserted"`, `"merged"` or `"replaced"`.
   */
  async remember(
    store: string,
    subject: string,
    content: string,
    options: { kind?: string; confidence?: number; expires?: Date | Interval | string; source?: string; replaces?: string } = {},
  ): Promise<{ id: string; action: string }> {
    const params: Value[] = [content, subject];
    const param = (v: Value, cast?: string): string => {
      params.push(v);
      return cast ? `CAST($${params.length} AS ${cast})` : `$${params.length}`;
    };
    let sql = `REMEMBER $1 FOR $2 IN ${ident(store)}`;
    if (options.kind != null) sql += ` AS ${param(options.kind)}`;
    if (options.confidence != null) sql += ` CONFIDENCE ${param(options.confidence, "real")}`;
    const e = options.expires;
    if (e instanceof Date) sql += ` EXPIRES ${param(e)}`;
    else if (e != null) sql += ` EXPIRES now() + ${param(e, "interval")}`;
    if (options.source != null) sql += ` SOURCE ${param(options.source)}`;
    if (options.replaces != null) sql += ` REPLACING ${param(String(options.replaces), "text")}`;
    const [id, action] = (await this.query(sql, params)).rows[0];
    return { id: id as string, action: action as string };
  }

  /**
   * The subject's current memories most relevant to `query` — full-text
   * and semantic search fused — best first: id, kind, content,
   * confidence, seen, valid_from, source, created, last_seen, score,
   * as_of (the commit read: a citation is an id and its as_of, read again
   * by `AS OF COMMIT`).
   */
  async recall(store: string, subject: string, query: string, k = 10): Promise<Record<string, Value>[]> {
    const r = await this.query(`SELECT * FROM recall('${store.replace(/'/g, "''")}', $1, $2, $3)`, [subject, query, k]);
    return r.records();
  }

  /** Deletes the memory `id`; whether there was one. */
  async forget(store: string, id: string): Promise<boolean> {
    const r = await this.query(`DELETE FROM ${ident(store)} WHERE id = CAST(CAST($1 AS text) AS uuid)`, [String(id)]);
    return r.count > 0;
  }

  /**
   * Erases every row of `subject` from every table with subject columns
   * (`FORGET SUBJECT`; a memory store's `subject` is one, `ALTER TABLE …
   * SET SUBJECT (column)` marks others) — all of them or, if any is out of
   * reach, none — then scrubs the files of what held them.  The erasure
   * record's number (`nc_catalog.erasures`), the rows deleted, whether the
   * scrub ran through and the places the search after it still found one
   * of their values in (0 is the proof; `null`: not searched).
   */
  async forgetSubject(
    subject: string | number | bigint,
  ): Promise<{ erasure: number; rows: number; scrubbed: boolean; found: number | null }> {
    const r = await this.query("FORGET SUBJECT CAST($1 AS text)", [String(subject)]);
    const [erasure, rows, scrubbed, found] = r.rows[0];
    return {
      erasure: Number(erasure),
      rows: Number(rows),
      scrubbed: scrubbed === true,
      found: found == null ? null : Number(found),
    };
  }

  /** BEGIN, `fn`, then COMMIT — or ROLLBACK if it throws. */
  async transaction<T>(fn: (client: Client) => Promise<T>): Promise<T> {
    await this.query("BEGIN");
    try {
      const v = await fn(this);
      await this.query(this.status === "failed" ? "ROLLBACK" : "COMMIT");
      return v;
    } catch (e) {
      await this.query("ROLLBACK");
      throw e;
    }
  }

  /** Says Bye and closes (and the database it opened, if it did). */
  async close(): Promise<void> {
    await this.queue;
    await new Promise<void>((resolve) => this.socket.end(frame("X", Buffer.alloc(0)), () => resolve()));
    const db = this.owned;
    this.owned = null;
    await db?.close();
  }
}

function readColumns(r: Reader): Column[] {
  const n = r.u16();
  const columns: Column[] = [];
  for (let i = 0; i < n; i++) {
    const name = r.str();
    const tag = r.u8();
    const type =
      tag === 10
        ? `${TYPE_NAMES[r.u8()] ?? "unknown"}[]`
        : tag === EXT || tag === ENUM
          ? r.str()
          : TYPE_NAMES[tag] ?? "unknown";
    columns.push({ name, type, tag });
  }
  return columns;
}

/**
 * One statement's rows as they arrive (`Client.stream`): iterate it with
 * `for await`; `columns`, and once every row is read `command` and
 * `count`.
 */
/** A document request's parts. */
interface DocumentParts {
  filter?: unknown;
  body?: unknown;
  sort?: unknown;
  skip?: number;
  limit?: number;
  many?: boolean;
  upsert?: boolean;
}

/** A filter, document, update, projection or sort as JSON text: a string
 * as it is, `undefined` / `null` empty, a list of `[field, direction]`
 * pairs (a sort) as such, anything else `JSON.stringify`'d (an object's
 * keys in their order). */
function documentText(part: unknown): string {
  if (part === undefined || part === null) return "";
  if (typeof part === "string") return part;
  return JSON.stringify(part);
}

/** Options of a find. */
export interface FindOptions {
  /** Which fields: `{ name: 1 }` or `{ secret: 0 }`. */
  projection?: unknown;
  /** The order: `{ age: -1, name: 1 }`, its keys in their order. */
  sort?: unknown;
  skip?: number;
  /** At most this many (0: all). */
  limit?: number;
}

/** What an update or a replacement did. */
export interface UpdateResult {
  matched: number;
  /** The documents it changed. */
  modified: number;
  /** The `_id` of the document an upsert inserted, else `null`. */
  upsertedId: Value;
}

/** How many subscriptions this process made: their names. */
let subscriptions = 0;

/** One row's change in a live query's batch: `diff` copies of `row` came
 * (+n) or went (-n); an update is a -1 and a +1. */
export interface Change {
  diff: number;
  row: Value[];
}

/** Whether two values are the same (bytes, dates, arrays and objects by
 * what they hold). */
function sameValue(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (a === null || b === null || typeof a !== "object" || typeof b !== "object") {
    return typeof a === "bigint" || typeof b === "bigint" ? String(a) === String(b) : false;
  }
  if (a instanceof Date && b instanceof Date) return a.getTime() === b.getTime();
  if (a instanceof Uint8Array && b instanceof Uint8Array) {
    return a.length === b.length && a.every((x, i) => x === b[i]);
  }
  if (Array.isArray(a) && Array.isArray(b)) {
    return a.length === b.length && a.every((x, i) => sameValue(x, b[i]));
  }
  const ka = Object.keys(a as object);
  const kb = Object.keys(b as object);
  return (
    ka.length === kb.length &&
    ka.every((k) => sameValue((a as Record<string, unknown>)[k], (b as Record<string, unknown>)[k]))
  );
}

/** A live query (`Client.subscribe(sql, params)`): `rows` its result as of
 * the last batch, kept on this side — the first in the query's order, rows
 * that come after appended, rows gone taken out; `changes(timeoutMs)` the
 * next batch, applied; `close()`. */
export class Subscription {
  readonly client: Client;
  /** Its name in the session (`CHANGES` and `UNSUBSCRIBE` take it). */
  readonly name: string;
  /** The query's columns. */
  readonly columns: Column[];
  /** The result as of the last batch. */
  readonly rows: Value[][] = [];
  /** The commit the last batch was read at (`nc_ts`). */
  at = 0;

  constructor(client: Client, name: string, columns: Column[]) {
    this.client = client;
    this.name = name;
    this.columns = columns;
  }

  /** The next batch (`CHANGES … WAIT`), applied to `rows`: waiting up to
   * `timeoutMs` for a commit that changes the result; `[]` when none came
   * in time.  An error ends the subscription on the server (its table
   * dropped, a privilege taken back). */
  async changes(timeoutMs = 0): Promise<Change[]> {
    const r = await this.client.query("CHANGES " + this.name + " WAIT $1", [timeoutMs]);
    return this.apply(r.rows);
  }

  /** `rows` as objects by column name. */
  records(): Record<string, Value>[] {
    return this.rows.map((r) => Object.fromEntries(this.columns.map((c, i) => [c.name, r[i]])));
  }

  /** Ends it (`UNSUBSCRIBE`). */
  async close(): Promise<void> {
    await this.client.query("UNSUBSCRIBE " + this.name);
  }

  /** A batch's rows `(nc_ts, nc_diff, columns…)` applied. */
  apply(rows: Value[][]): Change[] {
    const out: Change[] = [];
    for (const r of rows) {
      this.at = Number(r[0]);
      const diff = Number(r[1]);
      const row = r.slice(2);
      if (diff > 0) {
        for (let i = 0; i < diff; i++) this.rows.push(row);
      } else {
        for (let i = 0; i < -diff; i++) {
          const at = this.rows.findIndex((x) => sameValue(x, row));
          if (at < 0) throw new NucleusError("a live query's batch took out a row it did not hold", "XX000");
          this.rows.splice(at, 1);
        }
      }
      out.push({ diff, row });
    }
    return out;
  }
}

/** A stream's entries (`Client.streamOf(name)`): `append` a row (an
 * object by column), `consume` a group's next entries in the connection's
 * transaction, `position`, `wait`, and `process` — a group's next batch
 * handled exactly once. */
export class StreamOf {
  readonly client: Client;
  readonly name: string;

  constructor(client: Client, name: string) {
    this.client = client;
    this.name = name;
  }

  /** Appends an entry: `values` by column; its `seq` and `time` are the
   * commit's.  In the connection's transaction. */
  async append(values: Record<string, Value>): Promise<void> {
    const names = Object.keys(values);
    const marks = names.map((_, i) => "$" + (i + 1)).join(", ");
    const columns = names.map((n) => ident(n)).join(", ");
    await this.client.query(
      "INSERT INTO " + ident(this.name) + " (" + columns + ") VALUES (" + marks + ")",
      names.map((n) => values[n]),
    );
  }

  /** Group `group`'s next entries, at most `limit`, as objects (`seq`
   * first); its position moves past them in the connection's transaction
   * — committed with the work done on them, or not at all. */
  async consume(group: string, limit = 100): Promise<Record<string, Value>[]> {
    const r = await this.client.query("CONSUME FROM " + ident(this.name) + " GROUP " + ident(group) + " LIMIT $1", [
      limit,
    ]);
    return r.records();
  }

  /** Group `group`'s position: the last `seq` it consumed. */
  async position(group: string): Promise<number> {
    const r = await this.client.query("SELECT stream_position($1, $2)", [this.name, group]);
    return Number(r.rows[0][0]);
  }

  /** `Client.waitStream` on this stream. */
  wait(after: number | bigint, timeoutMs: number): Promise<number> {
    return this.client.waitStream(this.name, after, timeoutMs);
  }

  /** One batch for `group`, exactly once: in a transaction, its next
   * entries (waiting up to `timeoutMs` for one when there is none) given
   * to `work`, which does its work on this connection; then the commit,
   * the group's position with it.  A conflict (another consumer of the
   * group took them) runs it again; an error of `work` rolls all back and
   * is thrown.  How many entries were processed (0: none came in time).
   * Not inside a transaction of the caller's. */
  async process(
    group: string,
    work: (entries: Record<string, Value>[]) => Promise<void> | void,
    options: { limit?: number; timeoutMs?: number } = {},
  ): Promise<number> {
    const timeout = options.timeoutMs ?? 0;
    let waited = false;
    for (;;) {
      await this.client.query("BEGIN");
      try {
        const entries = await this.consume(group, options.limit ?? 100);
        if (entries.length === 0) {
          const at = await this.position(group);
          await this.client.query("ROLLBACK");
          if (waited || timeout === 0) return 0;
          await this.wait(at, timeout);
          waited = true;
          continue;
        }
        await work(entries);
        await this.client.query("COMMIT");
        return entries.length;
      } catch (e) {
        if (this.client.status !== "idle") await this.client.query("ROLLBACK");
        if (!(e instanceof NucleusError && e.code === "40001")) throw e;
      }
    }
  }
}

/** A task a queue's `take` leased: `id`, `attempt`, then the queue's
 * columns. */
export type Task = Record<string, Value>;

/** A task queue's tasks (`Client.queueOf(name)`): `add` a task (an object
 * by column), `take` the next ones under a lease, `finish` one in the
 * connection's transaction (its work's), `fail` one, and `process` —
 * tasks taken and each done exactly once. */
export class QueueOf {
  readonly client: Client;
  readonly name: string;

  constructor(client: Client, name: string) {
    this.client = client;
    this.name = name;
  }

  /** Adds a task: `values` by column — the queue's own `priority` (lower
   * first) and `available_at` (a delay) among them if given.  In the
   * connection's transaction.  Its id. */
  async add(values: Record<string, Value> = {}): Promise<number> {
    const names = Object.keys(values);
    const sql =
      names.length === 0
        ? "INSERT INTO " + ident(this.name) + " DEFAULT VALUES RETURNING id"
        : "INSERT INTO " +
          ident(this.name) +
          " (" +
          names.map((n) => ident(n)).join(", ") +
          ") VALUES (" +
          names.map((_, i) => "$" + (i + 1)).join(", ") +
          ") RETURNING id";
    const r = await this.client.query(
      sql,
      names.map((n) => values[n]),
    );
    return Number(r.rows[0][0]);
  }

  /** The next available tasks, at most `limit`, leased for `leaseMs`
   * (absent: the queue's lease) — `TAKE`, a transaction of its own unless
   * the connection is in one. */
  async take(limit = 1, leaseMs?: number): Promise<Task[]> {
    const lease = leaseMs === undefined ? "" : " LEASE interval '" + Math.trunc(leaseMs) + " milliseconds'";
    const r = await this.client.query("TAKE FROM " + ident(this.name) + " LIMIT " + Math.max(Math.trunc(limit), 1) + lease);
    return r.records();
  }

  /** Finishes `task` (deleted, in the connection's transaction — the one
   * its work is in); `55000` if its attempt no longer holds it. */
  async finish(task: Task): Promise<void> {
    await this.client.query("FINISH TASK $1 OF " + ident(this.name) + " ATTEMPT $2", [task.id, task.attempt]);
  }

  /** Fails `task`: available again after `retryAfterMs` or the queue's
   * backoff, or — its last attempt — a dead letter.  `"retry"` or
   * `"dead"`. */
  async fail(task: Task, error?: string, retryAfterMs?: number): Promise<string> {
    let sql = "FAIL TASK $1 OF " + ident(this.name) + " ATTEMPT $2";
    const params: Value[] = [task.id, task.attempt];
    if (error !== undefined) {
      sql += " ERROR $3";
      params.push(error);
    }
    if (retryAfterMs !== undefined) sql += " RETRY AFTER interval '" + Math.trunc(retryAfterMs) + " milliseconds'";
    const r = await this.client.query(sql, params);
    return String(r.rows[0][0]);
  }

  /** Takes up to `limit` tasks and does each exactly once: in a
   * transaction, `work(task)` on this connection, then `finish`, then the
   * commit — the work and the task's end together.  A task whose work
   * throws is rolled back and failed with the error's message (retried
   * after the backoff, or a dead letter); a conflict (`40001`) runs its
   * work again, until its finish says the lease ran out and another took
   * it (`55000`): then it is left to that one.  How many were finished.
   * Not inside a transaction of the caller's. */
  async process(
    work: (task: Task) => Promise<void> | void,
    options: { limit?: number; leaseMs?: number } = {},
  ): Promise<number> {
    const code = (e: unknown) => (e instanceof NucleusError ? e.code : undefined);
    let finished = 0;
    for (const task of await this.take(options.limit ?? 1, options.leaseMs)) {
      for (let tries = 0; tries < 10; tries++) {
        await this.client.query("BEGIN");
        try {
          await work(task);
          await this.finish(task);
          await this.client.query("COMMIT");
          finished++;
          break;
        } catch (e) {
          if (this.client.status !== "idle") await this.client.query("ROLLBACK");
          if (code(e) === "40001") continue;
          if (code(e) !== "55000") {
            try {
              await this.fail(task, e instanceof Error ? e.message : String(e));
            } catch (f) {
              if (code(f) !== "40001" && code(f) !== "55000") throw f;
            }
          }
          break;
        }
      }
    }
    return finished;
  }
}

/** A collection's documents (`Client.collection(name)`).  Filters,
 * documents, updates, projections and sorts are objects (or JSON texts);
 * documents come back as objects. */
export class Collection {
  readonly client: Client;
  readonly name: string;

  constructor(client: Client, name: string) {
    this.client = client;
    this.name = name;
  }

  /** The documents `filter` matches (none given: all). */
  async find(filter?: unknown, options: FindOptions = {}): Promise<JsonValue[]> {
    const r = await this.client.document(1, this.name, {
      filter,
      body: options.projection,
      sort: options.sort,
      skip: options.skip,
      limit: options.limit,
    });
    return r.rows.map((row) => row[0] as JsonValue);
  }

  /** The first document `filter` matches, or `null`. */
  async findOne(filter?: unknown, options: FindOptions = {}): Promise<JsonValue | null> {
    const found = await this.find(filter, { ...options, limit: 1 });
    return found.length > 0 ? found[0] : null;
  }

  /** How many documents `filter` matches. */
  async countDocuments(filter?: unknown): Promise<number> {
    const r = await this.client.document(2, this.name, { filter });
    return Number(r.rows[0][0]);
  }

  /** Inserts `doc`; its `_id` (made where it has none). */
  async insertOne(doc: unknown): Promise<Value> {
    return (await this.client.document(3, this.name, { body: doc })).rows[0][0];
  }

  /** Inserts `docs`, in their order; their `_id`s. */
  async insertMany(docs: unknown[]): Promise<Value[]> {
    const body = docs.every((d) => typeof d === "string")
      ? `[${docs.join(", ")}]`
      : docs.map((d) => (typeof d === "string" ? JSON.parse(d) : d));
    return (await this.client.document(3, this.name, { body })).rows.map((row) => row[0]);
  }

  private async updated(op: number, filter: unknown, body: unknown, many: boolean, upsert: boolean): Promise<UpdateResult> {
    const row = (await this.client.document(op, this.name, { filter, body, many, upsert })).rows[0];
    return { matched: Number(row[0]), modified: Number(row[1]), upsertedId: row[2] };
  }

  /** Updates the first document `filter` matches by `update`'s operators
   * (`{ $set: … }`); with `upsert`, inserts one where none matches. */
  updateOne(filter: unknown, update: unknown, options: { upsert?: boolean } = {}): Promise<UpdateResult> {
    return this.updated(4, filter, update, false, options.upsert ?? false);
  }

  /** Updates every document `filter` matches. */
  updateMany(filter: unknown, update: unknown, options: { upsert?: boolean } = {}): Promise<UpdateResult> {
    return this.updated(4, filter, update, true, options.upsert ?? false);
  }

  /** Replaces the first document `filter` matches (its `_id` kept). */
  replaceOne(filter: unknown, doc: unknown, options: { upsert?: boolean } = {}): Promise<UpdateResult> {
    return this.updated(5, filter, doc, false, options.upsert ?? false);
  }

  /** Deletes the first document `filter` matches; how many (0 or 1). */
  async deleteOne(filter: unknown): Promise<number> {
    return Number((await this.client.document(6, this.name, { filter })).count);
  }

  /** Deletes every document `filter` matches; how many. */
  async deleteMany(filter: unknown): Promise<number> {
    return Number((await this.client.document(6, this.name, { filter, many: true })).count);
  }
}

export class Stream<T = Value[]> implements AsyncIterable<T> {
  columns: Column[] = [];
  /** `SELECT`, …, once the statement has ended. */
  command: string | null = null;
  /** The rows sent, once the statement has ended. */
  count: number | null = null;
  /** Reads, one after another. */
  op: Promise<unknown> = Promise.resolve();
  /** Ends the stream's hold on the connection. */
  release: () => void = () => {};
  protected format = 0;
  protected dataKind = "D";
  private client: Client;
  private fetch: number;
  private error: NucleusError | null = null;
  private ready = false;
  /** Stopped by another statement on the connection: reading it again
   *  is an error, not an end that looks like the last row. */
  private interrupted = false;

  constructor(client: Client, fetch: number) {
    this.client = client;
    this.fetch = fetch;
  }

  /** A data message's item. */
  protected decode(body: Buffer): T {
    const r = new Reader(body);
    const row: Value[] = [];
    for (let i = 0; i < this.columns.length; i++) row.push(r.value());
    return row as T;
  }

  /** Sends the query and reads up to its columns (or its end). */
  async start(sql: string, params: Value[]): Promise<void> {
    const c = this.client;
    if (c.version < 6) this.fetch = 0;
    try {
      c.sendQuery(sql, params, this.format, this.fetch);
      for (;;) {
        const m = await c.read();
        const r = new Reader(m.body);
        switch (m.kind) {
          case "C":
            this.columns = readColumns(r);
            return;
          case "K":
            this.command = r.str();
            this.count = Number(r.u64());
            break;
          case "E":
            this.error = r.serverError();
            break;
          case "I":
            c.refuseCopy();
            break;
          case "R": {
            this.end(m.body);
            const e = this.error;
            this.error = null;
            if (e) throw e;
            return;
          }
          default:
            throw new NucleusError(`unexpected message ${m.kind}`);
        }
      }
    } catch (e) {
      this.stop();
      throw e;
    }
  }

  private end(body: Buffer): void {
    this.client.setStatus(body);
    this.stop();
  }

  private stop(): void {
    this.ready = true;
    if (this.client.active === this) this.client.active = null;
    this.release();
  }

  /** The next row (or batch); `null` after the last. */
  next(): Promise<T | null> {
    const p = this.op.then(() => this.read());
    this.op = p.catch(() => undefined);
    return p;
  }

  private async read(): Promise<T | null> {
    if (this.interrupted) {
      throw new NucleusError(
        "this stream was stopped: another statement ran on its connection " +
          "(read a stream to its end before running another)",
      );
    }
    const c = this.client;
    try {
      while (!this.ready) {
        const m = await c.read();
        if (m.kind === this.dataKind) return this.decode(m.body);
        const r = new Reader(m.body);
        switch (m.kind) {
          case "S":
            // The batch is read: the next.
            c.socket.write(frame("F", new Writer().u32(this.fetch).bytes()));
            break;
          case "K":
            this.command = r.str();
            this.count = Number(r.u64());
            break;
          case "E":
            this.error = r.serverError();
            break;
          case "R": {
            this.end(m.body);
            const e = this.error;
            this.error = null;
            if (e) throw e;
            break;
          }
          case "C":
            throw new NucleusError("a stream runs one statement; this query holds several");
          default:
            throw new NucleusError(`unexpected message ${m.kind}`);
        }
      }
      return null;
    } catch (e) {
      if (!this.ready) this.stop();
      throw e;
    }
  }

  /** Another statement is to run on the connection: stopped, as by
   *  `close()`, and its next read an error. */
  interrupt(): Promise<void> {
    if (!this.ready) this.interrupted = true;
    return this.close();
  }

  /** Stops reading: the server is told to send no more, and what it
   *  already sent is skipped. */
  close(): Promise<void> {
    const p = this.op.then(async () => {
      const c = this.client;
      try {
        while (!this.ready) {
          const m = await c.read();
          const r = new Reader(m.body);
          if (m.kind === "S") c.socket.write(frame("c", Buffer.alloc(0)));
          else if (m.kind === "K") {
            this.command = r.str();
            this.count = Number(r.u64());
          } else if (m.kind === "R") this.end(m.body);
        }
      } catch (e) {
        if (!this.ready) this.stop();
        throw e;
      }
    });
    this.op = p.catch(() => undefined);
    return p;
  }

  [Symbol.asyncIterator](): AsyncIterator<T> {
    return {
      next: async () => {
        const row = await this.next();
        return row === null ? { done: true, value: undefined } : { done: false, value: row };
      },
      return: async () => {
        await this.close();
        return { done: true, value: undefined };
      },
    };
  }
}

// ---------------------------------------------------------------- columnar

// Fixed widths by type tag (DOCS.md section 10, columnar results).
const FIXED: Record<number, number> = { 1: 1, 12: 2, 13: 4, 14: 4, 6: 4, 2: 8, 3: 8, 7: 8, 8: 8, 16: 8, 9: 16, 5: 17 };

function widthOf(c: Column): number {
  if (c.tag === EXT && c.type === "uuid") return 16;
  return FIXED[c.tag ?? 0] ?? 0;
}

const align = (at: number) => (at + 7) & ~7;

/** A column's values as a typed array, by type. */
export type ColumnValues = Uint8Array | Int16Array | Int32Array | Float32Array | Float64Array | BigInt64Array;

/**
 * One column of a `Batch`.  `values`: the typed array of a fixed-width
 * column, read in place — `Uint8Array` (boolean, 0 or 1; 16- and 17-byte
 * types' raw bytes), `Int16Array`, `Int32Array` (integer; date as days
 * since 2000-01-01), `Float32Array`, `Float64Array`, `BigInt64Array`
 * (bigint; timestamps as µs since 2000-01-01, time as µs since midnight)
 * — or a variable-width column's bytes, with `offsets`.  `get(i)` gives
 * one value as `stream` does.
 */
export class ColumnBatch {
  readonly column: Column;
  readonly rows: number;
  /** A bit per row, least significant first, set for a value (`null`: no NULLs). */
  readonly valid: Uint8Array | null;
  readonly values: ColumnValues;
  /** A variable width's offsets (`null` for a fixed width). */
  readonly offsets: Uint32Array | null;

  constructor(column: Column, rows: number, valid: Uint8Array | null, values: ColumnValues, offsets: Uint32Array | null) {
    this.column = column;
    this.rows = rows;
    this.valid = valid;
    this.values = values;
    this.offsets = offsets;
  }

  isNull(i: number): boolean {
    return this.valid !== null && (this.valid[i >> 3] & (1 << (i & 7))) === 0;
  }

  /** The value at row `i`, as `stream` gives it. */
  get(i: number): Value {
    if (this.isNull(i)) return null;
    const c = this.column;
    const tag = c.tag ?? 0;
    const v = this.values;
    const bytes = new Uint8Array(v.buffer, v.byteOffset, v.byteLength);
    let slot: Uint8Array;
    const w = widthOf(c);
    if (w) slot = bytes.subarray(i * w, (i + 1) * w);
    else slot = bytes.subarray(this.offsets![i], this.offsets![i + 1]);
    const tagged = (t: number, payload: Uint8Array) => new Reader(Buffer.concat([Buffer.from([t]), payload])).value();
    const lengthed = (t: number, payload: Uint8Array) => {
      const n = Buffer.alloc(4);
      n.writeUInt32LE(payload.length);
      return tagged(t, Buffer.concat([n, payload]));
    };
    if (w && tag !== EXT) return tagged(tag, slot);
    switch (tag) {
      case EXT: {
        const name = new Writer().str(c.type).bytes();
        const n = Buffer.alloc(4);
        n.writeUInt32LE(slot.length);
        return new Reader(Buffer.concat([Buffer.from([EXT]), name, n, slot])).value();
      }
      case 15:
        return Buffer.from(slot);
      case 18:
      case 19:
        return tagged(tag, slot);
      case 10:
        return new Reader(Buffer.from(slot)).value();
      default:
        return lengthed(4, slot);
    }
  }

  /** Every value (a JavaScript value each). */
  toArray(): Value[] {
    const out: Value[] = [];
    for (let i = 0; i < this.rows; i++) out.push(this.get(i));
    return out;
  }
}

/** Rows of a result, a typed array per column (`Client.batches`). */
export class Batch {
  readonly columns: Column[];
  readonly rows: number;
  private cols: ColumnBatch[] = [];

  constructor(columns: Column[], body: Buffer) {
    // Typed arrays need their element size's alignment: the body is copied
    // into a buffer of its own when it is not at a multiple of 8.
    let b = body;
    if (body.byteOffset % 8 !== 0) {
      const copy = new Uint8Array(body.length);
      copy.set(body);
      b = Buffer.from(copy.buffer);
    }
    this.columns = columns;
    const n = b.readUInt32LE(0);
    this.rows = n;
    let at = 4;
    const base = b.byteOffset;
    const view = (at: number, len: number) => new Uint8Array(b.buffer, base + at, len);
    for (const c of columns) {
      const nulls = b[at++] !== 0;
      let valid: Uint8Array | null = null;
      if (nulls) {
        at = align(at);
        valid = view(at, (n + 7) >> 3);
        at += (n + 7) >> 3;
      }
      at = align(at);
      const w = widthOf(c);
      let values: ColumnValues;
      let offsets: Uint32Array | null = null;
      if (w) {
        const off = base + at;
        const tag = c.tag ?? 0;
        values =
          w === 2 ? new Int16Array(b.buffer, off, n)
          : tag === 14 ? new Float32Array(b.buffer, off, n)
          : w === 4 ? new Int32Array(b.buffer, off, n)
          : tag === 3 ? new Float64Array(b.buffer, off, n)
          : w === 8 ? new BigInt64Array(b.buffer, off, n)
          : view(at, n * w);
        at += n * w;
      } else {
        offsets = new Uint32Array(b.buffer, base + at, n + 1);
        at = align(at + (n + 1) * 4);
        const end = offsets[n];
        values = view(at, end);
        at += end;
      }
      at = align(at);
      if (at > b.length) throw new NucleusError("malformed batch");
      this.cols.push(new ColumnBatch(c, n, valid, values, offsets));
    }
  }

  /** Column `key` (an index or a name). */
  column(key: number | string): ColumnBatch {
    const i = typeof key === "number" ? key : this.columns.findIndex((c) => c.name === key);
    if (i < 0 || i >= this.cols.length) throw new NucleusError(`no column ${key}`);
    return this.cols[i];
  }

  /** The rows (a JavaScript value per cell). */
  toRows(): Value[][] {
    const cols = this.cols.map((c) => c.toArray());
    const out: Value[][] = [];
    for (let i = 0; i < this.rows; i++) out.push(cols.map((c) => c[i]));
    return out;
  }
}

/** One statement's result as it arrives, `Batch` by `Batch` (`Client.batches`). */
export class Batches extends Stream<Batch> {
  protected format = 2;
  protected dataKind = "B";

  protected decode(body: Buffer): Batch {
    return new Batch(this.columns, body);
  }
}

// --------------------------------------------------------------- bulk load

/** What `Client.copy` sends: text or bytes, or (async) iterables of them. */
export type CopyData = string | Uint8Array | Iterable<string | Uint8Array> | AsyncIterable<string | Uint8Array>;

async function* chunksOf(data: CopyData): AsyncGenerator<Buffer> {
  if (typeof data === "string") yield Buffer.from(data);
  else if (data instanceof Uint8Array) yield Buffer.from(data);
  else for await (const c of data as AsyncIterable<string | Uint8Array>) yield typeof c === "string" ? Buffer.from(c) : Buffer.from(c);
}

/** A name as SQL takes it: quoted unless a plain lower-case identifier. */
function ident(name: string, dotted = false): string {
  if (dotted && name.includes(".") && !name.includes('"')) return name.split(".").map((p) => ident(p)).join(".");
  return /^[a-z_][a-z0-9_]*$/.test(name) ? name : `"${name.replace(/"/g, '""')}"`;
}

type LoadColumn = ArrayLike<Value> | ColumnValues;

function columnsOf(
  data: Value[][] | Record<string, LoadColumn>,
  columns: string[] | undefined,
): { names: string[] | null; cols: LoadColumn[]; rows: number } {
  let names: string[] | null = null;
  let cols: LoadColumn[];
  let rows: number;
  if (Array.isArray(data)) {
    const width = new Set(data.map((r) => r.length));
    if (width.size > 1) throw new NucleusError("the rows are of different lengths");
    const w = data.length ? data[0].length : 0;
    cols = Array.from({ length: w }, (_, c) => data.map((r) => r[c]));
    rows = data.length;
  } else {
    names = Object.keys(data);
    cols = names.map((n) => data[n]);
    const lengths = new Set(cols.map((c) => c.length));
    if (lengths.size > 1) throw new NucleusError("the columns are of different lengths");
    rows = cols.length ? cols[0].length : 0;
  }
  if (columns) {
    if (names && columns.length !== names.length) {
      throw new NucleusError(`${columns.length} column names for ${names.length} columns of data`);
    }
    names = columns;
  }
  return { names, cols, rows };
}

function uuidBytes(v: Value): Buffer {
  const hex = String(v).replace(/[-{}]/g, "");
  if (!/^[0-9a-fA-F]{32}$/.test(hex)) throw new NucleusError(`${String(v)} is not a uuid`);
  return Buffer.from(hex, "hex");
}

/** One value's slot in a fixed-width column of `c`. */
function fixedSlot(c: Column, v: Value): Buffer {
  const tag = c.tag ?? 0;
  const bad = () => new NucleusError(`${String(v)} cannot be sent as column "${c.name}" (${c.type})`);
  const int = (lo: bigint, hi: bigint): bigint => {
    let n: bigint;
    if (typeof v === "bigint") n = v;
    else if (typeof v === "number" && Number.isInteger(v)) n = BigInt(v);
    else throw bad();
    if (n < lo || n > hi) throw new NucleusError(`a value of column "${c.name}" is out of range for ${c.type}`);
    return n;
  };
  const b = Buffer.alloc(tag === 5 ? 17 : (FIXED[tag] ?? 16));
  switch (tag) {
    case 1:
      if (typeof v !== "boolean") throw bad();
      b[0] = v ? 1 : 0;
      return b;
    case 12:
      b.writeInt16LE(Number(int(-32768n, 32767n)));
      return b;
    case 13:
      b.writeInt32LE(Number(int(-2147483648n, 2147483647n)));
      return b;
    case 2:
      b.writeBigInt64LE(int(-(2n ** 63n), 2n ** 63n - 1n));
      return b;
    case 14:
    case 3:
      if (typeof v !== "number" && typeof v !== "bigint") throw bad();
      if (tag === 14) b.writeFloatLE(Number(v));
      else b.writeDoubleLE(Number(v));
      return b;
    case 6:
      if (!(v instanceof Date)) throw bad();
      b.writeInt32LE(Math.floor((v.getTime() - EPOCH_MS) / DAY_MS));
      return b;
    case 7:
    case 8:
      if (v instanceof Date) b.writeBigInt64LE(BigInt(v.getTime() - EPOCH_MS) * 1000n);
      else if (typeof v === "bigint") b.writeBigInt64LE(v); // µs since 2000-01-01
      else throw bad();
      return b;
    case 16:
      if (!(v instanceof Time)) throw bad();
      b.writeBigInt64LE(BigInt(v.micros));
      return b;
    case 9:
      if (!(v instanceof Interval)) throw bad();
      b.writeInt32LE(v.months, 0);
      b.writeInt32LE(v.days, 4);
      b.writeBigInt64LE(BigInt(v.micros), 8);
      return b;
    case 5: {
      const d = v instanceof Decimal ? v : typeof v === "number" || typeof v === "bigint" || typeof v === "string" ? Decimal.parse(String(v)) : null;
      if (!d) throw bad();
      const u = BigInt.asUintN(128, d.mantissa);
      b.writeBigUInt64LE(u & 0xffffffffffffffffn, 0);
      b.writeBigUInt64LE(u >> 64n, 8);
      b[16] = d.scale;
      return b;
    }
    default:
      if (tag === EXT && c.type === "uuid") return uuidBytes(v);
      throw bad();
  }
}

/** One value's bytes in a variable-width column of `c`. */
function varSlot(c: Column, v: Value): Buffer {
  const tag = c.tag ?? 0;
  if (tag === 15 || tag === EXT) {
    if (tag === EXT && c.type === "json") return jsonBytes(v instanceof Json ? v.value : v);
    if (v instanceof Ext) return v.data;
    if (v instanceof Float32Array) return vectorBytes(v);
    if (v instanceof SparseVector) return sparseBytes(v);
    if (v instanceof Uint8Array) return Buffer.from(v);
    throw new NucleusError(`${String(v)} cannot be sent as column "${c.name}" (${c.type})`);
  }
  if (tag === 18 || tag === 19 || tag === 10) {
    const b = new Writer().value(tag === 10 ? v : v instanceof Inet ? v : tag === 18 ? Inet.parse(String(v)) : Cidr.parse(String(v))).bytes();
    return tag === 10 ? b : b.subarray(1);
  }
  return Buffer.from(String(v));
}

/** A `B` batch of rows `start`..`end` of `cols` (DOCS.md §10). */
function encodeBatch(columns: Column[], cols: LoadColumn[], start: number, end: number): Buffer {
  const n = end - start;
  const parts: Buffer[] = [];
  let len = 0;
  const push = (b: Buffer) => {
    parts.push(b);
    len += b.length;
  };
  const pad = () => {
    if (len % 8) push(Buffer.alloc(8 - (len % 8)));
  };
  const head = Buffer.alloc(4);
  head.writeUInt32LE(n);
  push(head);
  columns.forEach((c, ci) => {
    const col = cols[ci];
    const isNull = (i: number) => col[i] === null || col[i] === undefined;
    let nulls = false;
    for (let i = start; i < end && !nulls; i++) nulls = isNull(i);
    push(Buffer.from([nulls ? 1 : 0]));
    if (nulls) {
      pad();
      const bits = Buffer.alloc((n + 7) >> 3);
      for (let i = 0; i < n; i++) if (!isNull(start + i)) bits[i >> 3] |= 1 << (i & 7);
      push(bits);
    }
    pad();
    const w = widthOf(c);
    if (w) {
      const tag = c.tag ?? 0;
      // A typed array of the column's own width is sent as it is.
      const same =
        (tag === 12 && col instanceof Int16Array) ||
        (tag === 13 && col instanceof Int32Array) ||
        (tag === 2 && col instanceof BigInt64Array) ||
        (tag === 14 && col instanceof Float32Array) ||
        (tag === 3 && col instanceof Float64Array);
      if (same) {
        const t = col as Int16Array | Int32Array | BigInt64Array | Float32Array | Float64Array;
        push(Buffer.from(t.buffer, t.byteOffset + start * w, n * w));
      } else {
        const out = Buffer.alloc(n * w);
        for (let i = 0; i < n; i++) if (!isNull(start + i)) fixedSlot(c, col[start + i] as Value).copy(out, i * w);
        push(out);
      }
    } else {
      const offs = Buffer.alloc((n + 1) * 4);
      const data: Buffer[] = [];
      let at = 0;
      for (let i = 0; i < n; i++) {
        if (!isNull(start + i)) {
          const b = varSlot(c, col[start + i] as Value);
          data.push(b);
          at += b.length;
        }
        offs.writeUInt32LE(at, (i + 1) * 4);
      }
      push(offs);
      pad();
      push(Buffer.concat(data));
    }
    pad();
  });
  return Buffer.concat(parts, len);
}

// ------------------------------------------------------- connection strings

/** A connection string's parts (see `connect`). */
export function parseTarget(s: string): { file: string; options: string } | ConnectOptions {
  if (s === ":memory:") return { file: s, options: "" };
  if (s.startsWith("file:")) {
    let [path, query] = [s.slice(5), ""];
    const q = path.indexOf("?");
    if (q >= 0) [path, query] = [path.slice(0, q), path.slice(q + 1)];
    if (path.startsWith("//")) path = path.slice(2);
    const options = [...new URLSearchParams(query)].map(([k, v]) => `${k}=${v}`).join("; ");
    return { file: decodeURIComponent(path), options };
  }
  if (s.startsWith("ws://") || s.startsWith("wss://") || s.startsWith("http://") || s.startsWith("https://")) {
    // ws://user:password@host:port/ncp?database=…&token=…&timeout=…, and
    // the same over http(s)://, a request at a time.
    const u = new URL(s);
    const o: ConnectOptions = {};
    if (u.username) o.user = decodeURIComponent(u.username);
    if (u.password) o.password = decodeURIComponent(u.password);
    for (const [k, v] of u.searchParams) {
      if (k === "database") o.database = v;
      else if (k === "token") o.token = v;
      else if (k === "timeout") o.timeoutMs = Number(v) * 1000;
      else throw new NucleusError(`unknown connection option ${k}`);
    }
    u.username = "";
    u.password = "";
    u.search = "";
    if (u.protocol.startsWith("http")) o.http = u.toString();
    else o.webSocket = u.toString();
    return o;
  }
  if (!s.startsWith("nucleus://")) throw new NucleusError(`not a connection string: ${s}`);
  // Several servers (libpq's form): nucleus://u:p@a:1,b:2/db — the URL
  // parser takes one, so the others are cut out first.
  const authority = /^nucleus:\/\/([^/?#]*)/.exec(s)![1];
  const at = authority.lastIndexOf("@");
  const list = authority.slice(at + 1).split(",").filter((x) => x);
  const u = new URL("nucleus://" + authority.slice(0, at + 1) + (list[0] ?? "") + s.slice(10 + authority.length));
  const o: ConnectOptions = {};
  if (list.length > 1) o.hosts = list.slice(1).join(",");
  if (u.hostname) o.host = u.hostname.replace(/^\[|\]$/g, "");
  if (u.port) o.port = Number(u.port);
  if (u.username) o.user = decodeURIComponent(u.username);
  if (u.password) o.password = decodeURIComponent(u.password);
  const db = decodeURIComponent(u.pathname.replace(/^\/+|\/+$/g, ""));
  if (db) o.database = db;
  const flag = (v: string) => ["1", "true", "yes", "on"].includes(v.toLowerCase());
  for (const [k, v] of u.searchParams) {
    if (k === "tls") o.tls = flag(v);
    else if (k === "tls_verify") o.tlsVerify = flag(v);
    else if (k === "tls_ca") o.tlsCa = v;
    else if (k === "tls_cert") o.tlsCert = v;
    else if (k === "tls_key") o.tlsKey = v;
    else if (k === "token") o.token = v;
    else if (k === "timeout") o.timeoutMs = Number(v) * 1000;
    else if (k === "target") o.target = v;
    else if (k === "load_balance") o.loadBalance = flag(v) || v === "random";
    else if (k === "failover_timeout") o.failoverTimeoutMs = Number(v) * 1000;
    else throw new NucleusError(`unknown connection option ${k}`);
  }
  return o;
}

/** `host`, `host:port`, `[v6]`, `[v6]:port`. */
export function parseServer(s: string): [string, number] {
  if (s.startsWith("[")) {
    const end = s.indexOf("]");
    const rest = s.slice(end + 1);
    return [s.slice(1, end), rest.startsWith(":") ? Number(rest.slice(1)) : DEFAULT_PORT];
  }
  const colon = s.lastIndexOf(":");
  return colon < 0 ? [s, DEFAULT_PORT] : [s.slice(0, colon), Number(s.slice(colon + 1))];
}
