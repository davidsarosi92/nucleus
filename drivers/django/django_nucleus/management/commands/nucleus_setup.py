# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""``manage.py nucleus_setup [--database alias]``: makes the tables of the
nucleus caches and task backends, whatever is missing."""

from django.core.management.base import BaseCommand

from django_nucleus.setup import setup


class Command(BaseCommand):
    help = "Makes the tables of the nucleus caches and task backends (CACHES, TASKS)."

    def add_arguments(self, parser):
        parser.add_argument("--database", help="only this database (default: every nucleus one)")

    def handle(self, *args, database=None, verbosity=1, **options):
        made = setup(database, verbosity=verbosity, stdout=self.stdout)
        if not made and verbosity:
            self.stdout.write("nucleus: no nucleus cache or task backend here\n")
