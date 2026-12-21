# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""GET /books (?author=), POST /books, GET /books/<id>, GET /about."""
import datetime
import json

import nucleus
from django.conf import settings
from django.db import connections, transaction
from django.http import HttpResponseNotAllowed, JsonResponse
from django.views.decorators.csrf import csrf_exempt

from .models import Book


@csrf_exempt
def books(request):
    if request.method == "GET":
        found = Book.objects.all()
        if "author" in request.GET:
            found = found.filter(author=request.GET["author"])
        return JsonResponse([b.as_dict() for b in found], safe=False)
    if request.method == "POST":
        data = json.loads(request.body)
        published = data.get("published")
        with transaction.atomic():
            b = Book.objects.create(
                title=data["title"],
                author=data["author"],
                published=datetime.date.fromisoformat(published) if published else None,
            )
        r = JsonResponse(b.as_dict(), status=201)
        r["Location"] = f"/books/{b.pk}"
        return r
    return HttpResponseNotAllowed(["GET", "POST"])


def book(request, pk):
    try:
        return JsonResponse(Book.objects.get(pk=pk).as_dict())
    except Book.DoesNotExist:
        return JsonResponse({"error": "no such book"}, status=404)


ROLES = {nucleus.ROLE_PRIMARY: "primary", nucleus.ROLE_REPLICA: "replica",
         nucleus.ROLE_READ_ONLY: "read-only"}


def about(request):
    """The settings as the application runs with them: for each
    database alias, the server its connection settled on and its role."""
    out = {}
    for alias in settings.DATABASES:
        c = connections[alias]
        c.ensure_connection()
        raw = c.connection
        out[alias] = {
            "server": raw.server_version,
            "host": f"{raw.server_host}:{raw.server_port}",
            "role": ROLES.get(raw.role, "unknown"),
            "target": c.settings_dict["OPTIONS"]["target"],
            "tls": "tls_ca" in c.settings_dict["OPTIONS"] or "tls" in c.settings_dict["OPTIONS"],
            "conn_max_age": c.settings_dict["CONN_MAX_AGE"],
        }
    return JsonResponse(out)
