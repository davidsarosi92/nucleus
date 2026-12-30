// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// The engine's worker in a page (PLAN.md section M14.23): browser.ts's
// Database sends it calls; it runs them on the engine, its storage in
// OPFS (reachable for synchronous access only from a worker).

import { LocalBackend } from "./browser.ts";
import { NucleusError } from "./core.ts";

let backend: LocalBackend | null = null;

type Call = { id: number; op: string; args: unknown[] };

self.onmessage = async (ev: MessageEvent<Call>) => {
  const { id, op, args } = ev.data;
  try {
    let value: unknown;
    if (op === "init") {
      backend = new LocalBackend((args[0] ?? {}) as { wasm?: string; pool?: string });
    } else {
      backend ??= new LocalBackend();
      const b = backend as unknown as Record<string, (...a: unknown[]) => Promise<unknown>>;
      value = await b[op](...args);
    }
    const transfer = op === "feed" ? [(value as { reply: Uint8Array }).reply.buffer as ArrayBuffer] : [];
    (self as unknown as Worker).postMessage({ id, ok: true, value }, transfer);
  } catch (e) {
    // (The message without its code, which the page's error adds again.)
    const code = e instanceof NucleusError ? e.code : null;
    let error = e instanceof Error ? e.message : String(e);
    if (code !== null) error = error.slice(0, -(code.length + 3));
    (self as unknown as Worker).postMessage({ id, ok: false, error, code });
  }
};
