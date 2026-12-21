# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The application against a nucleus server with its settings from the
environment, as deployed: ``python3 manage.py test`` (the test runner
makes a database of its own on the server, and drops it after)."""
import os

from django.test import TransactionTestCase


class Bookshelf(TransactionTestCase):
    # (Not TestCase: its transaction would hide a request's writes from
    # the next request's reads, made on the "replica" connection.)
    databases = {"default", "replica"}

    def test_books_go_in_and_come_back(self):
        r = self.client.post(
            "/books",
            {"title": "Égig érő fa", "author": "Lázár Ervin", "published": "1976-05-01"},
            content_type="application/json",
        )
        self.assertEqual(r.status_code, 201, r.content)
        location = r["Location"]
        one = self.client.get(location).json()
        self.assertEqual(one["title"], "Égig érő fa")
        self.assertEqual(one["published"], "1976-05-01")
        found = self.client.get("/books", {"author": "Lázár Ervin"}).json()
        self.assertEqual([b["id"] for b in found], [one["id"]])
        self.assertEqual(self.client.get("/books/0").status_code, 404)

    def test_about_shows_the_settings(self):
        about = self.client.get("/about").json()
        self.assertEqual(about["default"]["role"], "primary")
        self.assertEqual(about["default"]["target"], "primary")
        self.assertEqual(about["replica"]["target"], "prefer-replica")
        tls = bool(os.environ.get("NUCLEUS_TLS_CA") or os.environ.get("NUCLEUS_TLS") == "1")
        self.assertEqual(about["default"]["tls"], tls)
        expected = os.environ.get("BOOKSHELF_EXPECT_HOST")
        if expected:
            self.assertEqual(about["default"]["host"], expected)
