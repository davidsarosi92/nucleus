// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The log to a file (PLAN.md §M14.35): lines with their times, moved
//! aside past the size given.

use std::time::Duration;

#[test]
fn times_are_utc() {
    assert_eq!(
        nucleus_platform::utc(Duration::ZERO),
        "1970-01-01T00:00:00.000Z"
    );
    // 2026-12-12 18:04:05.123 UTC.
    assert_eq!(
        nucleus_platform::utc(Duration::from_millis(1_797_098_645_123)),
        "2026-12-12T18:04:05.123Z"
    );
    // A leap day.
    assert_eq!(
        nucleus_platform::utc(Duration::from_secs(951_782_400)),
        "2000-02-29T00:00:00.000Z"
    );
}

#[test]
#[cfg_attr(target_os = "wasi", ignore = "no clock for the log's times")]
fn lines_go_to_the_file_and_it_is_moved_aside_when_full() {
    let dir = std::env::temp_dir().join(format!("nucleus-log-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("nucleus.log");
    nucleus_platform::log_to_file_rotating(&path, 200).unwrap();
    assert!(nucleus_platform::log_to_file(&path).is_err(), "named once");
    nucleus_platform::log!("first line {}", 1);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.ends_with(" first line 1\n"), "{text}");
    assert!(
        text.starts_with("20") && text.as_bytes()[10] == b'T',
        "{text}"
    );
    for i in 0..10 {
        nucleus_platform::log!("a longer line to fill the file, number {i}");
    }
    let now = std::fs::read_to_string(&path).unwrap();
    let old = std::fs::read_to_string(dir.join("nucleus.log.1")).unwrap();
    assert!(
        now.len() <= 200 && old.len() <= 200,
        "{} {}",
        now.len(),
        old.len()
    );
    assert!(now.ends_with("number 9\n"), "{now}");
    std::fs::remove_dir_all(&dir).unwrap();
}
