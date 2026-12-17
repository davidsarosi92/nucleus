// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Unit tests of the reader's parts that need the whole module.

use super::*;

fn leaf(physical: Physical, conv: Conv) -> Leaf {
    Leaf {
        physical,
        max_def: 1,
        max_rep: 0,
        conv,
        order: SortOrder::Signed,
        path: vec!["x".into()],
    }
}

fn bytes(p: Probe) -> Option<Vec<u8>> {
    match p {
        Probe::Bytes(b) => Some(b),
        Probe::Absent => Some(Vec::new()),
        Probe::Unknown => None,
    }
}

#[test]
fn bloom_probes_are_plain_encodings() {
    let l = leaf(Physical::Int32, Conv::Int(32));
    assert_eq!(
        bytes(probe(&l, &Value::Int(-2))),
        Some((-2i32).to_le_bytes().to_vec())
    );
    assert_eq!(bytes(probe(&l, &Value::Int(1 << 40))), Some(Vec::new()));
    assert_eq!(bytes(probe(&l, &Value::Text("1".into()))), None);
    let l = leaf(Physical::Int32, Conv::Date);
    assert_eq!(
        bytes(probe(&l, &Value::Date(0))),
        Some(10_957i32.to_le_bytes().to_vec())
    );
    let l = leaf(
        Physical::Int64,
        Conv::Timestamp {
            unit: Unit::Millis,
            utc: true,
        },
    );
    assert_eq!(
        bytes(probe(&l, &Value::TimestampTz(1000))),
        Some((UNIX_TO_2000_MICROS / 1000 + 1).to_le_bytes().to_vec())
    );
    assert_eq!(bytes(probe(&l, &Value::TimestampTz(1))), Some(Vec::new()));
    assert_eq!(bytes(probe(&l, &Value::Timestamp(1000))), None);
    let l = leaf(
        Physical::FixedLenByteArray(4),
        Conv::Decimal {
            scale: 2,
            precision: 7,
        },
    );
    let d = Value::Numeric(Decimal::new(-15, 1).unwrap()); // -1.5 → -150
    assert_eq!(bytes(probe(&l, &d)), Some((-150i32).to_be_bytes().to_vec()));
    let d = Value::Numeric(Decimal::new(-1501, 3).unwrap()); // -1.501: not at scale 2
    assert_eq!(bytes(probe(&l, &d)), Some(Vec::new()));
    let l = leaf(Physical::FixedLenByteArray(16), Conv::Uuid);
    let u = Value::Text("00010203-0405-0607-0809-0a0b0c0d0e0f".into());
    assert_eq!(bytes(probe(&l, &u)), Some((0u8..16).collect()));
}
