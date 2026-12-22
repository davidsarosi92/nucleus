# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

"""The task bench/django_backends.py enqueues: one INSERT."""

from django.db import connection
from django.tasks import task


@task()
def effect(n):
    with connection.cursor() as c:
        c.execute("INSERT INTO bench_effects (n) VALUES (%s)", [n])
