# Changelog

## Unreleased

## 0.1.2 — 2026-12-22 (preview)

- The tests' JSON mapping on jackson-databind 2.23.1 (it was 2.19.2, with
  twelve advisories, GHSA-j3rv-43j4-c7qm and others).  A test dependency
  only: the dialect itself is unchanged, and an application brings its
  own Jackson.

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
