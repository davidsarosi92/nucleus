-- SPDX-FileCopyrightText: 2026 Dávid Sárosi
-- SPDX-License-Identifier: AGPL-3.0-only
SELECT count(*) || ':' || sum(id) || ':' || sum(i8) || ':' || sum(n) FROM kinds
SELECT string_agg(t || '|' || d || '|' || ts || '|' || encode(by, 'hex') || '|' || u || '|' || m || '|' || arr::text || '|' || iv || '|' || (j->>'g'), ',' ORDER BY id) FROM kinds WHERE id % 113 = 1
SELECT round(sum(f8)::numeric, 6) || ':' || count(*) FILTER (WHERE b) FROM kinds
SELECT count(*) FROM kinds WHERE t = 'row 100 changed'
SELECT count(*) FROM kinds WHERE j->>'g' = '501'
SELECT count(*) FROM kinds WHERE m = 'busy'
SELECT nextval('ticket')
SELECT count(*) || ':' || sum(id) FROM notes WHERE body @@ 'Szeged'
SELECT count(*) || ':' || round(max(d)::numeric, 6) FROM (SELECT embedding <=> '[1,1,1,1]'::vector AS d FROM notes ORDER BY embedding <=> '[1,1,1,1]'::vector LIMIT 5) AS near
SELECT count(*) || ':' || sum(n) || ':' || sum(total) FROM metrics_hourly
SELECT string_agg(kind || ' ' || name, ',' ORDER BY kind, name) FROM nc_catalog.definitions
