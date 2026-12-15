-- SPDX-FileCopyrightText: 2026 Dávid Sárosi
-- SPDX-License-Identifier: AGPL-3.0-only
SELECT count(*) || ':' || sum(id) || ':' || sum(i8) FROM kinds
SELECT string_agg(t || '|' || d || '|' || (j->>'g'), ',' ORDER BY id) FROM kinds WHERE id % 113 = 1
SELECT count(*) FROM kinds WHERE t = 'row 100 changed'
