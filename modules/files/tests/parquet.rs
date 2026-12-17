// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Conformance of the Parquet reader on Apache's parquet-testing files
//! (tests/data/parquet-testing, README there): every file's values
//! against what pyarrow reads from it (tests/data/expected, written by
//! tests/gen_expected.py), the documented values of the files that
//! document theirs, and the statistics, page index and Bloom filters.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use nucleus_files::parquet::{ColumnStats, ParquetFile};
use nucleus_files::{ByteSource, Error, FileSource, MemSource};
use nucleus_sql::ext::{DataType, Value};

fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn open_in(dir: &str, name: &str) -> ParquetFile {
    let src = FileSource::open(data(&format!("{dir}/{name}"))).unwrap();
    ParquetFile::open(Arc::new(src)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn open(name: &str) -> ParquetFile {
    open_in("parquet-testing", name)
}

fn generated(name: &str) -> ParquetFile {
    open_in("generated", name)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The canonical form tests/gen_expected.py writes.
fn canon(v: &Value) -> String {
    match v {
        Value::Null => "N".into(),
        Value::Bool(b) => if *b { "t" } else { "f" }.into(),
        Value::Int(i) => i.to_string(),
        Value::Real(f) => format!("r{:08x}", f.to_bits()),
        Value::Float(f) => format!("d{:016x}", f.to_bits()),
        Value::Text(s) => format!("s{}", hex(s.as_bytes())),
        Value::Bytea(b) => format!("b{}", hex(b)),
        Value::Numeric(d) => format!("n{d}"),
        Value::Date(d) => format!("D{d}"),
        Value::Time(t) => format!("T{t}"),
        Value::Timestamp(t) => format!("P{t}"),
        Value::TimestampTz(t) => format!("Z{t}"),
        Value::Array(a) => format!("[{}]", a.iter().map(canon).collect::<Vec<_>>().join(",")),
        v => format!("?{v:?}"),
    }
}

/// Columns whose reading differs from pyarrow's on purpose: a map
/// without values pyarrow reads as a list of its keys; nucleus, as the
/// specification allows, as a map of NULLs (JSON).
const DIFFERENT: &[(&str, &str)] = &[("map_no_value", "my_map_no_v")];

#[test]
fn every_file_reads_as_pyarrow_reads_it() {
    let mut failures = Vec::new();
    let mut checked = 0usize;
    let mut files = 0;
    let mut names: Vec<_> = ["parquet-testing", "generated"]
        .iter()
        .flat_map(|d| {
            std::fs::read_dir(data(&format!("expected/{d}")))
                .unwrap()
                .map(move |e| (*d, e.unwrap().path()))
        })
        .collect();
    names.sort();
    for (dir, path) in names {
        let stem = path.file_stem().unwrap().to_str().unwrap().to_owned();
        let text = std::fs::read_to_string(&path).unwrap();
        let f = open_in(dir, &format!("{stem}.parquet"));
        files += 1;
        let mut lines = text.lines();
        let header: Vec<&str> = lines.next().unwrap().split('\t').collect();
        let names: Vec<String> = f
            .columns()
            .iter()
            .map(|c| c.name.replace('\t', " "))
            .collect();
        if header != names {
            failures.push(format!("{stem}: columns {names:?}, pyarrow {header:?}"));
            continue;
        }
        let mut rg = 0usize;
        let mut got: Vec<Vec<Value>> = Vec::new();
        let mut row = 0;
        for line in lines {
            if let Some(rest) = line.strip_prefix("# row group ") {
                let (g, n) = rest.split_once(": ").unwrap();
                rg = g.parse().unwrap();
                let n: u64 = n.parse().unwrap();
                if f.row_groups()[rg].num_rows != n {
                    failures.push(format!(
                        "{stem}: row group {rg} has {} rows, pyarrow {n}",
                        f.row_groups()[rg].num_rows
                    ));
                }
                let all: Vec<usize> = (0..f.columns().len()).collect();
                got = match f.read(rg, &all) {
                    Ok(g) => g,
                    Err(e) => {
                        failures.push(format!("{stem}: row group {rg}: {e}"));
                        Vec::new()
                    }
                };
                row = 0;
                continue;
            }
            if got.is_empty() {
                continue;
            }
            for (c, want) in line.split('\t').enumerate() {
                if want == "SKIP" || DIFFERENT.contains(&(stem.as_str(), header[c])) {
                    continue;
                }
                let have = got[c].get(row).map_or("<missing>".into(), canon);
                checked += 1;
                if have != want {
                    failures.push(format!(
                        "{stem}.{} row {row} (group {rg}): {have} != pyarrow {want}",
                        header[c]
                    ));
                }
            }
            row += 1;
        }
    }
    assert!(files >= 50, "{files} files");
    if !failures.is_empty() {
        let n = failures.len();
        failures.truncate(60);
        panic!(
            "{n} differences ({checked} values checked):\n{}",
            failures.join("\n")
        );
    }
    eprintln!("{checked} values of {files} files as pyarrow reads them");
}

/// A CSV line's fields (quoted or not; an unquoted empty field is None).
/// Every file's row groups read as columns ([`ParquetFile::read_columns`],
/// the typed decoding) give the values read as values do — or fail where
/// they fail.
#[test]
fn columns_read_as_values_are() {
    let mut checked = 0usize;
    let mut typed = 0usize;
    let mut failures = Vec::new();
    for dir in ["parquet-testing", "generated"] {
        let mut names: Vec<_> = std::fs::read_dir(data(dir))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "parquet"))
            .collect();
        names.sort();
        for path in names {
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            let Ok(src) = FileSource::open(&path) else {
                continue;
            };
            let Ok(f) = ParquetFile::open(Arc::new(src)) else {
                continue;
            };
            let all: Vec<usize> = (0..f.columns().len()).collect();
            for rg in 0..f.row_groups().len() {
                for &c in &all {
                    let values = f.read(rg, &[c]);
                    let columns = f.read_columns(rg, &[c]);
                    match (values, columns) {
                        (Ok(mut v), Ok(mut cols)) => {
                            let (v, col) = (v.pop().unwrap(), cols.pop().unwrap());
                            if !matches!(col, nucleus_sql::ext::Vector::Values(_)) {
                                typed += 1;
                            }
                            for (i, want) in v.iter().enumerate() {
                                checked += 1;
                                let have = col.value(i);
                                if canon(&have) != canon(want) {
                                    failures.push(format!(
                                        "{name} group {rg} column {c} row {i}: {} != {}",
                                        canon(&have),
                                        canon(want)
                                    ));
                                }
                            }
                        }
                        (Err(_), Err(_)) => {}
                        (a, b) => failures.push(format!(
                            "{name} group {rg} column {c}: as values {:?}, as columns {:?}",
                            a.map(|_| ()),
                            b.map(|_| ())
                        )),
                    }
                }
            }
        }
    }
    if !failures.is_empty() {
        let n = failures.len();
        failures.truncate(40);
        panic!("{n} differences:\n{}", failures.join("\n"));
    }
    assert!(typed > 50, "{typed} columns typed");
    eprintln!("{checked} values in {typed} typed columns read as values are");
}

fn csv_fields(line: &str) -> Vec<Option<String>> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    loop {
        if chars.peek() == Some(&'"') {
            chars.next();
            let mut s = String::new();
            while let Some(c) = chars.next() {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        s.push('"');
                    } else {
                        break;
                    }
                } else {
                    s.push(c);
                }
            }
            out.push(Some(s));
            if chars.next().is_none() {
                return out;
            }
        } else {
            let mut s = String::new();
            let mut ended = true;
            for c in chars.by_ref() {
                if c == ',' {
                    ended = false;
                    break;
                }
                s.push(c);
            }
            out.push(if s.is_empty() { None } else { Some(s) });
            if ended {
                return out;
            }
        }
    }
}

