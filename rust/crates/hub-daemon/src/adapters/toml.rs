//! The TOML table of the hub, edited in place so that comments, layout and the other values stay.

use std::path::Path;

use hub_js::{JsString, JsValue};
use toml_edit::{Array, DocumentMut, InlineTable, Item, RawString, Table, TableLike, Value};

use super::region::Unreadable;

pub(crate) fn parse(path: &Path, content: &str) -> Result<DocumentMut, Unreadable> {
    content.parse::<DocumentMut>().map_err(|error| {
        // The message of the parser copies the line, which may hold `env` or header values.
        let position = error.span().and_then(|span| content.get(..span.start));
        let position = position.map(|before| {
            let row = before.split('\n').count();
            let column = before
                .rsplit('\n')
                .next()
                .map_or(0, |line| line.encode_utf16().count());
            format!(", fila {row}, columna {}", column + 1)
        });
        Unreadable(format!(
            "{} no es TOML válido (toml_parse_error{})",
            path.display(),
            position.unwrap_or_default()
        ))
    })
}

/// The whole document as plain data.
pub(crate) fn plain(document: &DocumentMut) -> JsValue {
    table_value(document.as_table())
}

/// Removes the table of `keys`, and each parent it leaves empty that `keep` does not claim.
pub(crate) fn remove(
    document: &mut DocumentMut,
    keys: &[String],
    keep: &dyn Fn(&[String]) -> bool,
) {
    /// The comments above the header of a table that is going away.
    fn comments(item: Option<Item>, found: &mut String) {
        if let Some(Item::Table(table)) = item
            && let Some(above) = table.decor().prefix().and_then(RawString::as_str)
            && above.contains('#')
        {
            found.push_str(above);
        }
    }

    fn walk(
        table: &mut dyn TableLike,
        keys: &[String],
        depth: usize,
        keep: &dyn Fn(&[String]) -> bool,
        found: &mut String,
    ) {
        let Some(key) = keys.get(depth) else {
            return;
        };
        if depth + 1 == keys.len() {
            comments(table.remove(key), found);
            return;
        }
        let Some(child) = table.get_mut(key).and_then(Item::as_table_like_mut) else {
            return;
        };
        walk(child, keys, depth + 1, keep, found);
        if child.is_empty() && !keys.get(..=depth).is_some_and(keep) {
            comments(table.remove(key), found);
        }
    }
    let mut found = String::new();
    walk(document.as_table_mut(), keys, 0, keep, &mut found);
    if !found.is_empty() {
        let after = document.trailing().as_str().unwrap_or_default();
        let trailing = format!("{found}{after}");
        document.set_trailing(trailing);
    }
}

/// The object `@iarna/toml` gives for a value, as far as `JSON.stringify` tells them apart.
fn value_of(value: &Value) -> JsValue {
    match value {
        Value::String(found) => JsValue::String(found.value().as_str().into()),
        Value::Integer(found) => JsValue::Number(*found.value() as f64),
        Value::Float(found) => JsValue::Number(*found.value()),
        Value::Boolean(found) => JsValue::Bool(*found.value()),
        // A `Date` has no own entries.
        Value::Datetime(_) => JsValue::Object(Vec::new()),
        Value::Array(items) => JsValue::Array(items.iter().map(value_of).collect()),
        Value::InlineTable(table) => table_value(table),
    }
}

fn item_value(item: &Item) -> Option<JsValue> {
    match item {
        Item::None => None,
        Item::Value(value) => Some(value_of(value)),
        Item::Table(table) => Some(table_value(table)),
        Item::ArrayOfTables(tables) => Some(JsValue::Array(
            tables.iter().map(|table| table_value(table)).collect(),
        )),
    }
}

fn table_value(table: &dyn TableLike) -> JsValue {
    JsValue::Object(
        table
            .iter()
            .filter_map(|(key, item)| Some((JsString::from(key), item_value(item)?)))
            .collect(),
    )
}

/// What the document holds under a path of keys, however the tables were written.
pub(crate) fn lookup(document: &DocumentMut, keys: &[String]) -> Option<JsValue> {
    let (last, parents) = keys.split_last()?;
    let mut table: &dyn TableLike = document.as_table();
    for key in parents {
        table = table.get(key)?.as_table_like()?;
    }
    item_value(table.get(last)?)
}

fn scalar(value: &JsValue) -> Value {
    match value {
        JsValue::Bool(found) => (*found).into(),
        JsValue::Number(found) if found.fract() == 0.0 => (*found as i64).into(),
        JsValue::Number(found) => (*found).into(),
        JsValue::String(found) => found.to_string_lossy().into(),
        JsValue::Array(items) => Value::Array(items.iter().map(scalar).collect::<Array>()),
        JsValue::Object(entries) => Value::InlineTable(
            entries
                .iter()
                .map(|(key, value)| (key.to_string_lossy(), scalar(value)))
                .collect::<InlineTable>(),
        ),
        JsValue::Null => String::new().into(),
    }
}

/// Makes `table` hold `entries`, leaving untouched what already says the same.
fn assign(table: &mut dyn TableLike, entries: &[(JsString, JsValue)], inline: bool) {
    let stale: Vec<String> = table
        .iter()
        .map(|(key, _)| key.to_owned())
        .filter(|key| {
            let name = JsString::from(key.as_str());
            !entries.iter().any(|(wanted, _)| *wanted == name)
        })
        .collect();
    for key in stale {
        table.remove(&key);
    }
    for (key, wanted) in entries {
        let key = key.to_string_lossy();
        if table.get(&key).and_then(item_value).as_ref() == Some(wanted) {
            continue;
        }
        if let JsValue::Object(nested) = wanted {
            if let Some(found) = table.get_mut(&key).and_then(Item::as_table_like_mut) {
                assign(found, nested, inline);
                continue;
            }
            if !inline {
                let mut created = Table::new();
                assign(&mut created, nested, inline);
                table.insert(&key, Item::Table(created));
                continue;
            }
        }
        let mut value = scalar(wanted);
        if let Some(Item::Value(old)) = table.get(&key) {
            *value.decor_mut() = old.decor().clone();
        }
        match table.get_mut(&key) {
            // Assigning the item keeps the key and its comments where they are.
            Some(item) => *item = Item::Value(value),
            None => {
                table.insert(&key, Item::Value(value));
            }
        }
    }
}

/// Leaves `value`, an object, as the table of `keys`.
pub(crate) fn set(
    document: &mut DocumentMut,
    keys: &[String],
    value: &JsValue,
) -> Result<(), Unreadable> {
    let JsValue::Object(entries) = value else {
        return Ok(());
    };
    let mut table: &mut dyn TableLike = document.as_table_mut();
    let mut inline = false;
    for (depth, key) in keys.iter().enumerate() {
        if table.get(key).is_none() {
            let item = if inline {
                Item::Value(Value::InlineTable(InlineTable::new()))
            } else {
                let mut created = Table::new();
                // A parent with no values of its own gets no header.
                created.set_implicit(depth + 1 < keys.len());
                Item::Table(created)
            };
            table.insert(key, item);
        }
        let item = table.get_mut(key);
        inline = inline || item.as_ref().is_some_and(|item| item.is_value());
        table = item.and_then(Item::as_table_like_mut).ok_or_else(|| {
            Unreadable(format!("'{key}' no es una tabla; el hub no la reemplaza"))
        })?;
    }
    assign(table, entries, inline);
    Ok(())
}
