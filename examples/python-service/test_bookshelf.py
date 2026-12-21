# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The service with its settings (bookshelf.toml and the environment, as
deployed) against a nucleus server, asked over HTTP:
``python3 -m unittest test_bookshelf``."""

import json
import os
import threading
import time
import unittest
import urllib.error
import urllib.request

import bookshelf


class Bookshelf(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.settings = bookshelf.settings(environ={**os.environ, "PORT": "0"})
        cls.settings["http"]["port"] = 0
        cls.server = bookshelf.serve(cls.settings)
        cls.base = f"http://127.0.0.1:{cls.server.server_port}"
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.shelf.close()

    def ask(self, path, body=None):
        req = urllib.request.Request(self.base + path, method="POST" if body is not None else "GET",
                                     data=json.dumps(body).encode() if body is not None else None,
                                     headers={"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=30) as r:
                return r.status, r.headers.get("Location"), json.load(r)
        except urllib.error.HTTPError as e:
            return e.code, None, json.load(e)

    def test_books_go_in_and_come_back(self):
        author = f"Author {time.time_ns()}"
        status, location, added = self.ask("/books", {"title": "Égig érő fa", "author": author,
                                                       "published": "1976-05-01"})
        self.assertEqual(status, 201, added)
        _, _, one = self.ask(location)
        self.assertEqual(one["title"], "Égig érő fa")
        self.assertEqual(one["published"], "1976-05-01")
        _, _, found = self.ask("/books?author=" + urllib.request.quote(author))
        self.assertEqual([b["id"] for b in found], [one["id"]])
        self.assertEqual(self.ask("/books/0")[0], 404)
        status, _, bad = self.ask("/books", {"author": author})
        self.assertEqual((status, bad["code"]), (400, "23502"))

    def test_about_shows_the_settings(self):
        _, _, about = self.ask("/about")
        self.assertEqual(about["writes"]["role"], "primary")
        self.assertEqual(about["writes"]["pool"], self.settings["pool"]["size"])
        self.assertEqual(about["tls"], bool(os.environ.get("NUCLEUS_TLS_CA")))
        expected = os.environ.get("BOOKSHELF_EXPECT_HOST")
        if expected:
            self.assertEqual(about["writes"]["host"], expected)


if __name__ == "__main__":
    unittest.main()
