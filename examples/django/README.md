# bookshelf on Django

> **New in 0.4.3.** A Django project on nucleus whose settings come from
> the environment: `django-nucleus-db`, a model and its migration, reads
> to a replica by a database router.

A bookshelf over HTTP — `GET /books` (`?author=`), `POST /books`,
`GET /books/<id>` — and `GET /about`, the settings as it runs with them:
for each database alias, the server its connection settled on and its
role.

```sh
nucleus server ./mydb                      # a server, in another terminal
cd examples/django
python3 -m venv venv && venv/bin/pip install -r requirements.txt
venv/bin/python manage.py migrate
venv/bin/python manage.py runserver        # http://127.0.0.1:8000
venv/bin/python manage.py test             # against the server: a test database of its own
```

## The settings

[`bookshelf/settings.py`](bookshelf/settings.py) builds `DATABASES` from
the environment:

| variable | what | default |
|---|---|---|
| `NUCLEUS_HOST`, `NUCLEUS_PORT` | the server | `127.0.0.1`, `20035` |
| `NUCLEUS_HOSTS` | a cluster's other members, `host:port,host:port`, tried after it | none |
| `NUCLEUS_DATABASE` | the database — or `file:bookshelf.db`, one in this process (no server) | `nucleus` |
| `NUCLEUS_USER`, `NUCLEUS_PASSWORD` | who | `nucleus`, `nucleus` |
| `NUCLEUS_TLS_CA` | TLS, the server checked against the CA (PEM); `NUCLEUS_TLS=1` against the system's | off |
| `NUCLEUS_TLS_CERT`, `NUCLEUS_TLS_KEY` | a client certificate: it logs its user in without a password | none |
| `NUCLEUS_CONNECT_TIMEOUT` | seconds to wait for a connection | `10` |
| `NUCLEUS_CONN_MAX_AGE` | seconds a connection is kept (Django's persistent connections) | `60` |
| `DJANGO_SECRET_KEY`, `DJANGO_DEBUG`, `DJANGO_ALLOWED_HOSTS` | Django's own | development values |

Two aliases: `default` (target `primary`) takes the writes and the
migrations; `replica` (target `prefer-replica`) the reads
([`bookshelf/routers.py`](bookshelf/routers.py)) — a replica of the
cluster when there is one, else the primary.  A replica may be a moment
behind: a read that must see a write just made uses
`Book.objects.using("default")`.

CI runs `manage.py test` on this checkout's drivers, plain and with TLS,
a client certificate and a cluster whose first member does not answer
(`scripts/driver-tests.sh <nucleus> apps`).
