# Live queries

A query's result kept current by the commits that change it
(`SUBSCRIBE`, `CHANGES … WAIT`, `UNSUBSCRIBE`; DOCS.md §8.47).
[`live.py`](live.py) and [`live.ts`](live.ts) are the same program in
Python and TypeScript:

```sh
python3 examples/live/live.py                 # the local server
node examples/live/live.ts file:live.db       # a database in this process
```

| Pattern | The query | What it shows |
|---------|-----------|---------------|
| A live dashboard | `SELECT status, count(*), sum(amount) FROM live_orders GROUP BY status` | another connection's commits arrive as batches of `(diff, row)`: an order paid is its status's row gone (−1) and come again (+1); a commit that changes nothing it answers is no batch |
| An agent watching its task table | `SELECT id, title FROM live_tasks WHERE assignee = $1 AND NOT done` | the agent is told of each task given to it, does it, and sees it go — done, or given to someone else |

A subscriber waits on the server holding no transaction, and is woken only
by commits that wrote what its query reads.  A query over one table's
rows (filters, row-level security, a projection) is kept by the rows each
commit wrote, without running it again; others run again, once for all
their subscribers.

CI runs both programs against a server and in the process
(`scripts/driver-tests.sh`).  nucleus PLAN.md §M16.6.
