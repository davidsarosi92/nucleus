// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.hibernate;

import jakarta.persistence.CascadeType;
import jakarta.persistence.Column;
import jakarta.persistence.Entity;
import jakarta.persistence.EnumType;
import jakarta.persistence.Enumerated;
import jakarta.persistence.FetchType;
import jakarta.persistence.GeneratedValue;
import jakarta.persistence.GenerationType;
import jakarta.persistence.Id;
import jakarta.persistence.JoinColumn;
import jakarta.persistence.LockModeType;
import jakarta.persistence.Lob;
import jakarta.persistence.ManyToOne;
import jakarta.persistence.OneToMany;
import jakarta.persistence.OptimisticLockException;
import jakarta.persistence.Table;
import jakarta.persistence.Version;
import jakarta.persistence.criteria.CriteriaBuilder;
import jakarta.persistence.criteria.CriteriaQuery;
import jakarta.persistence.criteria.Root;
import java.math.BigDecimal;
import java.time.Instant;
import java.time.LocalDate;
import java.time.OffsetDateTime;
import java.time.ZoneOffset;
import java.time.temporal.ChronoUnit;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.UUID;
import org.hibernate.Session;
import org.hibernate.SessionFactory;
import org.hibernate.annotations.JdbcTypeCode;
import org.hibernate.cfg.Configuration;
import org.hibernate.type.SqlTypes;

/**
 * Hibernate ORM on nucleus: the schema it makes, the entities it keeps and the queries it
 * writes, against a running nucleus server (NUCLEUS_HOST, NUCLEUS_PORT). Plain Java: run its
 * main with Hibernate, this module and the JDBC driver on the class path.
 */
public final class HibernateTest {
    public enum Genre { NOVEL, POETRY, ESSAY }

    @Entity(name = "Author")
    @Table(name = "hib_authors")
    public static class Author {
        @Id
        @GeneratedValue(strategy = GenerationType.IDENTITY)
        public Long id;

        @Column(nullable = false, length = 100)
        public String name;

        public LocalDate born;

        public Instant createdAt;

        @JdbcTypeCode(SqlTypes.JSON)
        public Map<String, Object> attrs;

        @OneToMany(mappedBy = "author", cascade = CascadeType.ALL, orphanRemoval = true)
        public List<Book> books = new ArrayList<>();

        public Author() {}

        Author(String name, LocalDate born) {
            this.name = name;
            this.born = born;
            this.createdAt = Instant.now().truncatedTo(ChronoUnit.MICROS);
        }

        Book add(String title, String price, Genre genre) {
            Book b = new Book();
            b.title = title;
            b.price = new BigDecimal(price);
            b.genre = genre;
            b.author = this;
            b.isbn = UUID.randomUUID();
            b.available = true;
            books.add(b);
            return b;
        }
    }

    @Entity(name = "Book")
    @Table(name = "hib_books")
    public static class Book {
        @Id
        @GeneratedValue(strategy = GenerationType.SEQUENCE)
        public Long id;

        @Column(nullable = false)
        public String title;

        @ManyToOne(fetch = FetchType.LAZY, optional = false)
        @JoinColumn(name = "author_id")
        public Author author;

        @Column(precision = 10, scale = 2)
        public BigDecimal price;

        public UUID isbn;

        @Lob
        public String summary;

        @Lob
        public byte[] cover;

        @Enumerated(EnumType.STRING)
        public Genre genre;

        public boolean available;

        public OffsetDateTime published;

        @Version
        public int version;

        public Book() {}
    }

    private static int passed;

    private static void check(boolean ok, String what) {
        if (!ok) throw new AssertionError(what);
    }

    private static void equal(Object got, Object want, String what) {
        if (!Objects.equals(got, want)) throw new AssertionError(what + ": got " + got + ", want " + want);
    }

    interface Body {
        void run() throws Exception;
    }

    private static void test(String name, Body b) throws Exception {
        b.run();
        passed++;
        System.out.println("ok " + name);
    }

    private static SessionFactory factory(String schema) {
        String url = "jdbc:nucleus://" + Objects.requireNonNullElse(System.getenv("NUCLEUS_HOST"), "127.0.0.1") + ":"
                + Objects.requireNonNullElse(System.getenv("NUCLEUS_PORT"), "20035") + "/nucleus";
        return new Configuration()
                .addAnnotatedClass(Author.class)
                .addAnnotatedClass(Book.class)
                // No hibernate.dialect: the resolver finds nucleus's.
                .setProperty("hibernate.connection.url", url)
                .setProperty("hibernate.connection.username", "nucleus")
                .setProperty("hibernate.connection.password", "nucleus")
                .setProperty("hibernate.hbm2ddl.auto", schema)
                .setProperty("hibernate.jdbc.batch_size", "20")
                .setProperty("hibernate.order_inserts", "true")
                .setProperty("hibernate.show_sql", Objects.requireNonNullElse(System.getenv("SHOW_SQL"), "false"))
                .buildSessionFactory();
    }

