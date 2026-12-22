# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""Django's tasks (``django.tasks``) in nucleus's task queues.

    TASKS = {
        "default": {
            "BACKEND": "django_nucleus.tasks.NucleusTaskBackend",
            "QUEUES": ["default", "emails"],
            "OPTIONS": {"DATABASE": "default"},
        }
    }

    send_welcome.enqueue(user.pk)      # in the caller's transaction
    manage.py nucleus_worker           # takes them and runs them

Each of the backend's queues is a nucleus queue (``CREATE QUEUE``, nucleus
DOCS.md section 8.45) — ``<prefix>_<queue>`` — and the results a table,
``<prefix>_results``; made by the ``django_nucleus`` app's migration or
``manage.py nucleus_setup``.

- **Enqueued in the caller's transaction.**  ``enqueue`` writes on the
  connection of the ``DATABASE`` alias: inside ``transaction.atomic()``
  the task exists if, and only if, the transaction commits — no
  ``transaction.on_commit``, no task for a row rolled back, no task lost
  between a commit and a broker.
- **Done once.**  A worker takes a task under a lease and, by default
  (``OPTIONS["ATOMIC"]``), runs it in a transaction with the task's end
  and its result: the work commits once, with them, or not at all.  A
  worker that dies leaves its task to be taken again when the lease runs
  out (``LEASE``, seconds), up to ``MAX_ATTEMPTS`` times; then it is
  ``FAILED`` ("its lease ran out").  A task that raises is ``FAILED``
  with the exception, its work rolled back — not retried, as Django has
  it.
