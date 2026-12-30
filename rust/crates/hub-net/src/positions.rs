//! Per signer positions of a log (`sharing/positions.ts`), which reveal a hole that equal heads
//! cannot.

use std::collections::BTreeMap;

use hub_contracts::schema::{self, Schema};
use hub_js::JsValue;

use crate::digest;

/// Capability announced as a reserved project in the hello: peers without it ignore the id.
pub const POSITIONS_V1: &str = "b7484ec2-1a7b-8bdf-bae8-f4489fb4a019";
const MAX_POSITIONS: usize = 128;

/// One event of a log, as needed to summarize it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PositionRow {
    pub id: String,
    pub signer: String,
    pub origin_seq: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Position {
    pub signer: String,
    pub count: u64,
    /// Greatest event id of the signer.
    pub head: String,
    pub origin_seq: Option<u64>,
    /// Digest of the sorted event ids.
    pub hash: String,
}

pub fn positions(mut rows: Vec<PositionRow>) -> Vec<Position> {
    rows.sort_by(|a, b| (&a.signer, &a.id).cmp(&(&b.signer, &b.id)));
    let mut groups: BTreeMap<String, (Vec<String>, Option<u64>)> = BTreeMap::new();
    for row in rows {
        let group = groups.entry(row.signer).or_default();
        group.0.push(row.id);
        group.1 = group.1.max(row.origin_seq.filter(|seq| *seq > 0));
    }
    groups
        .into_iter()
        .take(MAX_POSITIONS)
        .map(|(signer, (ids, origin_seq))| Position {
            signer,
            count: ids.len() as u64,
            head: ids.last().cloned().unwrap_or_default(),
            origin_seq,
            hash: digest(&JsValue::Array(
                ids.iter()
                    .map(|id| JsValue::String(id.as_str().into()))
                    .collect(),
            )),
        })
        .collect()
}

/// Whether `remote` summarizes something that `local` does not hold in the same way.
pub fn missing<'a>(
    local: &[Position],
    mut remote: impl Iterator<Item = (&'a str, &'a str)>,
) -> bool {
    remote.any(|(signer, hash)| {
        !local
            .iter()
            .any(|item| item.signer == signer && item.hash == hash)
    })
}

pub(crate) fn positions_schema() -> Schema {
    schema::array(
        schema::object(vec![
            ("signer", schema::string().max(200)),
            ("count", schema::number().int().min(1)),
            ("head", schema::string().max(128)),
            ("origin_seq", schema::number().int().min(1).nullable()),
            ("hash", schema::string().min(64).max(64)),
        ])
        .strict(),
    )
    .max(MAX_POSITIONS as u32)
}

pub(crate) fn positions_value(positions: &[Position]) -> JsValue {
    let text = |value: &str| JsValue::String(value.into());
    let number = |value: u64| JsValue::Number(value as f64);
    JsValue::Array(
        positions
            .iter()
            .map(|position| {
                JsValue::Object(vec![
                    ("signer".into(), text(&position.signer)),
                    ("count".into(), number(position.count)),
                    ("head".into(), text(&position.head)),
                    (
                        "origin_seq".into(),
                        position.origin_seq.map_or(JsValue::Null, number),
                    ),
                    ("hash".into(), text(&position.hash)),
                ])
            })
            .collect(),
    )
}
