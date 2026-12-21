// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.example.bookshelf;

import java.net.URI;
import java.time.LocalDate;
import java.util.List;
import org.springframework.http.ResponseEntity;
import org.springframework.transaction.annotation.Transactional;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestBody;
import org.springframework.web.bind.annotation.RequestParam;
import org.springframework.web.bind.annotation.RestController;

/** GET /books (?author=), GET /books/{id}, POST /books. */
@RestController
public class BookController {
    private final BookRepository books;

    public BookController(BookRepository books) {
        this.books = books;
    }

    /** What a new book is sent as. */
    public record NewBook(String title, String author, LocalDate published) {}

    @GetMapping("/books")
    @Transactional(readOnly = true)
    public List<Book> list(@RequestParam(required = false) String author) {
        return author == null ? books.findAll() : books.findByAuthorOrderByTitle(author);
    }

    @GetMapping("/books/{id}")
    @Transactional(readOnly = true)
    public ResponseEntity<Book> one(@PathVariable long id) {
        return ResponseEntity.of(books.findById(id));
    }

    @PostMapping("/books")
    @Transactional
    public ResponseEntity<Book> add(@RequestBody NewBook b) {
        Book saved = books.saveAndFlush(new Book(b.title(), b.author(), b.published()));
        return ResponseEntity.created(URI.create("/books/" + saved.getId())).body(saved);
    }
}
