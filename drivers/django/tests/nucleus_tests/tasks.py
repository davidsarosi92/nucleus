# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The tasks the tests enqueue: each writes what it did to ``effects``."""

from django.db import connection
from django.tasks import task


def effect(name):
    with connection.cursor() as c:
        c.execute("INSERT INTO effects (name) VALUES (%s)", [name])


@task(queue_name="default")
def add(a, b):
    effect(f"add {a} {b}")
    return a + b


@task(priority=50)
def urgent(name):
    effect(name)


@task(priority=-50)
def later(name):
    effect(name)


@task()
def breaks(name):
    effect(name)  # rolled back with the task
    raise ValueError(f"no {name}")


@task(takes_context=True)
def attempt(context):
    return context.attempt


@task()
async def asynchronous(x):
    return x * 2


@task(queue_name="other")
def elsewhere(name):
    effect(name)


@task(backend="brief")
def stuck(name):
    effect(name)


@task(backend="plain")
def outside(name):
    effect(name)
    raise RuntimeError("after its effect")
