# Changelog

## Unreleased

## 0.1.5 — 2026-12-29 (preview)

- With the Java driver 0.2.5.

## 0.1.4 — 2026-12-27 (preview)

- With the Java driver 0.2.4, which refuses a server that never proved it
  knows the password.

## 0.1.3 — 2026-12-24 (preview)

- On the Java driver 0.2.3 (`Statement.cancel()`, an array's and an
  interval's text as the server's).

## 0.1.2 — 2026-12-22 (preview)

- On the Java driver 0.2.2 (a cursor stopped by another statement throws
  when read again, instead of ending).
- The tests' JSON mapping on jackson-databind 2.23.1 (2.19.2 had sixteen
  advisories, with its jackson-core; test scope only — the dialect ships
  without it).

## 0.1.1 — 2026-12-22 (preview)

- On the Java driver 0.2.1 (its README corrected); nothing else changed.
  An application using it: `examples/spring-boot`.

## 0.1.0 — 2026-12-21 (preview)

- The first version: `org.nucleusdb.hibernate.NucleusDialect`, found by
  itself from the JDBC connection (`NucleusDialectResolver`), on
  Hibernate ORM 7 (Spring Boot 4) and 6.6 (Spring Boot 3.5).  Identity
  and sequence ids, JSON, LOBs as `bytea` and `text`, `uuid`, `numeric`,
  enums, `OffsetDateTime`, `@Version`, pessimistic locks, paging,
  bulk statements and schema export and validation are tested
  (`HibernateTest`).  Needs nucleus 0.4.0 or later and
  `org.nucleusdb:nucleus-client` 0.2.0 (its JDBC driver).
