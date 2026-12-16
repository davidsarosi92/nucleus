# Changelog

## Unreleased

- The Dart driver (nucleus PLAN.md §M14.36 DF1): nucleus's protocol
  (version 12) in Dart, over TCP, TLS (client certificates; the password
  proved by SCRAM-SHA-256, bound to the TLS session), a Unix socket or a
  WebSocket; every type both ways, errors with their SQLSTATE and hint,
  transactions, cursors, pipelines and `executeMany`, `COPY … FROM
  STDIN`, a collection's documents, streams, task queues, live queries,
  subject keys, encrypted columns, bearer tokens, sync.
