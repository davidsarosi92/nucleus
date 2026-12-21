# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""bookshelf's settings: nucleus as Django's database (README.md).

Everything that differs between a laptop, CI and production is read from
the environment, with a default that reaches a local server as it
starts; the password is never written here.
"""

import os
from pathlib import Path

BASE_DIR = Path(__file__).resolve().parent.parent


def env(name, default=None):
    """The environment's value, or ``default`` when unset or empty."""
    return os.environ.get(name) or default


SECRET_KEY = env("DJANGO_SECRET_KEY", "only-for-development")
DEBUG = env("DJANGO_DEBUG", "1") == "1"
ALLOWED_HOSTS = env("DJANGO_ALLOWED_HOSTS", "127.0.0.1,localhost").split(",")

INSTALLED_APPS = [
    "django.contrib.contenttypes",
    "django.contrib.auth",
    "books",
]
MIDDLEWARE = ["django.middleware.common.CommonMiddleware"]
ROOT_URLCONF = "bookshelf.urls"
WSGI_APPLICATION = "bookshelf.wsgi.application"
DEFAULT_AUTO_FIELD = "django.db.models.BigAutoField"
USE_TZ = True
TIME_ZONE = "Europe/Budapest"


def nucleus(target):
    """One connection's settings: where, as whom, how (``OPTIONS`` go to
    ``nucleus.connect`` as they are — drivers/python/README.md)."""
    options = {
        # Seconds to wait for a connection.
        "timeout": float(env("NUCLEUS_CONNECT_TIMEOUT", "10")),
        # Which of a cluster's servers to settle on: primary, any,
        # replica or prefer-replica.
        "target": target,
    }
    # A cluster: the other members, tried after HOST in turn — the one
    # `target` asks for found among them, and found again after a failover.
    if env("NUCLEUS_HOSTS"):
        options["hosts"] = env("NUCLEUS_HOSTS")
    # TLS, the server's certificate checked against this CA (PEM); without
    # a CA file, NUCLEUS_TLS=1 checks it against the system's CAs.
    if env("NUCLEUS_TLS_CA"):
        options["tls_ca"] = env("NUCLEUS_TLS_CA")
    elif env("NUCLEUS_TLS") == "1":
        options["tls"] = True
    # A client certificate (mutual TLS): one naming the user logs it in
    # without a password, if the server accepts its CA.
    if env("NUCLEUS_TLS_CERT") and env("NUCLEUS_TLS_KEY"):
        options["tls_cert"] = env("NUCLEUS_TLS_CERT")
        options["tls_key"] = env("NUCLEUS_TLS_KEY")
    return {
        "ENGINE": "django_nucleus",
        "HOST": env("NUCLEUS_HOST", "127.0.0.1"),
        "PORT": int(env("NUCLEUS_PORT", "20035")),
        # A database on the server — or, without a server, one in this
        # process: "file:bookshelf.db" (the embedded edition).
        "NAME": env("NUCLEUS_DATABASE", "nucleus"),
        "USER": env("NUCLEUS_USER", "nucleus"),
        "PASSWORD": env("NUCLEUS_PASSWORD", "nucleus"),
        # Django's persistent connections: kept for this many seconds
        # (0: one per request), checked before reuse.
        "CONN_MAX_AGE": int(env("NUCLEUS_CONN_MAX_AGE", "60")),
        "CONN_HEALTH_CHECKS": True,
        "OPTIONS": options,
    }


DATABASES = {
    # Writes, and reads that must see them: the primary.
    "default": nucleus("primary"),
    # Other reads: a replica when the cluster has one, else the primary
    # (bookshelf/routers.py).  The test runner uses default's database
    # for it.
    "replica": {**nucleus("prefer-replica"), "TEST": {"MIRROR": "default"}},
}
DATABASE_ROUTERS = ["bookshelf.routers.ReadsToReplicas"]

LOGGING = {
    "version": 1,
    "handlers": {"console": {"class": "logging.StreamHandler"}},
    "root": {"handlers": ["console"], "level": env("DJANGO_LOG_LEVEL", "WARNING")},
}
