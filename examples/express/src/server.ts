// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

// bookshelf: `npm start` (the settings from the environment and .env).

import { settings } from "./config.ts";
import { application } from "./app.ts";

const s = settings();
const { app, close } = await application(s);
const server = app.listen(s.port, () => console.log(`bookshelf on http://127.0.0.1:${s.port}`));
for (const signal of ["SIGINT", "SIGTERM"] as const) {
  process.on(signal, () => server.close(() => close().then(() => process.exit(0))));
}
