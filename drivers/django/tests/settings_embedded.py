# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""Django's own test suite on nucleus, a database in this process:
``tests/runtests.py --settings=settings_embedded`` (tests/README.md)."""

DATABASES = {
    "default": {"ENGINE": "django_nucleus", "NAME": ":memory:default"},
    "other": {"ENGINE": "django_nucleus", "NAME": ":memory:other"},
}

SECRET_KEY = "django_tests_secret_key"
PASSWORD_HASHERS = ["django.contrib.auth.hashers.MD5PasswordHasher"]
DEFAULT_AUTO_FIELD = "django.db.models.AutoField"
USE_TZ = False