#[test]
fn delta_encoded_files_give_their_documented_values() {
    for name in [
        "delta_binary_packed",
        "delta_byte_array",
        "delta_encoding_optional_column",
        "delta_encoding_required_column",
    ] {
        let f = open(&format!("{name}.parquet"));
        let csv =
            std::fs::read_to_string(data(&format!("parquet-testing/{name}_expect.csv"))).unwrap();
        let mut lines = csv.lines();
        let header = csv_fields(lines.next().unwrap());
        assert_eq!(header.len(), f.columns().len(), "{name}");
        let all: Vec<usize> = (0..f.columns().len()).collect();
        let mut cols: Vec<Vec<Value>> = vec![Vec::new(); all.len()];
        for g in 0..f.row_groups().len() {
            for (c, v) in f.read(g, &all).unwrap().into_iter().enumerate() {
                cols[c].extend(v);
            }
        }
        let mut rows = 0;
        for (r, line) in lines.enumerate() {
            for (c, want) in csv_fields(line).into_iter().enumerate() {
                let have = match &cols[c][r] {
                    Value::Null => None,
                    v => Some(v.render()),
                };
                assert_eq!(have, want, "{name} row {r} column {c}");
            }
            rows += 1;
        }
        assert_eq!(rows, cols[0].len(), "{name}");
    }
}

