// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The guide to functions, procedures and triggers (docs/procedures.md,
//! PLAN.md §M30 A8 F5) run as it stands, in one session: a `sql` block
//! runs, one marked `fails <code>` ends with that error, and a `text`
//! block is what the last statement before it returned.

use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options};
use nucleus_sql::{Output, Session, Value};

#[test]
fn the_guide_to_procedures() {
    let kv: Arc<dyn Kv> = Arc::new(Database::open_in_memory(Options::in_memory()).unwrap());
    let mut s = Session::new(kv);
    let text = include_str!("../../../docs/procedures.md").replace("\r\n", "\n");
    let mut shown: Option<String> = None;
    let (mut ran, mut compared) = (0, 0);
    // Every second piece is a block, its first line its kind.
    let pieces: Vec<&str> = text.split("```").collect();
    assert_eq!(pieces.len() % 2, 1, "a block without an end");
    for block in pieces.iter().skip(1).step_by(2) {
        let (kind, body) = block.split_once('\n').unwrap();
        match kind.split_once(' ').unwrap_or((kind, "")) {
            ("sql", "") => {
                let out = s.execute(body).unwrap_or_else(|e| panic!("{e:?}\n{body}"));
                shown = out.last().and_then(table);
                ran += 1;
            }
            ("sql", how) => {
                let code = how.strip_prefix("fails ").expect("`fails` and a code");
                let e = match s.execute(body) {
                    Ok(_) => panic!("ran, instead of {code}:\n{body}"),
                    Err(e) => e,
                };
                assert_eq!(e.code, code, "{e:?}\n{body}");
                shown = None;
                ran += 1;
            }
            ("text", _) => {
                let got = shown.take().expect("rows before a `text` block");
                assert_eq!(got, body.trim_end(), "what the guide shows");
                compared += 1;
            }
            (other, _) => panic!("a block of `{other}`"),
        }
    }
    assert!(ran > 25 && compared > 12, "{ran} ran, {compared} compared");
}

/// The rows, their columns' names first.
fn table(out: &Output) -> Option<String> {
    let Output::Rows { columns, rows } = out else {
        return None;
    };
    let mut lines = vec![columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>()];
    lines.extend(
        rows.iter()
            .map(|r| r.iter().map(Value::render).collect::<Vec<_>>()),
    );
    let lines: Vec<String> = lines.iter().map(|l| l.join(" | ")).collect();
    Some(lines.join("\n"))
}
