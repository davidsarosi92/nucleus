// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Is a foreign table asked as a local one would be?  Random rows for
//! both, and random questions to both: the answers are to be the same,
//! whatever part of them the other system worked out (PLAN.md §M30 A15).

use crate::laws::Gen;

/// The columns, and their types.
const COLUMNS: [(&str, &str); 13] = [
    ("id", "INT"),
    ("a", "INT"),
    ("big", "BIGINT"),
    ("n", "NUMERIC(12,3)"),
    ("r", "REAL"),
    ("d", "DOUBLE PRECISION"),
    ("t", "TEXT"),
    ("l", "TEXT"),
    ("day", "DATE"),
    ("at", "TIMESTAMP"),
    ("z", "TIMESTAMPTZ"),
    ("tm", "TIME"),
    ("b", "BOOLEAN"),
];

const TEXTS: [&str; 14] = [
    "", " ", "a", "A", "a ", "á", "b", "ab", "aB%", "a_b", "ß", "ss", "🦀", "it's \\",
];

/// Rows and questions.
pub struct Same {
    g: Gen,
    kinds: Vec<&'static str>,
    rows: Vec<String>,
}

fn kinds(but: &[&str]) -> impl Iterator<Item = (&'static str, &'static str)> {
    COLUMNS.into_iter().filter(move |(c, _)| !but.contains(c))
}

impl Same {
    /// The tables' columns, `but` those the other system has no type for.
    pub fn columns(but: &[&str]) -> String {
        let all: Vec<String> = kinds(but).map(|(c, t)| format!("{c} {t}")).collect();
        all.join(", ")
    }

    /// Of `seed`: 400 rows.
    pub fn new(seed: u64, but: &[&str]) -> Same {
        let mut g = Gen::new(seed);
        let kinds: Vec<&str> = kinds(but).map(|(c, _)| c).collect();
        let rows = (0..400)
            .map(|id| {
                let vs: Vec<String> = kinds[1..]
                    .iter()
                    .map(|c| literal(&mut g, c, true))
                    .collect();
                format!("({id}, {})", vs.join(", "))
            })
            .collect();
        Same { g, kinds, rows }
    }

    /// The rows into `table`.
    pub fn insert(&self, table: &str) -> String {
        format!("INSERT INTO {table} VALUES {}", self.rows.join(", "))
    }

    /// Asks `many` questions of `h`, the local table, and of `f`, the
    /// foreign one, by `ask`; panics where the answers differ, or where
    /// too few of them say anything.
    pub fn compare(
        &mut self,
        many: usize,
        what: &str,
        ask: &mut dyn FnMut(&str) -> Vec<Vec<String>>,
    ) {
        let (mut sent, mut some) = (0, 0);
        for n in 0..many {
            let q = question(&mut self.g, &self.kinds);
            let here = ask(&q.replace('$', "h"));
            let sql = q.replace('$', "f");
            let there = ask(&sql);
            if there != here {
                let differ = here.iter().zip(&there).find(|(a, b)| a != b);
                let plan = ask(&format!("EXPLAIN {sql}")).concat().join("|");
                panic!(
                    "{what}, question {n}: {q}\nhere {} rows, there {}: {differ:?}\n{plan}",
                    here.len(),
                    there.len()
                );
            }
            some += usize::from(!here.is_empty());
            if n % 10 == 0 {
                let plan = ask(&format!("EXPLAIN {sql}")).concat().join("|");
                sent += usize::from(!plan.contains("Filter"));
            }
        }
        // (Else the test says nothing.)
        assert!(
            some > many / 2 && sent > many / 100,
            "{what}: {some} answers, {sent} sent whole"
        );
    }
}

