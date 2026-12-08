// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! gRPC server reflection (`grpc.reflection.v1`, and `v1alpha` with the
//! same messages; PLAN.md §M16.6b P2): what `grpcurl` and Postman ask —
//! the services, and the file that defines a symbol or has a name, as
//! `FileDescriptorProto`s.  No extensions are defined.

use crate::describe::File;
use crate::proto::{self, Field, Writer};

/// The answer (`ServerReflectionResponse`) to one request
/// (`ServerReflectionRequest`), of `files`.
pub fn answer(files: &[File], request: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut host: &[u8] = b"";
    let mut ask = None;
    for (n, f) in proto::fields(request)? {
        match (n, f) {
            (1, Field::Bytes(h)) => host = h,
            (3..=7, Field::Bytes(v)) => ask = Some((n, v)),
            (1 | 3..=7, _) => return Err("a reflection request's field of another type"),
            _ => {}
        }
    }
    let mut w = Writer::default();
    w.bytes(1, host);
    w.bytes(2, request);
    let text = |v: &[u8]| String::from_utf8_lossy(v).into_owned();
    match ask {
        // file_by_filename
        Some((3, name)) => match files.iter().find(|f| f.name.as_bytes() == name) {
            Some(f) => descriptor(&mut w, f),
            None => error(&mut w, format!("no file {} here", text(name))),
        },
        // file_containing_symbol
        Some((4, symbol)) => match files.iter().find(|f| f.defines(&text(symbol))) {
            Some(f) => descriptor(&mut w, f),
            None => error(&mut w, format!("no symbol {} here", text(symbol))),
        },
        // file_containing_extension
        Some((5, _)) => error(&mut w, "no extensions here".into()),
        // all_extension_numbers_of_type: none, of a message defined here.
        Some((6, ty)) => {
            let name = text(ty);
            if files.iter().any(|f| f.defines(&name)) {
                let mut e = Writer::default();
                e.bytes(1, ty);
                w.bytes(5, &e.0);
            } else {
                error(&mut w, format!("no type {name} here"));
            }
        }
        // list_services
        Some((7, _)) => {
            let mut list = Writer::default();
            for f in files {
                for s in &f.services {
                    let mut one = Writer::default();
                    one.bytes(1, format!("{}.{}", f.package, s.name).as_bytes());
                    list.bytes(1, &one.0);
                }
            }
            w.bytes(6, &list.0);
        }
        _ => return Err("a reflection request asking nothing"),
    }
    Ok(w.0)
}

/// `file_descriptor_response`: the file (it imports none).
fn descriptor(w: &mut Writer, f: &File) {
    let mut r = Writer::default();
    r.bytes(1, &f.descriptor());
    w.bytes(4, &r.0);
}

/// `error_response`: `NOT_FOUND` and why.
fn error(w: &mut Writer, why: String) {
    let mut e = Writer::default();
    e.int(1, 5);
    e.bytes(2, why.as_bytes());
    w.bytes(7, &e.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::describe::nucleus_v1;

    fn ask(n: u32, v: &str) -> Vec<u8> {
        let mut w = Writer::default();
        w.bytes(1, b"h");
        w.bytes(n, v.as_bytes());
        w.0
    }

    #[test]
    fn answers() {
        let files = [nucleus_v1()];
        let parts = |b: &[u8]| -> Vec<(u32, Vec<u8>)> {
            proto::fields(b)
                .unwrap()
                .into_iter()
                .map(|(n, f)| match f {
                    Field::Bytes(v) => (n, v.to_vec()),
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        // The services.
        let a = parts(&answer(&files, &ask(7, "")).unwrap());
        assert_eq!(a[0], (1, b"h".to_vec()));
        assert_eq!(a[1], (2, ask(7, "")));
        let mut list = Writer::default();
        let mut one = Writer::default();
        one.bytes(1, b"nucleus.v1.Nucleus");
        list.bytes(1, &one.0);
        assert_eq!(a[2], (6, list.0));
        // A symbol's file, a file by name: the descriptor.
        let mut d = Writer::default();
        d.bytes(1, &nucleus_v1().descriptor());
        for q in [
            ask(4, "nucleus.v1.Nucleus"),
            ask(4, "nucleus.v1.Nucleus.Query"),
            ask(4, "nucleus.v1.Change"),
            ask(3, "nucleus/v1/nucleus.proto"),
        ] {
            assert_eq!(parts(&answer(&files, &q).unwrap())[2], (4, d.0.clone()));
        }
        // Not here: NOT_FOUND.
        for q in [
            ask(4, "nucleus.v1.Nope"),
            ask(3, "nope.proto"),
            ask(5, "x"),
            ask(6, "nucleus.v1.Nope"),
        ] {
            let a = answer(&files, &q).unwrap();
            let (n, e) = parts(&a)[2].clone();
            assert_eq!(n, 7);
            assert_eq!(proto::fields(&e).unwrap()[0], (1, Field::Varint(5)));
        }
        // A message's extension numbers: none.
        let mut e = Writer::default();
        e.bytes(1, b"nucleus.v1.Value");
        assert_eq!(
            parts(&answer(&files, &ask(6, "nucleus.v1.Value")).unwrap())[2],
            (5, e.0)
        );
        // Asking nothing, or a field of another wire type: refused.
        assert!(answer(&files, &[0x0a, 0x00]).is_err());
        assert!(answer(&files, &[0x18, 0x01]).is_err());
    }
}