#[test]
fn alltypes_schema_and_values() {
    let f = open("alltypes_plain.parquet");
    let types: Vec<(String, DataType, bool)> = f
        .columns()
        .iter()
        .map(|c| (c.name.clone(), c.data_type, c.nullable))
        .collect();
    use DataType::*;
    let want = [
        ("id", Integer),
        ("bool_col", Bool),
        ("tinyint_col", Integer),
        ("smallint_col", Integer),
        ("int_col", Integer),
        ("bigint_col", BigInt),
        ("float_col", Real),
        ("double_col", Float),
        ("date_string_col", Bytea),
        ("string_col", Bytea),
        ("timestamp_col", Timestamp),
    ];
    assert_eq!(types.len(), want.len());
    for ((n, t, nullable), (wn, wt)) in types.iter().zip(want) {
        assert_eq!((n.as_str(), *t, *nullable), (wn, wt, true));
    }
    assert_eq!(f.num_rows(), 8);
    let v = f.read(0, &[0, 10]).unwrap();
    assert_eq!(v[0][0], Value::Int(4));
    // 2009-03-01 00:00:00 as microseconds since 2000-01-01.
    assert_eq!(v[1][0], Value::Timestamp(289_180_800_000_000));
    assert_eq!(v[1][0].render(), "2009-03-01 00:00:00");
    assert!(f.read(1, &[0]).is_err());
    assert!(f.read(0, &[11]).is_err());
}

#[test]
fn int96_from_spark_beyond_nanosecond_range() {
    // The file's README: microseconds since 1970.
    let f = open("int96_from_spark.parquet");
    assert_eq!(f.columns()[0].data_type, DataType::Timestamp);
    let want: [Option<i64>; 6] = [
        Some(1704141296123456),
        Some(1704070800000000),
        Some(253402225200000000),
        Some(1735599600000000),
        None,
        Some(9089380393200000000),
    ];
    let got = f.read(0, &[0]).unwrap().remove(0);
    let offset = 946_684_800_000_000i64;
    for (g, w) in got.iter().zip(want) {
        match w {
            Some(us) => assert_eq!(*g, Value::Timestamp(us - offset)),
            None => assert_eq!(*g, Value::Null),
        }
    }
}

#[test]
fn flba12_timestamps() {
    // The file's README: the same six instants in milli-, micro- and
    // nanoseconds, two of them past 64-bit nanoseconds.
    let f = open("flba12_timestamp.parquet");
    let secs: [i64; 6] = [0, 1, -1, 9_223_372_036, 253_402_300_799, -62_135_596_800];
    for c in 0..3 {
        assert_eq!(f.columns()[c].data_type, DataType::TimestampTz);
        let got = f.read(0, &[c]).unwrap().remove(0);
        for (g, s) in got.iter().zip(secs) {
            assert_eq!(
                *g,
                Value::TimestampTz(s * 1_000_000 - 946_684_800_000_000),
                "column {c}"
            );
        }
    }
    assert_eq!(
        f.read(0, &[2]).unwrap()[0][4].render(),
        "9999-12-31 23:59:59+00"
    );
}

