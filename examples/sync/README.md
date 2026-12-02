# Sync

Devices that hold a server's rows, write them offline, and reach the same
rows when they sync (`SYNC SHAPE`, `SYNC REQUEST`, `SYNC $1`, `SYNC APPLY`;
DOCS.md §8.48).  [`sync.py`](sync.py) and [`sync.ts`](sync.ts) are the same
program in Python and TypeScript: a phone and a laptop, each a database in
the process, and a server.

```sh
python3 examples/sync/sync.py                 # the local server
node examples/sync/sync.ts file:server.db     # the server in this process too
```

| Step | What it shows |
|------|---------------|
| A shape on each device | `SYNC SHAPE groceries AS SELECT * FROM sync_todos WHERE list = 1`: the device's table is made from the server's columns and holds only that list; it is read and written locally, connected or not |
| One row changed on both, offline | `sync_conflict = 'last_writer_wins'`: the later write by its clock wins, though the earlier device syncs last |
| A write the server refuses | its `CHECK` refuses the laptop's title: the device's row goes back to the server's, and the refusal waits in `nc_sync_refused` |

A round is the three statements, which the drivers wrap: `device.sync(server)`
(`sync_settle` / `syncSettle` until nothing is left to send).  A round lost
on the way loses nothing; run it again.  A server that devices sync with
keeps a `--history` that covers how long they are offline, so a round
sends only the changes.

CI runs both programs with the embedded editions (`scripts/driver-tests.sh`).
nucleus PLAN.md §M16.7.
