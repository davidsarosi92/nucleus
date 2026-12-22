# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The tables of the nucleus cache and task backends, made where their
``DATABASE`` is (``nucleus_setup``, the app's migration)."""

from django.conf import settings
from django.core.cache import caches
from django.db import connections
from django.tasks import task_backends

from .cache import NucleusCache, create_table


def setup(alias=None, verbosity=0, stdout=None):
    """Makes, on database ``alias`` (every nucleus one by default), what
    the caches and task backends there need — whatever is missing.
    Returns what it made, as ``(kind, name)`` pairs."""
    made = []
    for name in settings.CACHES:
        cache = caches[name]
        if isinstance(cache, NucleusCache) and _here(cache.database, alias):
            create_table(connections[cache.database], cache.table, cache.engine)
            made.append(("cache", cache.table))
    from .tasks import NucleusTaskBackend

    for name in getattr(settings, "TASKS", {}) or {}:
        backend = task_backends[name]
        if isinstance(backend, NucleusTaskBackend) and _here(backend.database, alias):
            backend.create_tables(connections[backend.database])
            made.append(("tasks", name))
    if stdout is not None and verbosity:
        for kind, name in made:
            stdout.write(f"nucleus: {kind} {name} ready\n")
    return made


def _here(database, alias):
    if alias is not None and database != alias:
        return False
    return connections.settings[database]["ENGINE"] == "django_nucleus"
