# Changelog

## Unreleased

- gRPC (nucleus PLAN.md §M16.6b P1): the front end `grpc` (`--grpc`,
  `127.0.0.1:20040`) serving `nucleus.v1.Nucleus` over HTTP/2 —
  `Query` (a statement, its rows streamed in batches, its command tag)
  and `Subscribe` (a live query: its rows, then each commit's changes);
  the caller logged in by the call's metadata, errors as gRPC statuses
  by SQLSTATE, `grpc-timeout` as the statement's time limit; TLS with
  ALPN `h2`.  The definition in `proto/nucleus/v1/nucleus.proto`.
