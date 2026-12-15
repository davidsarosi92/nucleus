-- SPDX-FileCopyrightText: 2026 Dávid Sárosi
-- SPDX-License-Identifier: AGPL-3.0-only
-- The corpus's database (PLAN.md §M29 U6): every feature whose data a
-- later release must read, written by this build.  scripts/corpus.py.
CREATE TYPE mood AS ENUM ('calm', 'busy');
CREATE SEQUENCE ticket START 100;
CREATE TABLE kinds (
  id int PRIMARY KEY,
  i8 bigint, f8 double precision, n numeric(20, 4), b bool, t text,
  d date, ts timestamp, tz timestamptz, by bytea, j jsonb, u uuid,
  m mood, arr int[], iv interval
);
INSERT INTO kinds SELECT g, g::bigint * 1000000007, g / 7.0, g * 1.2345, g % 2 = 0,
  'row ' || g, date '2026-01-01' + g, timestamp '2026-01-01 00:00' + g * interval '1 hour',
  timestamptz '2026-01-01 00:00+00' + g * interval '1 minute', decode(lpad(g::text, 8, '0'), 'hex'),
  jsonb_build_object('g', g, 'tags', jsonb_build_array('a', g)),
  ('00000000-0000-0000-0000-' || lpad(g::text, 12, '0'))::uuid,
  CASE WHEN g % 3 = 0 THEN 'busy'::mood ELSE 'calm'::mood END, ARRAY[g, g + 1], g * interval '1 second'
FROM generate_series(1, 2000) AS g;
CREATE INDEX kinds_t ON kinds (t);
CREATE UNIQUE INDEX kinds_u ON kinds (u);
CREATE INDEX kinds_j ON kinds ((j->>'g'));
CREATE TABLE notes (id int PRIMARY KEY, owner text, body text, embedding vector(4));
INSERT INTO notes SELECT g, 'u' || (g % 5), 'note ' || g || CASE WHEN g % 10 = 0 THEN ' about Szeged' ELSE ' about Pécs' END,
  ARRAY[g % 7, g % 5, g % 3, 1]::vector FROM generate_series(1, 500) AS g;
CREATE INDEX notes_text ON notes USING text (body);
CREATE INDEX notes_vec ON notes USING hnsw (embedding vector_cosine_ops);
CREATE TABLE metrics (at timestamptz, host text, value double precision);
INSERT INTO metrics SELECT timestamptz '2026-01-01 00:00+00' + g * interval '1 minute', 'h' || (g % 3), g % 97
FROM generate_series(1, 3000) AS g;
CREATE MATERIALIZED VIEW metrics_hourly WITH (continuous) AS
  SELECT time_bucket(interval '1 hour', at) AS hour, host, count(*) AS n, sum(value) AS total FROM metrics GROUP BY 1, 2;
CREATE ROLE reader LOGIN PASSWORD 'corpus-reader';
GRANT SELECT ON notes TO reader;
ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY own ON notes TO reader USING (owner = 'u1');
SELECT nextval('ticket'), nextval('ticket');
UPDATE kinds SET t = t || ' changed' WHERE id % 50 = 0;
DELETE FROM kinds WHERE id % 97 = 0;
ANALYZE kinds;
