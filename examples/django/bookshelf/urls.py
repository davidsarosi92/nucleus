# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

from django.urls import path

from books import views

urlpatterns = [
    path("books", views.books),
    path("books/<int:pk>", views.book),
    path("about", views.about),
]
