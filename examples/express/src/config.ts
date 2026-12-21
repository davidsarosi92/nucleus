// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The settings, from the environment (and .env, `node --env-file`):
// what differs between a laptop, CI and production, nothing written in
// the code.  .env.example names each.

import type { ConnectOptions } from "nucleus-db";

export interface Settings {
  /** Where: nucleus://user@host:port/database — several hosts for a cluster. */
  url: string;
  /** Options over the URL's (only those set). */
  options: ConnectOptions;
  /** Connections kept for writes (the primary) and for reads (a replica). */
  poolSize: number;
  port: number;
}

export function settings(env: NodeJS.ProcessEnv = process.env): Settings {
  const options: ConnectOptions = {
    clientName: "bookshelf",
    timeoutMs: Number(env.NUCLEUS_CONNECT_TIMEOUT_MS ?? 10000),
  };
  if (env.NUCLEUS_PASSWORD) options.password = env.NUCLEUS_PASSWORD;
  if (env.NUCLEUS_TLS_CA) options.tlsCa = env.NUCLEUS_TLS_CA;
  else if (env.NUCLEUS_TLS === "1") options.tls = true;
  if (env.NUCLEUS_TLS_CERT && env.NUCLEUS_TLS_KEY) {
    options.tlsCert = env.NUCLEUS_TLS_CERT;
    options.tlsKey = env.NUCLEUS_TLS_KEY;
  }
  return {
    url: env.NUCLEUS_URL ?? "nucleus://nucleus@127.0.0.1:20035/nucleus",
    options,
    poolSize: Number(env.NUCLEUS_POOL_SIZE ?? 10),
    port: Number(env.PORT ?? 3000),
  };
}
