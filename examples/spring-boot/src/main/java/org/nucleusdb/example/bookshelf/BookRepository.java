// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.example.bookshelf;

import java.util.List;
import org.springframework.data.jpa.repository.JpaRepository;

/** Spring Data's repository: its queries derived from the method names. */
public interface BookRepository extends JpaRepository<Book, Long> {
    List<Book> findByAuthorOrderByTitle(String author);
}
