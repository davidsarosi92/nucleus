# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""``django_nucleus`` as an app (``INSTALLED_APPS``): its migration makes
the tables of the nucleus cache and task backends, and it brings
``manage.py nucleus_setup`` and ``manage.py nucleus_worker``."""

from django.apps import AppConfig


class NucleusConfig(AppConfig):
    name = "django_nucleus"
    label = "django_nucleus"
    verbose_name = "nucleus"
