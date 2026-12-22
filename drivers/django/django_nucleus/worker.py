# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The worker of ``NucleusTaskBackend`` (``manage.py nucleus_worker``):
takes its queues' tasks under a lease and runs each once."""

import json
import logging
import os
import socket
import time
from contextlib import nullcontext
from traceback import format_exception

from django.db import close_old_connections, transaction
from django.tasks import task_backends
from django.tasks.base import TaskContext
from django.tasks.signals import task_finished, task_started
from django.utils.json import normalize_json

from .cache import _quote, sqlstate
from .tasks import LeaseExpired, NucleusTaskBackend

logger = logging.getLogger("django_nucleus.worker")

# A conflict (40001) on a task's transaction runs it again this many times.
_CONFLICT_RETRIES = 10
# The dead letters' consumer group.
_GROUP = "django_nucleus"


class Worker:
    """Runs task backend ``backend``'s tasks (an alias of ``TASKS``) from
    ``queues`` (all the backend's by default), ``batch`` taken at a time,
    looking again after ``interval`` seconds when there were none."""

    def __init__(self, backend="default", queues=None, batch=1, interval=1.0, worker_id=None):
        b = task_backends[backend]
        if not isinstance(b, NucleusTaskBackend):
            raise ValueError(f"task backend {backend!r} is not a NucleusTaskBackend")
        self.backend = b
        self.queues = sorted(queues or b.queues)
        unknown = set(self.queues) - set(b.queues)
        if unknown:
            raise ValueError(f"queues {sorted(unknown)} are not task backend {backend!r}'s")
        self.batch = max(int(batch), 1)
        self.interval = float(interval)
        self.worker_id = worker_id or f"{socket.gethostname()}-{os.getpid()}"
        self.stopping = False
        self._t = {q: _quote(b.queue_table(q)) for q in self.queues}

    @property
    def _db(self):
        return self.backend.database

    def _execute(self, sql, params=()):
        with self.backend.connection.cursor() as c:
            c.execute(sql, params)
            if not c.description:
                return []
            names = [d[0] for d in c.description]
            return [dict(zip(names, row)) for row in c.fetchall()]

    # --- the loop --------------------------------------------------------------

    def run(self, max_tasks=None, until_empty=False):
        """Runs tasks until ``stop()`` (a signal), ``max_tasks`` have run,
        or — ``until_empty`` — none is left to take.  Returns how many ran."""
        self.backend.create_tables()
        ran = 0
        while not self.stopping:
            close_old_connections()
            n = self.run_once(None if max_tasks is None else max_tasks - ran)
            ran += n
            if max_tasks is not None and ran >= max_tasks:
                break
            if n == 0:
                if until_empty:
                    break
                time.sleep(self.interval)
        return ran

    def stop(self):
        """Stops after the task running now."""
        self.stopping = True

    def run_once(self, limit=None):
        """One look at each queue: up to ``batch`` tasks taken and run, then
        its dead letters — tasks whose last attempt's lease ran out, which
        the take moved there — marked failed.  Returns how many tasks ran."""
        ran = 0
        for queue in self.queues:
            n = self.batch if limit is None else min(self.batch, limit - ran)
            if n > 0:
                for task in self._execute(f"TAKE result_id FROM {self._t[queue]} LIMIT {n}"):
                    if self.stopping:
                        # Taken, not started: available again at once.
                        self._release(queue, task)
                        continue
                    self._run(queue, task)
                    ran += 1
            self._dead_letters(queue)
        return ran

    def _release(self, queue, task):
        try:
            self._execute(
                f"FAIL TASK %s OF {self._t[queue]} ATTEMPT %s RETRY AFTER interval '0 seconds'",
                [task["id"], task["attempt"]])
        except Exception:  # its lease runs out anyway
            logger.exception("could not give back task %s", task["result_id"])

    def _dead_letters(self, queue):
        """Results of tasks whose last attempt's lease ran out made
        ``FAILED`` (the queue moved them to its dead letters)."""
        dead = _quote(self.backend.queue_table(queue) + "_dead")
        with transaction.atomic(using=self._db):
            for row in self._execute(
                    f"CONSUME task_id, attempts, error, result_id FROM {dead} GROUP {_GROUP} LIMIT 100"):
                error = {"exception_class_path": f"{LeaseExpired.__module__}.{LeaseExpired.__qualname__}",
                         "traceback": f"{row['error']} (attempt {row['attempts']})"}
                self._finished(row["result_id"], "FAILED", None, error)
                logger.warning("task %s failed: %s", row["result_id"], row["error"])

    # --- one task ----------------------------------------------------------------

    def _run(self, queue, task):
        result_id = task["result_id"]
        rows = self._execute(f"SELECT status, worker_ids FROM {self.backend.results} WHERE id = %s",
                             [result_id])
        if not rows or rows[0]["status"] in ("SUCCESSFUL", "FAILED"):
            # Its result gone (deleted) or already final: nothing to run.
            self._finish_task(queue, task)
            return
        workers = _json(rows[0]["worker_ids"]) + [self.worker_id]
        self._execute(
            f"UPDATE {self.backend.results} SET status = 'RUNNING', started_at = COALESCE(started_at, now()), "
            "last_attempted_at = now(), worker_ids = %s WHERE id = %s", [json.dumps(workers), result_id])
        try:
            result = self.backend.get_result(result_id)
        except Exception as e:  # the task's function gone from the code
            with transaction.atomic(using=self._db):
                self._finished(result_id, "FAILED", None, _error(e))
                self._finish_task(queue, task)
            return
        task_started.send(sender=type(self.backend), task_result=result)
        atomic = self.backend.settings["ATOMIC"]
        for _ in range(_CONFLICT_RETRIES):
            try:
                with transaction.atomic(using=self._db) if atomic else nullcontext():
                    value = normalize_json(self._call(result))
                    if atomic:
                        self._finished(result_id, "SUCCESSFUL", value)
                        self._finish_task(queue, task)
                if not atomic:
                    with transaction.atomic(using=self._db):
                        self._finished(result_id, "SUCCESSFUL", value)
                        self._finish_task(queue, task)
                break
            except Exception as e:
                code = sqlstate(e)
                if code == "40001":
                    continue  # a conflict: its work, rolled back, runs again
                if code == "55000":
                    logger.warning("task %s: its lease ran out, another worker has it", result_id)
                    return
                logger.exception("task %s failed", result_id)
                try:
                    with transaction.atomic(using=self._db):
                        self._finished(result_id, "FAILED", None, _error(e))
                        self._finish_task(queue, task)
                except Exception as e2:
                    if sqlstate(e2) != "55000":
                        raise
                    return
                break
        task_finished.send(sender=type(self.backend), task_result=self.backend.get_result(result_id))

    def _call(self, result):
        task = result.task
        if task.takes_context:
            return task.call(TaskContext(task_result=result), *result.args, **result.kwargs)
        return task.call(*result.args, **result.kwargs)

    def _finished(self, result_id, status, value, error=None):
        ttl = self.backend.settings["RESULT_TTL"]
        expires, p = ("NULL", []) if ttl is None else ("now() + %s * interval '1 second'", [float(ttl)])
        errors = ""
        if error is not None:
            errors = ", errors = %s"
            rows = self._execute(f"SELECT errors FROM {self.backend.results} WHERE id = %s", [result_id])
            p_errors = [json.dumps((_json(rows[0]["errors"]) if rows else []) + [error])]
        else:
            p_errors = []
        self._execute(
            f"UPDATE {self.backend.results} SET status = %s, finished_at = now(), return_value = %s"
            f"{errors}, expires = {expires} WHERE id = %s",
            [status, None if value is None else json.dumps(value), *p_errors, *p, result_id])

    def _finish_task(self, queue, task):
        self._execute(f"FINISH TASK %s OF {self._t[queue]} ATTEMPT %s", [task["id"], task["attempt"]])


def _error(e):
    t = type(e)
    return {"exception_class_path": f"{t.__module__}.{t.__qualname__}",
            "traceback": "".join(format_exception(e))}


def _json(value):
    if isinstance(value, (str, bytes)):
        return json.loads(value)
    return value if value is not None else []

