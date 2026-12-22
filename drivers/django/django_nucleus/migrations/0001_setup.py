# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The tables of the nucleus caches and task backends (``CACHES``,
``TASKS``) whose database this is — made if missing; a cache or queue
added later is made by ``manage.py nucleus_setup``."""

from django.db import migrations


def forward(apps, schema_editor):
    if schema_editor.connection.vendor != "nucleus":
        return
    from django_nucleus.setup import setup

    setup(schema_editor.connection.alias)


class Migration(migrations.Migration):
    initial = True
    dependencies = []
    operations = [migrations.RunPython(forward, migrations.RunPython.noop)]
