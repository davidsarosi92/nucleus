# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""``manage.py dbshell``: nucleus's SQL shell, ``nucleus sql``."""

from django.db.backends.base.client import BaseDatabaseClient

from .embedded import embedded_path, is_embedded


class DatabaseClient(BaseDatabaseClient):
    executable_name = "nucleus"

    @classmethod
    def settings_to_cmd_args_env(cls, settings_dict, parameters):
        name = settings_dict["NAME"] or "nucleus"
        args = [cls.executable_name, "sql"]
        env = None
        if is_embedded(name):
            path, _ = embedded_path(name)
            args.append(path if path else ":memory:")
        else:
            args += ["-h", settings_dict["HOST"] or "127.0.0.1"]
            if settings_dict["PORT"]:
                args += ["-p", str(settings_dict["PORT"])]
            args += ["-U", settings_dict["USER"] or "nucleus", "-d", name]
            if settings_dict["PASSWORD"]:
                # Not on the command line, where the process list shows it.
                env = {"NCPASSWORD": str(settings_dict["PASSWORD"])}
        args.extend(parameters)
        return args, env