- **Priority** (Django's -100 … 100, higher first) and **run_after** are
  the queue's; results kept ``RESULT_TTL`` seconds after they finish
  (``None``: kept), then deleted by the row expiry.
"""

import json
import uuid

from django.db import connections, transaction
from django.tasks.backends.base import BaseTaskBackend
from django.tasks.base import Task, TaskError, TaskResult, TaskResultStatus
from django.tasks.exceptions import TaskResultDoesNotExist
from django.tasks.signals import task_enqueued
from django.utils.module_loading import import_string

from .cache import _quote, sqlstate

DEFAULTS = {
    "DATABASE": "default",
    "PREFIX": "django_tasks",
    "ATOMIC": True,
    "LEASE": 300,
    "MAX_ATTEMPTS": 3,
    "RESULT_TTL": 7 * 24 * 3600,
}


def _name(prefix, queue):
    """The table of ``queue``: its name, letters and digits kept."""
    safe = "".join(ch if ch.isalnum() else "_" for ch in queue.lower())
    return f"{prefix}_{safe}"


class NucleusTaskBackend(BaseTaskBackend):
    """A task backend on nucleus's queues (see the module)."""

    supports_defer = True
    supports_async_task = True
    supports_get_result = True
    supports_priority = True

    def __init__(self, alias, params):
        super().__init__(alias, params)
        unknown = set(self.options) - set(DEFAULTS)
        if unknown:
            raise ValueError(f"NucleusTaskBackend: unknown OPTIONS {sorted(unknown)}")
        self.settings = {**DEFAULTS, **self.options}
        self.database = self.settings["DATABASE"]
        self.prefix = self.settings["PREFIX"]
        self.results = _quote(f"{self.prefix}_results")

    def queue_table(self, queue_name):
        return _name(self.prefix, queue_name)

    @property
    def connection(self):
        return connections[self.database]

    def check(self, **kwargs):
        from django.core import checks

        errors = []
        if self.database not in connections.settings:
            errors.append(checks.Error(
                f"Task backend {self.alias!r}: no database {self.database!r} in DATABASES.",
                id="django_nucleus.E001"))
        elif connections.settings[self.database]["ENGINE"] != "django_nucleus":
            errors.append(checks.Error(
                f"Task backend {self.alias!r}: database {self.database!r} is not nucleus.",
                id="django_nucleus.E002"))
        return errors

    # --- the tables ------------------------------------------------------------

    def create_tables(self, connection=None):
        """Makes the results table and each queue, if missing."""
        s = self.settings
        with (connection or self.connection).cursor() as c:
            c.execute(
                f"CREATE TABLE IF NOT EXISTS {self.results} (id text PRIMARY KEY, "
                "task_path text NOT NULL, queue_name text NOT NULL, priority integer NOT NULL, "
                "run_after timestamptz, takes_context boolean NOT NULL, args json NOT NULL, "
                "kwargs json NOT NULL, status text NOT NULL, enqueued_at timestamptz NOT NULL, "
                "started_at timestamptz, finished_at timestamptz, last_attempted_at timestamptz, "
                "return_value json, errors json NOT NULL, worker_ids json NOT NULL, "
                "expires timestamptz)")
            c.execute(f"ALTER TABLE {self.results} SET EXPIRY (expires)")
            for queue in sorted(self.queues):
                c.execute(
                    f"CREATE QUEUE IF NOT EXISTS {_quote(self.queue_table(queue))} "
                    f"(result_id text NOT NULL) WITH (lease = '{int(s['LEASE'])} seconds', "
                    f"max_attempts = {int(s['MAX_ATTEMPTS'])})")

    # --- enqueueing --------------------------------------------------------------

    def enqueue(self, task, args, kwargs):
        self.validate_task(task)
        result = TaskResult(
            task=task, id=uuid.uuid4().hex, status=TaskResultStatus.READY, enqueued_at=None,
            started_at=None, finished_at=None, last_attempted_at=None, args=args,
            kwargs=kwargs, backend=self.alias, errors=[], worker_ids=[])
        with transaction.atomic(using=self.database):
            with self.connection.cursor() as c:
                c.execute(
                    f"INSERT INTO {self.results} (id, task_path, queue_name, priority, run_after, "
                    "takes_context, args, kwargs, status, enqueued_at, errors, worker_ids) "
                    "VALUES (%s, %s, %s, %s, %s, %s, %s, %s, 'READY', now(), '[]', '[]') "
                    "RETURNING enqueued_at",
                    [result.id, task.module_path, task.queue_name, task.priority, task.run_after,
                     task.takes_context, json.dumps(result.args), json.dumps(result.kwargs)])
                (enqueued_at,) = c.fetchone()
                # nucleus takes lower priorities first; Django's higher.
                c.execute(
                    f"INSERT INTO {_quote(self.queue_table(task.queue_name))} "
                    "(result_id, priority, available_at) VALUES (%s, %s, COALESCE(%s, now()))",
                    [result.id, -task.priority, task.run_after])
        object.__setattr__(result, "enqueued_at", enqueued_at)
        task_enqueued.send(type(self), task_result=result)
        return result

    # --- results ---------------------------------------------------------------

    _COLUMNS = ("id, task_path, queue_name, priority, run_after, takes_context, args, kwargs, "
                "status, enqueued_at, started_at, finished_at, last_attempted_at, return_value, "
                "errors, worker_ids")

    def get_result(self, result_id):
        with self.connection.cursor() as c:
            c.execute(f"SELECT {self._COLUMNS} FROM {self.results} WHERE id = %s", [result_id])
            row = c.fetchone()
        if row is None:
            raise TaskResultDoesNotExist(result_id)
        return self.result_of(row)

    def result_of(self, row):
        """A ``TaskResult`` of a row of the results table (``_COLUMNS``)."""
        (id_, path, queue, priority, run_after, takes_context, args, kwargs, status, enqueued_at,
         started_at, finished_at, last_attempted_at, return_value, errors, worker_ids) = row
        task = import_string(path)
        if not isinstance(task, Task):
            raise TaskResultDoesNotExist(f"{path!r} is not a task")
        task = Task(func=task.func, priority=priority, backend=self.alias, queue_name=queue,
                    run_after=run_after, takes_context=takes_context)
        result = TaskResult(
            task=task, id=id_, status=TaskResultStatus(status), enqueued_at=enqueued_at,
            started_at=started_at, finished_at=finished_at, last_attempted_at=last_attempted_at,
            args=_json(args), kwargs=_json(kwargs), backend=self.alias,
            errors=[TaskError(exception_class_path=e["exception_class_path"],
                              traceback=e["traceback"]) for e in _json(errors)],
            worker_ids=_json(worker_ids))
        object.__setattr__(result, "_return_value", _json(return_value))
        return result


def _json(value):
    """A json column's value (Django's connection gives json as its text)."""
    if isinstance(value, (str, bytes)):
        return json.loads(value)
    return value



class LeaseExpired(Exception):
    """A task's worker stopped (its lease ran out) on its last attempt —
    the error a ``FAILED`` result names then."""
