//! What the person wants to be read of their files besides text.

use std::sync::LazyLock;

use hub_contracts::parse;
use hub_contracts::schema::{Schema, boolean, object, one_of};
use hub_js::JsValue;
use hub_store::Transaction;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::data::js;
use crate::error::Result;
use crate::sql::one;

pub static MEDIA: LazyLock<Schema> = LazyLock::new(|| {
    let on = || boolean().default(true);
    let languages = &[
        "es", "en", "pt", "fr", "de", "it", "ja", "zh", "ko", "ru", "ar", "hi",
    ];
    object(vec![
        ("pdf", on()),
        ("ocr", on()),
        ("transcription", on()),
        ("vision", on()),
        ("audio", on()),
        ("language", one_of(languages).default("es")),
        ("automatic", on()),
    ])
    .strict()
});

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct MediaSettings {
    pub pdf: bool,
    pub ocr: bool,
    pub transcription: bool,
    pub vision: bool,
    pub audio: bool,
    pub language: String,
    /// The models are downloaded and the files read without anybody asking.
    pub automatic: bool,
}

impl MediaSettings {
    pub fn load(sql: &Transaction<'_>) -> Result<Self> {
        let row = one(sql, "SELECT value FROM settings WHERE key='media'", &[])?;
        let stored = row.as_ref().map_or(Ok(None), |row| row.json("value"))?;
        let stored = stored.map_or_else(|| json!({}), |value| value.to_serde());
        Ok(parse(&MEDIA, Some(&stored))?)
    }

    pub fn to_js(&self) -> JsValue {
        js(serde_json::to_value(self).unwrap_or_default())
    }
}