fn literal(g: &mut Gen, column: &str, null: bool) -> String {
    if null && g.below(8) == 0 {
        return "NULL".into();
    }
    let n = g.below(20) as i64 - 10;
    match column {
        "id" => format!("{}", g.below(400)),
        "a" => format!("{n}"),
        "big" => format!("{}", n * 900_000_000_000_000),
        "n" => format!("{}.{:03}", n * 1000, g.below(3) * 125),
        "r" => format!("{}::real", n as f64 / 10.0),
        "d" => format!("{}::float8", n as f64 / 3.0),
        "t" => format!("'{}'", TEXTS[g.below(14) as usize].replace('\'', "''")),
        // (Latin-1 has no crab.)
        "l" => format!("'{}'", TEXTS[g.below(12) as usize]),
        "day" => format!("'2026-03-{:02}'::date", 20 + n.abs()),
        "at" => format!(
            "'2026-03-29 {:02}:30:00.00{}'::timestamp",
            n.abs(),
            g.below(3)
        ),
        "z" => format!(
            "'2026-10-25 {:02}:30:00.00{}+01'::timestamptz",
            n.abs(),
            g.below(3)
        ),
        "tm" => format!("'{:02}:00:00.{}'::time", n.abs(), g.below(3)),
        _ => ["true", "false"][g.below(2) as usize].into(),
    }
}

fn condition(g: &mut Gen, kinds: &[&str], q: &str) -> String {
    let c = kinds[g.below(kinds.len() as u64) as usize];
    let op = ["=", "<>", "<", "<=", ">", ">="][g.below(6) as usize];
    match g.below(8) {
        0 => format!("{q}{c} IS {}NULL", ["", "NOT "][g.below(2) as usize]),
        1 => {
            let vs: Vec<String> = (0..1 + g.below(4)).map(|_| literal(g, c, false)).collect();
            format!("{q}{c} IN ({})", vs.join(", "))
        }
        2 | 3 => {
            let c = ["t", "l"][g.below(2) as usize];
            let p = [
                "a%", "%b", "_", "__", "a\\_b", "%\\%", "A%", "% ", "", "á", "s_", "%'%",
            ][g.below(12) as usize]
                .replace('\'', "''");
            format!(
                "{q}{c} {} '{p}'",
                ["LIKE", "NOT LIKE", "ILIKE"][g.below(3) as usize]
            )
        }
        _ => format!("{q}{c} {op} {}", literal(g, c, false)),
    }
}

/// A question of the table `$`.
fn question(g: &mut Gen, kinds: &[&str]) -> String {
    let wheres = |g: &mut Gen, q: &str| {
        let cs: Vec<String> = (0..1 + g.below(3))
            .map(|_| condition(g, kinds, q))
            .collect();
        cs.join([" AND ", " AND ", " OR "][g.below(3) as usize])
    };
    // (What a system has no type for is not asked about.)
    let only = |c: &str, what: &'static str| if kinds.contains(&c) { what } else { "" };
    match g.below(6) {
        0 | 1 => format!("SELECT * FROM $ WHERE {} ORDER BY id", wheres(g, "")),
        2 => {
            let c = kinds[g.below(kinds.len() as u64) as usize];
            format!(
                "SELECT id, {c} FROM $ WHERE {} ORDER BY {c} {} NULLS {}, id LIMIT {}",
                wheres(g, ""),
                ["ASC", "DESC"][g.below(2) as usize],
                ["FIRST", "LAST"][g.below(2) as usize],
                1 + g.below(20)
            )
        }
        3 => {
            let c = kinds[1 + g.below(kinds.len() as u64 - 1) as usize];
            format!(
                "SELECT {c}, count(*), count(t), sum(a), sum(big), sum(n), min(t), max(l),
                        min(day){}, min(at), min(n)
                 FROM $ WHERE {} GROUP BY {c} ORDER BY {c}",
                only("z", ", max(z)"),
                wheres(g, "")
            )
        }
        4 => format!(
            "SELECT count(*), sum(n), sum(big), min(t), max(t), min(r), max(d){}
             FROM $ WHERE {}",
            only("b", ", max(b::int)"),
            wheres(g, "")
        ),
        _ => {
            let c = ["a", "t", "l", "n", "day", "z", "big"][g.below(7) as usize];
            let c = if kinds.contains(&c) { c } else { "a" };
            format!(
                "SELECT x.id, y.id, y.t FROM $ x {} JOIN $ y ON x.{c} = y.{c} AND {}
                 WHERE x.id < 30 AND {} ORDER BY 1, 2 LIMIT 200",
                ["INNER", "LEFT"][g.below(2) as usize],
                condition(g, kinds, "y."),
                condition(g, kinds, "x.")
            )
        }
    }
}
