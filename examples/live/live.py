# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""Live queries (PLAN.md section M16.6): a query's result kept current by
the commits that change it, in two patterns.

    python3 examples/live/live.py                      # the local server
    python3 examples/live/live.py file:live.db         # in this process
    python3 examples/live/live.py nucleus://nucleus:nucleus@127.0.0.1:20035/nucleus

1. A live dashboard — orders by status, a count and a total, kept as
   other connections commit orders and change their status.
2. An agent watching its task table — it is told of each task given to
   it, does it, and sees it go: done, or given to someone else.

Each subscription waits on the server holding no transaction (``CHANGES
… WAIT``), and is told only of commits that change its result.
"""

import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "..", "drivers", "python"))
import nucleus  # noqa: E402

port = int(os.environ.get("NUCLEUS_PORT", nucleus.DEFAULT_PORT))
url = sys.argv[1] if len(sys.argv) > 1 else f"nucleus://nucleus:nucleus@127.0.0.1:{port}/nucleus"

BOARD = "SELECT status, count(*) AS orders, sum(amount) AS total FROM live_orders GROUP BY status"


def board(rows):
    return {status: (n, total) for status, n, total in rows}


with nucleus.connect(url) as db, nucleus.connect(url) as shop:
    print("connected:", db.server_version)
    for t in ("live_orders", "live_tasks"):
        db.execute(f"DROP TABLE IF EXISTS {t}")
    db.execute("CREATE TABLE live_orders (id int PRIMARY KEY, status text NOT NULL, amount int NOT NULL)")
    db.execute(
        "CREATE TABLE live_tasks (id int PRIMARY KEY, title text NOT NULL, "
        "assignee text NOT NULL, done bool NOT NULL DEFAULT false)"
    )

    # ------------------------------------------------- 1. a live dashboard
    with db.subscribe(BOARD) as dash:
        assert dash.rows == []
        # The shop commits; the dashboard is told what changed.
        for sql in (
            "INSERT INTO live_orders VALUES (1, 'new', 40), (2, 'new', 25), (3, 'new', 10)",
            "UPDATE live_orders SET status = 'paid' WHERE id IN (1, 2)",
            "INSERT INTO live_orders VALUES (4, 'new', 99)",
            "UPDATE live_orders SET status = 'shipped' WHERE id = 1",
            "DELETE FROM live_orders WHERE id = 3",
        ):
            shop.execute(sql)
            batch = dash.changes(5000)
            assert batch, sql
            print(f"after {sql!r}:")
            for diff, row in batch:
                print(f"    {'+' if diff > 0 else '-'}{abs(diff)} {row}")
            # The kept result is the query's now.
            assert board(dash.rows) == board(db.execute(BOARD).rows)
        assert board(dash.rows) == {"new": (1, 99), "paid": (1, 25), "shipped": (1, 40)}
        # A commit that changes nothing it answers is no batch.
        shop.execute("UPDATE live_orders SET amount = amount WHERE id = 4")
        assert dash.changes(200) == []
        print("dashboard:", dict(sorted(board(dash.rows).items())))

    # ------------------------------------ 2. an agent watching its tasks
    mine = db.subscribe(
        "SELECT id, title FROM live_tasks WHERE assignee = $1 AND NOT done", ["agent"]
    )
    planner = shop
    done = []

    def work(batch):
        """The tasks that came: done, each committed."""
        for diff, (task, title) in batch:
            if diff > 0:
                print(f"agent: doing task {task} ({title})")
                db.execute("UPDATE live_tasks SET done = true WHERE id = $1", [task])
                done.append(task)

    planner.execute(
        "INSERT INTO live_tasks (id, title, assignee) VALUES "
        "(1, 'summarize the report', 'agent'), (2, 'draft a reply', 'agent'), "
        "(3, 'call the customer', 'ann')"
    )
    batch = mine.changes(5000)
    assert sorted(batch) == [(1, (1, "summarize the report")), (1, (2, "draft a reply"))], batch
    # The agent takes the first; the planner gives the second to Ann and
    # adds another.
    work(batch[:1])
    planner.execute("UPDATE live_tasks SET assignee = 'ann' WHERE id = 2")
    planner.execute("INSERT INTO live_tasks (id, title, assignee) VALUES (4, 'file the notes', 'agent')")
    batch = mine.changes(5000)
    # Gone first: the task done, the task given away; then the new one.
    assert sorted(batch) == [
        (-1, (1, "summarize the report")),
        (-1, (2, "draft a reply")),
        (1, (4, "file the notes")),
    ], batch
    work(batch)
    assert mine.changes(5000) == [(-1, (4, "file the notes"))]
    assert mine.rows == [] and done == [1, 4]
    mine.close()
    print("agent: done", done)

    for t in ("live_orders", "live_tasks"):
        db.execute(f"DROP TABLE {t}")
print("ok")
