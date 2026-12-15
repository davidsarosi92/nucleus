-- SPDX-FileCopyrightText: 2026 Dávid Sárosi
-- SPDX-License-Identifier: AGPL-3.0-only
-- The corpus's cluster (PLAN.md §M29 U6): SQL on the cluster's ranges.
CREATE TABLE kinds (id int PRIMARY KEY, i8 bigint, t text, j jsonb, d date);
INSERT INTO kinds SELECT g, g::bigint * 1000000007, 'row ' || g, jsonb_build_object('g', g), date '2026-01-01' + g
FROM generate_series(1, 1000) AS g;
CREATE INDEX kinds_t ON kinds (t);
UPDATE kinds SET t = t || ' changed' WHERE id % 50 = 0;
DELETE FROM kinds WHERE id % 97 = 0;
