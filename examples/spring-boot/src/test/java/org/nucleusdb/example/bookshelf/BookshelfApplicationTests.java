// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.example.bookshelf;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import org.junit.jupiter.api.Test;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.boot.test.context.SpringBootTest;
import org.springframework.boot.test.web.server.LocalServerPort;

/**
 * The application started with its settings (from the environment, as
 * deployed) against a nucleus server, and asked over HTTP: a book added,
 * found again by its id and its author, and /about showing the settings
 * the connections were made with.
 */
@SpringBootTest(webEnvironment = SpringBootTest.WebEnvironment.RANDOM_PORT)
class BookshelfApplicationTests {
    @LocalServerPort
    int port;

    @Value("${spring.datasource.hikari.maximum-pool-size}")
    int poolSize;

    @Value("${spring.profiles.active:}")
    String profiles;

    final HttpClient http = HttpClient.newHttpClient();

    HttpResponse<String> send(HttpRequest.Builder b) throws Exception {
        return http.send(b.build(), HttpResponse.BodyHandlers.ofString());
    }

    URI at(String path) {
        return URI.create("http://127.0.0.1:" + port + path);
    }

    @Test
    void booksGoInAndComeBack() throws Exception {
        String author = "Author " + System.nanoTime();
        HttpResponse<String> added = send(HttpRequest.newBuilder(at("/books"))
                .header("Content-Type", "application/json")
                .POST(HttpRequest.BodyPublishers.ofString(
                        "{\"title\":\"Égig érő fa\",\"author\":\"" + author + "\",\"published\":\"1976-05-01\"}")));
        assertEquals(201, added.statusCode(), added.body());
        String location = added.headers().firstValue("Location").orElseThrow();

        HttpResponse<String> one = send(HttpRequest.newBuilder(at(location)));
        assertEquals(200, one.statusCode());
        assertTrue(one.body().contains("Égig érő fa"), one.body());
        assertTrue(one.body().contains("1976-05-01"), one.body());

        HttpResponse<String> byAuthor = send(HttpRequest.newBuilder(
                at("/books?author=" + author.replace(" ", "%20"))));
        assertTrue(byAuthor.body().contains(location.substring("/books/".length())), byAuthor.body());

        assertEquals(404, send(HttpRequest.newBuilder(at("/books/0"))).statusCode());
    }

    @Test
    void aboutShowsTheSettings() throws Exception {
        String about = send(HttpRequest.newBuilder(at("/about"))).body();
        assertTrue(about.contains("\"role\":\"primary\""), about);
        assertTrue(about.contains("\"pool\":" + poolSize), about);
        assertTrue(about.contains("\"applicationName\":\"bookshelf\""), about);
        assertTrue(about.contains("\"tls\":" + profiles.contains("tls")), about);
        String expected = System.getenv("BOOKSHELF_EXPECT_HOST");
        if (expected != null) assertTrue(about.contains("\"host\":\"" + expected + "\""), about);
    }
}
