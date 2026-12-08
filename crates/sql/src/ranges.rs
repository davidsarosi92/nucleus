// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Where a range may end, as the SQL layer lays out its keys (PLAN.md
//! §M18 S2): its [`KeyLayout`], given to a store cut into ranges.
//!
//! **Units**, never cut: a row's long values' chunks (`01 <table>
//! FFFFFFFF <pk> <column> <chunk>`: the row's primary key read with the
//! table's key columns from the catalog) and a column segment's columns
//! (`01 <table> FFFFFFFE <segment> <column>`).  A row is one key, an
//! index entry one key: any other key is a unit's start.
//!
//! **Boundaries**: each table's start (a table, a partition and a
//! column table's segments are what §M20 places), the partitions' forced
//! — no merge takes them away — and where the tables begin (`01`).  A
//! route's ends (a table on another engine) are forced by the ranged
//! store itself, which sees the route made.

use std::sync::Arc;

use nucleus_kv::{KeyLayout, KvTxn, prefix_end};

use crate::catalog::{self, INDEX_PREFIX_LEN};
use crate::column_store::SEGMENTS;
use crate::large::LARGE_INDEX;

/// The SQL layer's layout, for `Ranged::with_layout`.
pub fn layout() -> Arc<dyn KeyLayout> {
    Arc::new(Layout)
}

const DATA: u8 = 0x01;

struct Layout;

fn kv_error(e: crate::error::Error) -> nucleus_kv::Error {
    nucleus_kv::Error::Storage(e.message.into())
}

impl KeyLayout for Layout {
    fn unit_start(&self, txn: &dyn KvTxn, key: &[u8]) -> nucleus_kv::Result<Vec<u8>> {
        if key.len() <= INDEX_PREFIX_LEN || key[0] != DATA {
            return Ok(key.to_vec());
        }
        let word = |at: usize| u32::from_be_bytes(key[at..at + 4].try_into().expect("4 bytes"));
        let (table, index) = (word(1), word(5));
        let rest = &key[INDEX_PREFIX_LEN..];
        let unit = match index {
            // A segment's columns: `<segment u64> <column u16>`.
            SEGMENTS if rest.len() > 8 => INDEX_PREFIX_LEN + 8,
            // A row's chunks: `<pk> <column u16> <chunk u32>`.
            LARGE_INDEX => {
                let Some(t) = catalog::tables(txn)
                    .map_err(kv_error)?
                    .into_iter()
                    .find(|t| t.id == table)
                else {
                    return Ok(key.to_vec());
                };
                let n = t.primary_key.len().max(1);
                match crate::encoding::decode_key(rest, n) {
                    // Past the key: inside its row's chunks.
                    Ok((_, used)) if used < rest.len() => INDEX_PREFIX_LEN + used,
                    // The key or a part of it: between rows' chunks.
                    _ => return Ok(key.to_vec()),
                }
            }
            _ => return Ok(key.to_vec()),
        };
        Ok(key[..unit].to_vec())
    }

    fn boundaries(
        &self,
        txn: &dyn KvTxn,
        start: &[u8],
        end: Option<&[u8]>,
    ) -> nucleus_kv::Result<Vec<(Vec<u8>, bool)>> {
        let mut out = vec![(vec![DATA], false)];
        for t in catalog::tables(txn).map_err(kv_error)? {
            let p = t.data_prefix();
            let forced = t.partition_of.is_some();
            if forced && let Some(e) = prefix_end(&p) {
                out.push((e, true));
            }
            out.push((p, forced));
        }
        out.sort();
        // A key both a table's end and the next one's start: forced if
        // either is.
        out.dedup_by(|b, a| {
            let same = a.0 == b.0;
            if same {
                a.1 |= b.1;
            }
            same
        });
        out.retain(|(k, _)| k.as_slice() > start && end.is_none_or(|e| k.as_slice() < e));
        Ok(out)
    }
}
