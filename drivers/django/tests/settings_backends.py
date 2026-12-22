# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The cache and task backends' tests (``nucleus_tests``): against the
server ``NUCLEUS_HOST``/``NUCLEUS_PORT`` (scripts/driver-tests.sh's) when
set, else a database in this process (``NUCLEUS_EMBEDDED_LIB``).

    PYTHONPATH=drivers/python:drivers/django:drivers/django/tests \\
      django-admin test nucleus_tests --settings=settings_backends
"""

import os

if os.environ.get("NUCLEUS_HOST"):
    _db = {"ENGINE": "django_nucleus", "NAME": "backends", "HOST": os.environ["NUCLEUS_HOST"],
           "PORT": os.environ.get("NUCLEUS_PORT", ""), "USER": "nucleus", "PASSWORD": "nucleus"}
else:
    _db = {"ENGINE": "django_nucleus", "NAME": ":memory:backends"}

DATABASES = {
    "default": _db,
    # The same database through a pool (OPTIONS["pool"]).
    "pooled": {**_db, "OPTIONS": {"pool": {"max_size": 2, "timeout": 10}}, "CONN_MAX_AGE": 0,
               "TEST": {"MIRROR": "default"}},
}
INSTALLED_APPS = ["django_nucleus", "nucleus_tests"]
CACHES = {
    "default": {"BACKEND": "django_nucleus.cache.NucleusCache", "LOCATION": "test_cache"},
    "lsm": {"BACKEND": "django_nucleus.cache.NucleusCache", "LOCATION": "test_cache_lsm",
            "OPTIONS": {"ENGINE": "lsm"}},
}
TASKS = {
    "default": {"BACKEND": "django_nucleus.tasks.NucleusTaskBackend",
                "QUEUES": ["default", "other"], "OPTIONS": {"LEASE": 30}},
    # A short lease and one attempt: a worker that stops is seen at once.
    "brief": {"BACKEND": "django_nucleus.tasks.NucleusTaskBackend", "QUEUES": ["default"],
              "OPTIONS": {"PREFIX": "brief_tasks", "LEASE": 1, "MAX_ATTEMPTS": 1, "RESULT_TTL": None}},
    "plain": {"BACKEND": "django_nucleus.tasks.NucleusTaskBackend", "QUEUES": ["default"],
              "OPTIONS": {"PREFIX": "plain_tasks", "ATOMIC": False}},
}
SECRET_KEY = "nucleus-backends-tests"
DEFAULT_AUTO_FIELD = "django.db.models.AutoField"
USE_TZ = True
# The tasks that fail on purpose: their tracebacks not in the output.
LOGGING = {"version": 1, "disable_existing_loggers": False,
           "loggers": {"django_nucleus.worker": {"level": "CRITICAL"},
                       "django.tasks": {"level": "CRITICAL"}}}
