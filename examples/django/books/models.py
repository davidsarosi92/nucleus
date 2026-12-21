# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

from django.db import models


class Book(models.Model):
    title = models.TextField()
    author = models.TextField(db_index=True)
    published = models.DateField(null=True, blank=True)
    added = models.DateTimeField(auto_now_add=True)

    class Meta:
        ordering = ["title"]

    def as_dict(self):
        return {
            "id": self.pk,
            "title": self.title,
            "author": self.author,
            "published": self.published.isoformat() if self.published else None,
            "added": self.added.isoformat(),
        }
