# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""``manage.py nucleus_worker``: runs the tasks of a ``NucleusTaskBackend``
(``django_nucleus.worker``).  SIGTERM or Ctrl-C stops it after the task
running then."""

import signal

from django.core.management.base import BaseCommand

from django_nucleus.worker import Worker


class Command(BaseCommand):
    help = "Runs the tasks of a nucleus task backend."

    def add_arguments(self, parser):
        parser.add_argument("--backend", default="default", help="the TASKS alias (default: default)")
        parser.add_argument("--queue-name", action="append", dest="queues",
                            help="a queue to take from (repeatable; default: all the backend's)")
        parser.add_argument("--batch-size", type=int, default=1, help="tasks taken at a time")
        parser.add_argument("--interval", type=float, default=1.0,
                            help="seconds to wait when no task was there (default: 1)")
        parser.add_argument("--max-tasks", type=int, help="stop after this many tasks")
        parser.add_argument("--until-empty", action="store_true", help="stop when no task is left")
        parser.add_argument("--worker-id", help="this worker's name in the results")

    def handle(self, *args, backend, queues, batch_size, interval, max_tasks, until_empty,
               worker_id, verbosity=1, **options):
        worker = Worker(backend, queues, batch_size, interval, worker_id)
        for sig in (signal.SIGINT, signal.SIGTERM):
            signal.signal(sig, lambda *_: worker.stop())
        if verbosity:
            self.stdout.write(f"nucleus_worker {worker.worker_id}: {', '.join(worker.queues)}\n")
        ran = worker.run(max_tasks=max_tasks, until_empty=until_empty)
        if verbosity:
            self.stdout.write(f"nucleus_worker: {ran} tasks run\n")