    public static void main(String[] args) throws Exception {
        SessionFactory sf = factory("create-drop");
        try {
            run(sf);
        } finally {
            sf.close();
        }
        System.out.println("Hibernate: " + passed + " tests passed");
    }

    private static void run(SessionFactory sf) throws Exception {
        test("the dialect is nucleus's", () -> {
            Object dialect = sf.unwrap(org.hibernate.engine.spi.SessionFactoryImplementor.class).getJdbcServices().getDialect();
            check(dialect instanceof NucleusDialect, "resolved: " + dialect.getClass().getName());
        });

        long[] ids = new long[2];
        test("entities persisted (identity, sequence, batches)", () -> {
            sf.inTransaction(s -> {
                Author a = new Author("Szabó Magda", LocalDate.of(1917, 10, 5));
                a.attrs = Map.of("country", "HU", "prizes", List.of("Kossuth", "Femina"));
                Book door = a.add("Az ajtó", "12.50", Genre.NOVEL);
                door.summary = "Egy írónő és házvezetőnője. ".repeat(50);
                door.cover = new byte[] {1, 2, 3, 4};
                door.published = OffsetDateTime.of(1987, 1, 1, 10, 0, 0, 0, ZoneOffset.ofHours(1));
                a.add("Abigél", "9.90", Genre.NOVEL);
                a.add("Bárány Boldizsár", "4.00", Genre.POETRY);
                Author b = new Author("Szerb Antal", LocalDate.of(1901, 5, 1));
                b.add("Utas és holdvilág", "11.00", Genre.NOVEL);
                b.add("A királyné nyaklánca", "7.25", Genre.ESSAY);
                for (int i = 0; i < 30; i++) b.add("Jegyzet " + i, "1.00", Genre.ESSAY);
                s.persist(a);
                s.persist(b);
                ids[0] = a.id;
                ids[1] = b.id;
            });
            check(ids[0] > 0 && ids[1] > ids[0], "identity ids: " + ids[0] + ", " + ids[1]);
        });

        test("read back: types, JSON, LOBs, lazy loading", () -> {
            sf.inSession(s -> {
                Author a = s.find(Author.class, ids[0]);
                equal(a.name, "Szabó Magda", "name");
                equal(a.born, LocalDate.of(1917, 10, 5), "date");
                check(a.createdAt != null, "instant");
                equal(a.attrs.get("country"), "HU", "JSON");
                equal(a.books.size(), 3, "lazy collection");
                Book door = a.books.stream().filter(b -> b.title.equals("Az ajtó")).findFirst().orElseThrow();
                equal(door.price, new BigDecimal("12.50"), "numeric");
                check(door.summary.length() > 1000, "@Lob text");
                equal(door.cover.length, 4, "@Lob bytes");
                equal(door.genre, Genre.NOVEL, "enum");
                equal(door.published.toInstant(), OffsetDateTime.of(1987, 1, 1, 9, 0, 0, 0, ZoneOffset.UTC).toInstant(), "timestamptz");
                check(door.isbn != null, "uuid");
            });
        });

        test("HQL: joins, fetch, paging, aggregates, functions", () -> {
            sf.inSession(s -> {
                List<Book> cheap = s.createSelectionQuery(
                        "from Book b join fetch b.author where b.price < :p and b.genre = :g order by b.title", Book.class)
                        .setParameter("p", new BigDecimal("10"))
                        .setParameter("g", Genre.NOVEL)
                        .getResultList();
                equal(cheap.size(), 1, "one cheap novel");
                equal(cheap.get(0).author.name, "Szabó Magda", "fetched author");
                List<Book> page = s.createSelectionQuery("from Book order by title", Book.class)
                        .setFirstResult(5).setMaxResults(10).getResultList();
                equal(page.size(), 10, "a page");
                List<Object[]> counts = s.createSelectionQuery(
                        "select a.name, count(b), sum(b.price), max(b.price) from Author a join a.books b "
                                + "group by a.name having count(b) > 2 order by a.name", Object[].class).getResultList();
                equal(counts.size(), 2, "two authors");
                equal(counts.get(1)[1], 32L, "Szerb's books");
                Long novels = s.createSelectionQuery("select count(*) from Book b where b.genre in (:gs)", Long.class)
                        .setParameterList("gs", List.of(Genre.NOVEL, Genre.POETRY)).getSingleResult();
                equal(novels, 4L, "in a list");
                String upper = s.createSelectionQuery(
                        "select upper(concat(a.name, '!')) from Author a where a.id = :id", String.class)
                        .setParameter("id", ids[1]).getSingleResult();
                equal(upper, "SZERB ANTAL!", "functions");
                Integer year = s.createSelectionQuery("select year(a.born) from Author a where a.id = :id", Integer.class)
                        .setParameter("id", ids[0]).getSingleResult();
                equal(year, 1917, "year()");
                List<String> withBooks = s.createSelectionQuery(
                        "select a.name from Author a where exists (select 1 from Book b where b.author = a and b.genre = :g) "
                                + "order by a.name", String.class)
                        .setParameter("g", Genre.ESSAY).getResultList();
                equal(withBooks, List.of("Szerb Antal"), "exists");
                String label = s.createSelectionQuery(
                        "select case when b.price > 10 then 'dear' else coalesce(b.summary, 'cheap') end "
                                + "from Book b where b.title = 'Abigél'", String.class).getSingleResult();
                equal(label, "cheap", "case and coalesce");
            });
        });

        test("criteria queries", () -> {
            sf.inSession(s -> {
                CriteriaBuilder cb = s.getCriteriaBuilder();
                CriteriaQuery<Book> q = cb.createQuery(Book.class);
                Root<Book> b = q.from(Book.class);
                q.select(b).where(cb.like(b.get("title"), "Jegyzet 1%")).orderBy(cb.asc(b.get("title")));
                equal(s.createQuery(q).getResultList().size(), 11, "like");
            });
        });

        test("optimistic locking", () -> {
            long bookId = sf.fromSession(s -> s.createSelectionQuery("select b.id from Book b where b.title = 'Abigél'", Long.class)
                    .getSingleResult());
            Book stale = sf.fromSession(s -> s.find(Book.class, bookId));
            sf.inTransaction(s -> s.find(Book.class, bookId).price = new BigDecimal("10.90"));
            int v = sf.fromSession(s -> s.find(Book.class, bookId).version);
            equal(v, 1, "version raised");
            boolean refused = false;
            try {
                sf.inTransaction(s -> {
                    stale.price = new BigDecimal("1.00");
                    s.merge(stale);
                });
            } catch (OptimisticLockException | org.hibernate.StaleStateException e) {
                refused = true;
            }
            check(refused, "a stale update refused");
        });

        test("pessimistic locks", () -> {
            sf.inTransaction(s -> {
                Book b = s.createSelectionQuery("from Book b where b.title = 'Abigél'", Book.class)
                        .setLockMode(LockModeType.PESSIMISTIC_WRITE).getSingleResult();
                check(b != null, "locked");
            });
        });

        test("bulk update and delete, native queries", () -> {
            int updated = sf.fromTransaction(s -> s.createMutationQuery(
                    "update Book set price = price * 2 where genre = :g").setParameter("g", Genre.ESSAY).executeUpdate());
            equal(updated, 31, "updated");
            int deleted = sf.fromTransaction(s -> s.createMutationQuery("delete from Book where title like 'Jegyzet%'")
                    .executeUpdate());
            equal(deleted, 30, "deleted");
            Long n = sf.fromSession(s -> s.createNativeQuery("SELECT count(*) FROM hib_books", Long.class)
                    .getSingleResult());
            equal(n.longValue(), 5L, "native");
        });

        test("orphans removed", () -> {
            sf.inTransaction(s -> {
                Author a = s.find(Author.class, ids[1]);
                a.books.removeIf(b -> b.genre == Genre.ESSAY);
            });
            Long left = sf.fromSession(s -> s.createSelectionQuery("select count(*) from Book where author.id = :id", Long.class)
                    .setParameter("id", ids[1]).getSingleResult());
            equal(left, 1L, "one left");
        });

        test("the schema validates", () -> {
            try (SessionFactory v = factory("validate")) {
                check(v.isOpen(), "validated");
            }
        });

        test("Session.doWork: the JDBC connection", () -> {
            sf.inSession((Session s) -> s.doWork(c -> check(c.getMetaData().getDatabaseProductName().equals("nucleus"), "nucleus")));
        });
    }
}