#[test]
fn lists_of_primitives_are_arrays() {
    let f = open("datapage_v2.snappy.parquet");
    assert_eq!(
        f.columns()[4].data_type,
        DataType::Integer.array_of().unwrap()
    );
    let e = f.read(0, &[4]).unwrap().remove(0);
    let ints = |v: &[i64]| Value::Array(v.iter().map(|&i| Value::Int(i)).collect());
    assert_eq!(
        e,
        [
            ints(&[1, 2, 3]),
            Value::Null,
            Value::Null,
            ints(&[1, 2, 3]),
            ints(&[1, 2])
        ]
    );
    // Legacy 2-level and unannotated repeated primitives.
    let f = open("repeated_primitive_no_list.parquet");
    assert_eq!(
        f.columns()[0].data_type,
        DataType::Integer.array_of().unwrap()
    );
    assert!(!f.columns()[0].nullable);
    assert_eq!(f.read(0, &[0]).unwrap()[0][1], Value::Array(vec![]));
    let f = open("null_list.parquet");
    assert_eq!(f.read(0, &[0]).unwrap()[0][0], Value::Array(vec![]));
}

fn json_of(name: &str, column: usize) -> Vec<Value> {
    let f = open(name);
    assert_eq!(f.columns()[column].data_type, DataType::Text, "{name}");
    let mut out = Vec::new();
    for g in 0..f.row_groups().len() {
        out.extend(f.read(g, &[column]).unwrap().remove(0));
    }
    out
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn nested_columns_are_json() {
    assert_eq!(
        json_of("nested_lists.snappy.parquet", 0),
        [
            text(r#"[[["a","b"],["c"]],[null,["d"]]]"#),
            text(r#"[[["a","b"],["c","d"]],[null,["e"]]]"#),
            text(r#"[[["a","b"],["c","d"],["e"]],[null,["f"]]]"#),
        ]
    );
    assert_eq!(
        json_of("nested_maps.snappy.parquet", 0),
        [
            text(r#"{"a":{"1":true,"2":false}}"#),
            text(r#"{"b":{"1":true}}"#),
            text(r#"{"c":null}"#),
            text(r#"{"d":{}}"#),
            text(r#"{"e":{"1":true}}"#),
            text(r#"{"f":{"3":true,"4":false,"5":true}}"#),
        ]
    );
    assert_eq!(
        json_of("old_list_structure.parquet", 0),
        [text("[[1,2],[3,4]]")]
    );
    assert_eq!(
        json_of("map_no_value.parquet", 1),
        [
            text(r#"{"1":null,"2":null,"3":null}"#),
            text(r#"{"4":null,"5":null,"6":null}"#),
            text(r#"{"7":null,"8":null,"9":null}"#)
        ]
    );
    assert_eq!(
        json_of("nulls.snappy.parquet", 0),
        vec![text(r#"{"b_c_int":null}"#); 8]
    );
    let f = open("nonnullable.impala.parquet");
    let row = f.read(0, &(0..6).collect::<Vec<_>>()).unwrap();
    assert_eq!(row[0][0], Value::Int(8));
    assert_eq!(row[1][0], Value::Array(vec![Value::Int(-1)]));
    assert_eq!(row[2][0], text("[[-1,-2],[]]"));
    assert_eq!(row[3][0], text(r#"{"k1":-1}"#));
    assert_eq!(row[4][0], text(r#"[{},{"k1":1},{},{}]"#));
    assert_eq!(
        row[5][0],
        text(r#"{"a":-1,"B":[-1],"c":{"D":[[{"e":-1,"f":"nonnullable"}]]},"G":{}}"#)
    );
    let n = json_of("nullable.impala.parquet", 3);
    assert_eq!(n[0], text(r#"{"k1":1,"k2":100}"#));
    assert_eq!(n[1], text(r#"{"k1":2,"k2":null}"#));
    let n = json_of("nullable.impala.parquet", 2);
    assert_eq!(n[1], text("[[null,1,2,null],[3,null,4],[],null]"));
    assert_eq!(n[3], text("[]"));
    assert_eq!(n[4], Value::Null);
    let r = json_of("repeated_primitive_no_list.parquet", 2);
    assert_eq!(
        r[0],
        text(
            r#"{"Int32_list_in_group":[0,1,2,3],"String_list_in_group":["foo","zero","one","two"]}"#
        )
    );
}

#[test]
fn repeated_groups_without_annotation() {
    let f = open("repeated_no_annotation.parquet");
    let g = f.read(0, &[0, 1]).unwrap();
    assert_eq!(g[0].len(), 6);
    assert_eq!(g[1][0], Value::Null);
    assert_eq!(g[1][2], text(r#"{"phone":[]}"#));
    assert_eq!(
        g[1][3],
        text(r#"{"phone":[{"number":5555555555,"kind":null}]}"#)
    );
}

#[test]
fn unsupported_codecs_say_so() {
    let f = open("large_string_map.brotli.parquet");
    match f.read(0, &[0]) {
        Err(Error::Unsupported(m)) => assert!(m.contains("BROTLI"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn malformed_map_does_not_panic() {
    let f = open("incorrect_map_schema.parquet");
    for g in 0..f.row_groups().len() {
        let _ = f.read(g, &(0..f.columns().len()).collect::<Vec<_>>());
    }
}

#[test]
fn statistics_and_the_page_index() {
    // tests/data/parquet-testing/README.md: parquet-cli's view of the file.
    let f = open("int32_with_null_pages.parquet");
    let s: &ColumnStats = &f.row_groups()[0].columns[0];
    assert_eq!(s.null_count, Some(275));
    assert_eq!(s.min, Some(Value::Int(-2136906554)));
    assert_eq!(s.max, Some(Value::Int(2145722375)));
    assert!(s.has_page_index);
    let pages = f.page_index(0, 0).unwrap().unwrap();
    assert_eq!(pages.len(), 10);
    let nulls: Vec<_> = pages.iter().map(|p| p.null_count.unwrap()).collect();
    assert_eq!(nulls, [8, 55, 100, 52, 16, 12, 5, 7, 8, 12]);
    assert!(pages[2].all_null && pages[2].min.is_none());
    assert_eq!(pages[0].min, Some(Value::Int(-2135807632)));
    assert_eq!(pages[0].max, Some(Value::Int(2144701119)));
    assert_eq!(pages[9].first_row, 900);
    assert_eq!(pages[9].num_rows, 100);
    // Rows read through the index are the whole read's.
    let all = f.read(0, &[0]).unwrap().remove(0);
    for r in [0..1000, 150..350, 199..201, 0..0, 999..1000, 200..300] {
        let part = f.read_rows(0, &[0], r.clone()).unwrap().remove(0);
        assert_eq!(part, all[r.start as usize..r.end as usize], "{r:?}");
    }
    assert!(f.read_rows(0, &[0], 900..1001).is_err());
    // Pages that may hold values above 2 140 000 000.
    let ranges = f
        .pages_to_read(0, 0, |p| {
            p.max
                .as_ref()
                .is_some_and(|m| matches!(m, Value::Int(i) if *i > 2_140_000_000))
        })
        .unwrap();
    assert_eq!(ranges, [0..100, 400..500, 700..800]);
}

#[test]
fn float_statistics_and_nan() {
    let f = open("nan_in_stats.parquet");
    let s = &f.row_groups()[0].columns[0];
    assert!(s.may_contain_nan);
    assert!(!matches!(s.max, Some(Value::Float(x)) if x.is_nan()));
    let f = open("single_nan.parquet");
    let s = &f.row_groups()[0].columns[0];
    assert!(s.min.is_none() && s.max.is_none());
    // Decimals' bounds by value; strings' (unsigned order) only from
    // min_value / max_value.
    let f = open("int32_decimal.parquet");
    let s = &f.row_groups()[0].columns[0];
    if let (Some(min), Some(max)) = (&s.min, &s.max) {
        assert_eq!(
            (min.render(), max.render()),
            ("1.00".into(), "24.00".into())
        );
    }
    let f = open("sort_columns.parquet");
    assert_eq!(f.row_groups().len(), 2);
}

#[test]
fn bloom_filters() {
    let f = open("data_index_bloom_encoding_stats.parquet");
    assert!(f.row_groups()[0].columns[0].has_bloom_filter);
    let words = f.read(0, &[0]).unwrap().remove(0);
    for w in &words {
        assert_eq!(f.might_contain(0, 0, w).unwrap(), Some(true), "{w:?}");
    }
    let absent = [
        "nucleus",
        "zebra",
        "Parquet!",
        "",
        "xyzzy",
        "the quick brown fox jumps over the lazy dog, twice",
    ];
    let misses = absent
        .iter()
        .filter(|s| f.might_contain(0, 0, &text(s)).unwrap() == Some(false))
        .count();
    assert!(misses >= 4, "{misses}");
    // A value of another type cannot be asked about.
    assert_eq!(f.might_contain(0, 0, &Value::Int(1)).unwrap(), None);
    // No filter: None.
    assert_eq!(
        open("alltypes_plain.parquet")
            .might_contain(0, 0, &Value::Int(1))
            .unwrap(),
        None
    );

    // parquet-testing's filter of "hello", "parquet", "bloom", "filter".
    let raw = std::fs::read(data("parquet-testing/bloom_filter.xxhash.bin")).unwrap();
    let filter = bloom_of(&raw);
    for w in ["hello", "parquet", "bloom", "filter"] {
        assert!(filter.check(w.as_bytes()), "{w}");
    }
    let misses = ["world", "nucleus", "arrow", "rust"]
        .iter()
        .filter(|w| !filter.check(w.as_bytes()))
        .count();
    assert!(misses >= 3);
}

/// The bitset after a Bloom filter's Thrift header: the header is a
/// struct whose first field is the size; its end is found by trying the
/// sizes it may have.
fn bloom_of(raw: &[u8]) -> nucleus_files::parquet::BloomFilter {
    // numBytes is the first field (zigzag varint); the bitset is the last
    // numBytes bytes.
    let mut v = 0u64;
    let mut i = 1;
    loop {
        let b = raw[i];
        v |= u64::from(b & 0x7f) << (7 * (i - 1));
        i += 1;
        if b & 0x80 == 0 {
            break;
        }
    }
    let n = (v >> 1) as usize;
    nucleus_files::parquet::BloomFilter::new(&raw[raw.len() - n..]).unwrap()
}

#[test]
fn sources_and_footers() {
    let bytes = std::fs::read(data("parquet-testing/alltypes_plain.parquet")).unwrap();
    let f = ParquetFile::open(Arc::new(MemSource(bytes.clone()))).unwrap();
    assert_eq!(f.num_rows(), 8);
    assert!(f.created_by().is_some());
    // Not Parquet, truncated, or cut: errors, not panics.
    assert!(ParquetFile::open(Arc::new(MemSource(b"PAR1PAR1".to_vec()))).is_err());
    assert!(ParquetFile::open(Arc::new(MemSource(bytes[..bytes.len() - 1].to_vec()))).is_err());
    let mut bad = bytes.clone();
    let n = bad.len();
    bad[n - 8..n - 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(ParquetFile::open(Arc::new(MemSource(bad))).is_err());
    // A footer larger than the first read: one more read.
    struct Counting(MemSource, std::sync::atomic::AtomicUsize);
    impl ByteSource for Counting {
        fn len(&self) -> std::io::Result<u64> {
            self.0.len()
        }
        fn read_at(&self, o: u64, l: usize) -> std::io::Result<Vec<u8>> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.read_at(o, l)
        }
    }
    let c = Arc::new(Counting(MemSource(bytes), Default::default()));
    ParquetFile::open(c.clone()).unwrap();
    assert_eq!(c.1.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[test]
fn corrupted_files_are_errors_not_panics() {
    // Every byte of a small file flipped in turn: opening and reading
    // fail or succeed, never panic.
    for name in [
        "alltypes_plain.snappy.parquet",
        "datapage_v2.snappy.parquet",
        "nested_maps.snappy.parquet",
    ] {
        let bytes = std::fs::read(data(&format!("parquet-testing/{name}"))).unwrap();
        for i in 0..bytes.len() {
            for flip in [0x01u8, 0x80, 0xff] {
                let mut b = bytes.clone();
                b[i] ^= flip;
                if let Ok(f) = ParquetFile::open(Arc::new(MemSource(b))) {
                    let all: Vec<usize> = (0..f.columns().len()).collect();
                    for g in 0..f.row_groups().len() {
                        let _ = f.read(g, &all);
                    }
                }
            }
        }
    }
}

fn all_rows(f: &ParquetFile) -> Vec<Vec<Value>> {
    let all: Vec<usize> = (0..f.columns().len()).collect();
    let mut cols = vec![Vec::new(); all.len()];
    for g in 0..f.row_groups().len() {
        for (c, v) in f.read(g, &all).unwrap().into_iter().enumerate() {
            cols[c].extend(v);
        }
    }
    cols
}

fn col(f: &ParquetFile, name: &str) -> usize {
    f.columns().iter().position(|c| c.name == name).unwrap()
}

#[test]
fn generated_types_and_json() {
    let f = generated("types_v1_snappy.parquet");
    use DataType::*;
    for (name, t) in [
        ("b", Bool),
        ("i8", SmallInt),
        ("i16", SmallInt),
        ("i32", Integer),
        ("i64", BigInt),
        ("u8", SmallInt),
        ("u16", Integer),
        ("u32", BigInt),
        ("u64", Numeric),
        ("f16", Real),
        ("f32", Real),
        ("f64", Float),
        ("s", Text),
        ("bin", Bytea),
        ("fsb", Bytea),
        ("d", Date),
        ("t_ms", Time),
        ("t_us", Time),
        ("t_ns", Time),
        ("ts_ms", TimestampTz),
        ("ts_us", Timestamp),
        ("ts_ns", TimestampTz),
        ("dec9", Numeric),
        ("dec38", Numeric),
        ("dec50", Text),
        ("uuid", Text),
        ("js", Text),
        ("dict", Text),
        ("ll", Text),
        ("st", Text),
        ("m", Text),
    ] {
        assert_eq!(f.columns()[col(&f, name)].data_type, t, "{name}");
    }
    assert_eq!(
        f.columns()[col(&f, "l_i")].data_type,
        Integer.array_of().unwrap()
    );
    assert_eq!(
        f.columns()[col(&f, "l_s")].data_type,
        Text.array_of().unwrap()
    );
    let cols = all_rows(&f);
    let st = &cols[col(&f, "st")];
    assert_eq!(st[0], text(r#"{"a":0,"b":[],"c":{"x":1.5}}"#));
    assert_eq!(st[2], text(r#"{"a":2,"b":["2","2"],"c":{"x":1.5}}"#));
    assert_eq!(st[3], Value::Null);
    assert_eq!(st[5], text(r#"{"a":5,"b":["5","5"],"c":{"x":null}}"#));
    let m = &cols[col(&f, "m")];
    assert_eq!(m[0], text("{}"));
    assert_eq!(m[2], text(r#"{"k0":null,"k1":1}"#));
    assert_eq!(m[3], Value::Null);
    let ll = &cols[col(&f, "ll")];
    assert_eq!(ll[0], text("[]"));
    assert_eq!(ll[2], text("[[2,0],[2,1]]"));
}

#[test]
fn every_encoding_and_codec_reads_alike() {
    let base = all_rows(&generated("types_v1_snappy.parquet"));
    for name in [
        "types_v2_zstd_delta.parquet",
        "types_v2_gzip_split.parquet",
        "types_lz4_pages.parquet",
        "types_v2_pages.parquet",
        "bloom.parquet",
    ] {
        let other = all_rows(&generated(name));
        assert_eq!(other.len(), base.len());
        for (c, (a, b)) in base.iter().zip(&other).enumerate() {
            // NaN is not equal to itself: compare the canonical forms.
            let a: Vec<String> = a.iter().map(canon).collect();
            let b: Vec<String> = b.iter().map(canon).collect();
            assert_eq!(a, b, "{name} column {c}");
        }
    }
}

#[test]
fn rows_through_the_page_index_nested_columns_too() {
    for name in ["types_lz4_pages.parquet", "types_v2_pages.parquet"] {
        let f = generated(name);
        let all: Vec<usize> = (0..f.columns().len()).collect();
        for g in 0..f.row_groups().len() {
            assert!(f.row_groups()[g].columns.iter().all(|c| c.has_page_index));
            let whole = f.read(g, &all).unwrap();
            let n = f.row_groups()[g].num_rows;
            for start in 0..n {
                for end in [start + 1, (start + 6).min(n), (start + 13).min(n), n] {
                    if end <= start {
                        continue;
                    }
                    let part = f.read_rows(g, &all, start..end).unwrap();
                    for (c, (p, w)) in part.iter().zip(&whole).enumerate() {
                        let p: Vec<String> = p.iter().map(canon).collect();
                        let w: Vec<String> =
                            w[start as usize..end as usize].iter().map(canon).collect();
                        assert_eq!(p, w, "{name} group {g} rows {start}..{end} column {c}");
                    }
                }
            }
            let pages = f.page_index(g, col(&f, "i32")).unwrap().unwrap();
            assert_eq!(pages.iter().map(|p| p.num_rows).sum::<u64>(), n);
        }
    }
}

#[test]
fn generated_bloom_filters_find_every_value() {
    let f = generated("bloom.parquet");
    let mut asked = 0;
    for g in 0..f.row_groups().len() {
        for c in 0..f.columns().len() {
            if !f.row_groups()[g].columns[c].has_bloom_filter {
                continue;
            }
            for v in f.read(g, &[c]).unwrap().remove(0) {
                if v == Value::Null {
                    continue;
                }
                // Never "certainly not"; "maybe" but for nanosecond
                // columns (their values floored to microseconds).
                let r = f.might_contain(g, c, &v).unwrap();
                let name = &f.columns()[c].name;
                let want = if name.ends_with("_ns") {
                    None
                } else {
                    Some(true)
                };
                assert_eq!(r, want, "{name} {v:?}");
                asked += 1;
            }
        }
    }
    assert!(asked > 900, "{asked}");
    // Values not in the file: most are certainly not there.
    let i32c = col(&f, "i32");
    let misses = (0..200)
        .filter(|i| {
            f.might_contain(0, i32c, &Value::Int(i * 1000 + 17))
                .unwrap()
                == Some(false)
        })
        .count();
    assert!(misses > 180, "{misses}");
    let sc = col(&f, "s");
    let misses = (0..200)
        .filter(|i| {
            f.might_contain(
                0,
                sc,
                &text(&format!(
                    "absent value number {i}, long enough for four lanes"
                )),
            )
            .unwrap()
                == Some(false)
        })
        .count();
    assert!(misses > 180, "{misses}");
}

#[test]
fn generated_statistics() {
    let f = generated("types_v1_snappy.parquet");
    let cols = all_rows(&f);
    let mut start = 0usize;
    for (g, rg) in f.row_groups().iter().enumerate() {
        let n = rg.num_rows as usize;
        for (c, s) in rg.columns.iter().enumerate() {
            let vals: Vec<&Value> = cols[c][start..start + n]
                .iter()
                .filter(|v| **v != Value::Null)
                .collect();
            let name = &f.columns()[c].name;
            if let Some(nc) = s.null_count {
                assert_eq!(nc as usize, n - vals.len(), "{name} group {g}");
            }
            // Every value lies within the bounds.
            for v in &vals {
                if let Some(min) = &s.min {
                    assert_ne!(
                        cmp(min, v),
                        std::cmp::Ordering::Greater,
                        "{name} group {g}: {min:?} > {v:?}"
                    );
                }
                if let Some(max) = &s.max {
                    assert_ne!(
                        cmp(max, v),
                        std::cmp::Ordering::Less,
                        "{name} group {g}: {max:?} < {v:?}"
                    );
                }
            }
        }
        start += n;
    }
    // Decimals past 38 digits are text: no bounds (text order is not
    // theirs).
    assert!(f.row_groups()[0].columns[col(&f, "dec50")].min.is_none());
    // Signed integers have bounds; floats too, with NaN possible.
    let s = &f.row_groups()[0].columns[col(&f, "i32")];
    assert!(s.min.is_some() && s.max.is_some());
    assert!(f.row_groups()[0].columns[col(&f, "f64")].may_contain_nan);
}

fn cmp(a: &Value, b: &Value) -> std::cmp::Ordering {
    match (a, b) {
        (Value::Real(x), Value::Real(y)) => x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal),
        (Value::Text(x), Value::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Value::Bytea(x), Value::Bytea(y)) => x.cmp(y),
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Numeric(x), Value::Numeric(y)) => x.cmp(y),
        (Value::Date(x), Value::Date(y)) => x.cmp(y),
        (Value::Time(x), Value::Time(y)) => x.cmp(y),
        (Value::Timestamp(x), Value::Timestamp(y))
        | (Value::TimestampTz(x), Value::TimestampTz(y)) => x.cmp(y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (a, b) => panic!("{a:?} vs {b:?}"),
    }
}
