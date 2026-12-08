// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Descriptors as `protoc` writes them (PLAN.md §M16.6b P2): the model's
//! `FileDescriptorProto` is byte for byte `protoc`'s for the same
//! `.proto` — checked where `protoc` is installed (CI's machines go
//! without; `nucleus_v1` is checked against the shipped text there).

use std::process::Command;

use nucleus_grpc::describe::{self, File};
use nucleus_grpc::proto::{self, Field};
use nucleus_grpc::tables;

/// `protoc`'s descriptor of `file`'s text, if `protoc` runs here.
fn protoc(file: &File) -> Option<Vec<u8>> {
    let dir = std::env::temp_dir().join(format!(
        "nucleus-protoc-{}-{}",
        std::process::id(),
        file.package
    ));
    let path = dir.join(&file.name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, file.text()).unwrap();
    let out = Command::new("protoc")
        .arg(format!("-I{}", dir.display()))
        .arg("--descriptor_set_out=/dev/stdout")
        .arg(&file.name)
        .output();
    let _ = std::fs::remove_dir_all(&dir);
    let out = out.ok()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // A FileDescriptorSet: its one file.
    match proto::fields(&out.stdout).unwrap().as_slice() {
        [(1, Field::Bytes(f))] => Some(f.to_vec()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn descriptors_are_protoc_s() {
    let Some(theirs) = protoc(&describe::nucleus_v1()) else {
        eprintln!("protoc is not installed: not compared");
        return;
    };
    assert_eq!(describe::nucleus_v1().descriptor(), theirs);
}

#[test]
fn a_table_s_descriptor_is_protoc_s() {
    // Optional fields (each a oneof of its own), a dropped column's number
    // unused, a key of two columns, a table without one.
    let file = tables::file(&tables::build(
        vec!["order lines".into(), "logs".into()],
        &[
            ("order lines".into(), "order".into()),
            ("order lines".into(), "line".into()),
        ],
        vec![
            ("order lines".into(), "order".into(), "bigint".into(), 1),
            ("order lines".into(), "line".into(), "integer".into(), 2),
            (
                "order lines".into(),
                "price".into(),
                "numeric(10,2)".into(),
                4,
            ),
            ("order lines".into(), "ok".into(), "boolean".into(), 5),
            ("order lines".into(), "w".into(), "real".into(), 6),
            (
                "order lines".into(),
                "x".into(),
                "double precision".into(),
                7,
            ),
            ("order lines".into(), "b".into(), "bytea".into(), 8),
            ("logs".into(), "msg".into(), "text".into(), 1),
        ],
    ));
    let Some(theirs) = protoc(&file) else {
        eprintln!("protoc is not installed: not compared");
        return;
    };
    assert_eq!(file.descriptor(), theirs);
}
