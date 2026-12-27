# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""Test databases.  On a server, a branch of the database (DOCS.md §8.32:
made in constant time), emptied, and its clones for parallel tests
branches of it; in this process, a database in memory, or a directory
TEST's NAME gives."""

import os
import shutil
import sys

from django.db.backends.base.creation import BaseDatabaseCreation

import nucleus

from .embedded import close_embedded_database, embedded_path, is_embedded


class DatabaseCreation(BaseDatabaseCreation):
    def _quote(self, name):
        return self.connection.ops.quote_name(name)

    def _get_test_db_name(self):
        test = self.connection.settings_dict["TEST"]["NAME"]
        if test:
            return test
        name = self.connection.settings_dict["NAME"] or "nucleus"
        if is_embedded(name):
            return ":memory:test_" + self.connection.alias
        # (A branch of another database, `shop@dev`: a name has no `@`.)
        return "test_" + name.replace("@", "_")

    def _create_test_db(self, verbosity, autoclobber, keepdb=False):
        name = self._get_test_db_name()
        if is_embedded(name):
            if keepdb:
                return name
            close_embedded_database(name)
            path, _ = embedded_path(name)
            if path and os.path.exists(path):
                if not autoclobber:
                    confirm = input(
                        f"Type 'yes' if you would like to try deleting the test database '{path}', or 'no' to cancel: "
                    )
                    if confirm != "yes":
                        self.log("Tests cancelled.")
                        sys.exit(1)
                shutil.rmtree(path)
            return name
        with self._nodb_cursor() as cursor:
            try:
                cursor.execute("CREATE BRANCH %s" % self._quote(name))
            except Exception as e:
                if getattr(getattr(e, "__cause__", None), "code", None) != "42P04":
                    raise
                if keepdb:
                    return name
                if not autoclobber:
                    confirm = input(
                        f"Type 'yes' if you would like to try deleting the test database '{name}', or 'no' to cancel: "
                    )
                    if confirm != "yes":
                        self.log("Tests cancelled.")
                        sys.exit(1)
                cursor.execute("DROP BRANCH %s" % self._quote(name))
                cursor.execute("CREATE BRANCH %s" % self._quote(name))
        self._empty_branch(name)
        return name

    def _empty_branch(self, name):
        """The branch without the tables and sequences it took from its
        parent: Django's migrations make the test database's own."""
        params = self.connection.get_connection_params()
        params["database"] = name
        conn = nucleus.connect(**params)
        try:
            for _ in range(2):
                tables = [r["name"] for r in conn.execute("SELECT name FROM nc_catalog.tables").records()]
                for t in tables:
                    conn.execute("DROP TABLE IF EXISTS %s CASCADE" % self._quote(t))
            for r in conn.execute("SELECT name FROM nc_catalog.sequences").records():
                conn.execute("DROP SEQUENCE IF EXISTS %s" % self._quote(r["name"]))
        finally:
            conn.close()

    def _destroy_test_db(self, test_database_name, verbosity):
        if is_embedded(test_database_name):
            close_embedded_database(test_database_name)
            path, _ = embedded_path(test_database_name)
            if path and os.path.exists(path):
                shutil.rmtree(path)
            return
        with self._nodb_cursor() as cursor:
            cursor.execute("DROP BRANCH IF EXISTS %s" % self._quote(test_database_name))

    def get_test_db_clone_settings(self, suffix):
        orig = self.connection.settings_dict
        name = orig["NAME"]
        if is_embedded(name):
            return {**orig, "NAME": f"{name}_{suffix}"}
        return {**orig, "NAME": f"{name}_{suffix}"}

    def _clone_test_db(self, suffix, verbosity, keepdb=False):
        source = self.connection.settings_dict["NAME"]
        target = self.get_test_db_clone_settings(suffix)["NAME"]
        if is_embedded(source):
            raise NotImplementedError(
                "a database in this process is not cloned: run its tests with --parallel=1"
            )
        with self._nodb_cursor() as cursor:
            if keepdb:
                exists = cursor.execute(
                    "SELECT 1 FROM nc_catalog.branches WHERE name = %s", [target]
                )
                if cursor.fetchone():
                    return
            cursor.execute("DROP BRANCH IF EXISTS %s" % self._quote(target))
            cursor.execute("CREATE BRANCH %s FROM %s" % (self._quote(target), self._quote(source)))
