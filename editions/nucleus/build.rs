// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! On Windows (MSVC), `nucleus.exe` and `ncsql.exe` carry the logo's icon
//! (packaging/windows/nucleus.ico, scripts/installer-art.py) and their
//! version details (Explorer's Properties → Details): a resource file
//! written here, in the compiled .res format, handed to the linker —
//! no resource compiler, no dependency (PLAN.md §M28 D5).
//!
//! The format, from Microsoft's documentation ("Resource File Formats",
//! "VS_VERSIONINFO"): resources one after another, each a header (its
//! type and name as ordinals) and its data, aligned to 4 bytes; the icon
//! as one RT_ICON per image and an RT_GROUP_ICON listing them, the
//! version as an RT_VERSION tree of (length, value length, type, key,
//! value, children) nodes.

use std::{env, fs, path::PathBuf};

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const LANG_EN_US: u16 = 0x0409;
const CODEPAGE_UNICODE: u16 = 1200;

fn main() {
    let ico = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("../../packaging/windows/nucleus.ico");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", ico.display());
    let windows = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    if !windows || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let mut res = Vec::new();
    resource(&mut res, 0, 0, 0, &[]); // the file's first, empty entry
    icons(
        &mut res,
        &fs::read(&ico).expect("packaging/windows/nucleus.ico"),
    );
    resource(&mut res, RT_VERSION, 1, LANG_EN_US, &version());
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("nucleus.res");
    fs::write(&out, res).unwrap();
    // link.exe takes a .res among its inputs.
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

fn pad4(b: &mut Vec<u8>) {
    while !b.len().is_multiple_of(4) {
        b.push(0);
    }
}

fn u16le(b: &mut Vec<u8>, v: u16) {
    b.extend_from_slice(&v.to_le_bytes());
}

fn u32le(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}

/// One resource: its header (type and name as ordinals), its data.
fn resource(res: &mut Vec<u8>, kind: u16, name: u16, lang: u16, data: &[u8]) {
    u32le(res, data.len() as u32);
    u32le(res, 32); // the header's size
    for ordinal in [kind, name] {
        u16le(res, 0xFFFF);
        u16le(res, ordinal);
    }
    u32le(res, 0); // data version
    // Moveable, pure, discardable: as resource compilers set them.
    u16le(
        res,
        match kind {
            0 => 0,
            RT_ICON => 0x1010,
            RT_VERSION => 0x0030,
            _ => 0x1030,
        },
    );
    u16le(res, lang);
    u32le(res, 0); // version
    u32le(res, 0); // characteristics
    res.extend_from_slice(data);
    pad4(res);
}

/// The .ico's images, one RT_ICON each (1, 2, …), and the group naming
/// them: the .ico's directory with each image's offset replaced by its id.
fn icons(res: &mut Vec<u8>, ico: &[u8]) {
    let word = |at: usize| u16::from_le_bytes([ico[at], ico[at + 1]]);
    let dword = |at: usize| u32::from_le_bytes([ico[at], ico[at + 1], ico[at + 2], ico[at + 3]]);
    assert!(word(0) == 0 && word(2) == 1, "nucleus.ico is not an icon");
    let count = word(4);
    let mut group = Vec::new();
    u16le(&mut group, 0);
    u16le(&mut group, 1);
    u16le(&mut group, count);
    for i in 0..count as usize {
        let entry = 6 + 16 * i;
        let (size, offset) = (dword(entry + 8) as usize, dword(entry + 12) as usize);
        let id = i as u16 + 1;
        resource(res, RT_ICON, id, LANG_EN_US, &ico[offset..offset + size]);
        group.extend_from_slice(&ico[entry..entry + 4]); // size, colours
        u16le(&mut group, word(entry + 4).max(1)); // planes (0 in some .ico writers)
        group.extend_from_slice(&ico[entry + 6..entry + 12]); // bits, bytes
        u16le(&mut group, id);
    }
    resource(res, RT_GROUP_ICON, 1, LANG_EN_US, &group);
}

/// A version node: length, value length (in characters for text), type
/// (1 text, 0 binary), key, value, children; each part on 4 bytes.
fn node(key: &str, value: Value, children: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![0, 0];
    let (bytes, length, text) = match value {
        Value::None => (Vec::new(), 0, true),
        Value::Text(t) => {
            let w = utf16z(t);
            let n = (w.len() / 2) as u16;
            (w, n, true)
        }
        Value::Binary(v) => {
            let n = v.len() as u16;
            (v, n, false)
        }
    };
    u16le(&mut b, length);
    u16le(&mut b, text as u16);
    b.extend_from_slice(&utf16z(key));
    pad4(&mut b);
    b.extend_from_slice(&bytes);
    for c in children {
        pad4(&mut b);
        b.extend_from_slice(c);
    }
    let n = b.len() as u16;
    b[..2].copy_from_slice(&n.to_le_bytes());
    b
}

enum Value<'a> {
    None,
    Text(&'a str),
    Binary(Vec<u8>),
}

fn utf16z(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// VS_VERSIONINFO: the fixed part (the version as numbers: 0.2.1 → 0.2.1.0)
/// and the text Explorer shows.
fn version() -> Vec<u8> {
    let text = env::var("CARGO_PKG_VERSION").unwrap();
    let mut n = [0u16; 4];
    for (slot, part) in n.iter_mut().zip(text.split(['.', '-', '+']).take(3)) {
        *slot = part.parse().unwrap_or(0);
    }
    let (ms, ls) = (
        (n[0] as u32) << 16 | n[1] as u32,
        (n[2] as u32) << 16 | n[3] as u32,
    );
    #[rustfmt::skip]
    let fixed: Vec<u8> = [
        0xFEEF_04BD, 0x0001_0000, // signature, the structure's version
        ms, ls, ms, ls,           // the file's version, the product's
        0x3F, 0,                  // the flags' mask, the flags
        0x0004_0004, 1, 0,        // VOS_NT_WINDOWS32, VFT_APP, no subtype
        0, 0,                     // no date
    ]
    .iter()
    .flat_map(|v: &u32| v.to_le_bytes())
    .collect();
    let strings = [
        ("CompanyName", "Nucleus"),
        (
            "FileDescription",
            "Nucleus: the database server, its shell and tools",
        ),
        ("FileVersion", text.as_str()),
        ("ProductName", "Nucleus"),
        ("ProductVersion", text.as_str()),
        ("LegalCopyright", "© 2026 Dávid Sárosi. AGPL-3.0-only"),
    ]
    .map(|(k, v)| node(k, Value::Text(v), &[]));
    let table = node(
        &format!("{LANG_EN_US:04X}{CODEPAGE_UNICODE:04X}"),
        Value::None,
        &strings,
    );
    let string_info = node("StringFileInfo", Value::None, &[table]);
    let mut translation = Vec::new();
    u16le(&mut translation, LANG_EN_US);
    u16le(&mut translation, CODEPAGE_UNICODE);
    let var = node("Translation", Value::Binary(translation), &[]);
    let var_info = node("VarFileInfo", Value::None, &[var]);
    node(
        "VS_VERSION_INFO",
        Value::Binary(fixed),
        &[string_info, var_info],
    )
}
