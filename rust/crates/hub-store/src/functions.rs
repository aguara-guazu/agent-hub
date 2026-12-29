//! Scalar functions that the schema and the queries of 1.0.1 call.
//!
//! Arguments follow the conversions JavaScript applies to the values `node:sqlite` delivers, and
//! boolean results are `REAL` because every JavaScript number is returned as such.

use crate::like::Like;
use crate::vector;
use hub_js::{JsString, JsValue};
use md5::{Digest, Md5};
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// Query vectors bound to the running statement, referenced by numeric token.
pub(crate) type Vectors = Arc<Mutex<HashMap<i64, Arc<Vec<f32>>>>>;

const CACHE_LIMIT: usize = 500;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

fn fail(message: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(message.into().into())
}

pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn safe_integer(value: i64) -> Result<f64> {
    if value.unsigned_abs() > MAX_SAFE_INTEGER {
        return Err(fail(
            "Value is too large to be represented as a JavaScript number",
        ));
    }
    Ok(value as f64)
}

/// `String(value)`.
fn string(value: ValueRef<'_>) -> Result<String> {
    Ok(match value {
        ValueRef::Null => "null".into(),
        ValueRef::Integer(i) => hub_js::format_number(safe_integer(i)?),
        ValueRef::Real(x) => hub_js::format_number(x),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Blob(b) => b.iter().map(u8::to_string).collect::<Vec<_>>().join(","),
    })
}

fn optional(context: &Context<'_>, index: usize) -> Result<Option<String>> {
    match context.get_raw(index) {
        ValueRef::Null => Ok(None),
        value => string(value).map(Some),
    }
}

/// `JSON.parse` of text; other values are taken as they are.
fn json(value: ValueRef<'_>) -> Result<JsValue> {
    Ok(match value {
        ValueRef::Null => JsValue::Null,
        ValueRef::Integer(i) => JsValue::Number(safe_integer(i)?),
        ValueRef::Real(x) => JsValue::Number(x),
        ValueRef::Text(t) => {
            hub_js::parse(&String::from_utf8_lossy(t)).map_err(|e| fail(e.to_string()))?
        }
        ValueRef::Blob(_) => return Err(fail("blob is not JSON")),
    })
}

/// PostgreSQL `jsonb || jsonb`: shallow object merge and array concatenation.
fn merge(left: JsValue, right: JsValue) -> JsValue {
    match (left, right) {
        (JsValue::Array(mut a), JsValue::Array(b)) => {
            a.extend(b);
            JsValue::Array(a)
        }
        (JsValue::Array(mut a), b) => {
            a.push(b);
            JsValue::Array(a)
        }
        (a, JsValue::Array(mut b)) => {
            b.insert(0, a);
            JsValue::Array(b)
        }
        (JsValue::Object(mut a), JsValue::Object(b)) => {
            let positions: HashMap<JsString, usize> = a
                .iter()
                .enumerate()
                .map(|(i, (key, _))| (key.clone(), i))
                .collect();
            for (key, value) in b {
                match positions.get(&key) {
                    Some(&at) => a[at].1 = value,
                    None => a.push((key, value)),
                }
            }
            JsValue::Object(a)
        }
        (_, b) => b,
    }
}

/// PostgreSQL `jsonb @> jsonb`.
fn contains(a: &JsValue, b: &JsValue) -> bool {
    match (a, b) {
        (JsValue::Array(a), JsValue::Array(b)) => {
            b.iter().all(|item| a.iter().any(|x| contains(x, item)))
        }
        (JsValue::Object(a), JsValue::Object(b)) => {
            let fields: HashMap<&JsString, &JsValue> = a.iter().map(|(k, v)| (k, v)).collect();
            b.iter()
                .all(|(k, v)| fields.get(k).is_some_and(|x| contains(x, v)))
        }
        (_, JsValue::Array(_) | JsValue::Object(_)) => false,
        (JsValue::Array(a), b) => a.iter().any(|item| contains(item, b)),
        (a, b) => a == b,
    }
}

fn joined_entity_text(title: &str, record: &JsValue) -> String {
    let field = |key: &str| match record.get(key) {
        None | Some(JsValue::Null) => String::new(),
        Some(JsValue::String(text)) => text.to_string_lossy(),
        Some(other) => hub_js::stringify(other),
    };
    format!(
        "{title}\n{}\n{}\n{}\n{}\n{}",
        field("description"),
        field("text"),
        field("email"),
        field("category"),
        field("status")
    )
}

/// `memory_entity_text`: entity embeddings and search hashes cover exactly this text.
pub fn entity_text(title: Option<&str>, data: Option<&str>) -> crate::Result<String> {
    let record = data.map(hub_js::parse).transpose()?;
    Ok(joined_entity_text(
        title.unwrap_or("null"),
        &record.unwrap_or(JsValue::Null),
    ))
}

fn timestamp(value: ValueRef<'_>) -> Result<Option<String>> {
    let value = match value {
        ValueRef::Null => JsValue::Null,
        ValueRef::Integer(i) => JsValue::Number(safe_integer(i)?),
        ValueRef::Real(x) => JsValue::Number(x),
        other => JsValue::String(string(other)?.as_str().into()),
    };
    hub_js::normalize_timestamp(&value).map_err(|e| fail(e.to_string()))
}

fn fp16(value: ValueRef<'_>) -> Result<Vec<u8>> {
    let ValueRef::Blob(raw) = value else {
        return Err(fail("invalid_f32_vector"));
    };
    if raw.len() % 4 != 0 {
        return Err(fail("invalid_f32_vector"));
    }
    let values: Vec<f32> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_le_bytes(*bytes))
        .collect();
    let packed = vector::pack(&values);
    if !vector::unpack(&packed).all(f32::is_finite) {
        return Err(fail("invalid_f16_vector"));
    }
    Ok(packed)
}

/// Cosine distance of unit vectors: one minus the dot product.
fn distance(context: &Context<'_>, vectors: &Vectors) -> Result<Option<f64>> {
    let ValueRef::Blob(a) = context.get_raw(0) else {
        return Ok(None);
    };
    let dot = |other: &mut dyn Iterator<Item = f32>| {
        vector::unpack(a)
            .zip(other)
            .fold(0f64, |sum, (x, y)| sum + f64::from(x) * f64::from(y))
    };
    let token = match context.get_raw(1) {
        ValueRef::Blob(b) => {
            return Ok((a.len() % 2 == 0 && b.len() / 2 * 2 == a.len())
                .then(|| 1.0 - dot(&mut vector::unpack(b))));
        }
        ValueRef::Integer(i) => {
            safe_integer(i)?;
            i
        }
        ValueRef::Real(x) if x.fract() == 0.0 => x as i64,
        _ => return Ok(None),
    };
    let query = locked(vectors).get(&token).cloned();
    Ok(query
        .filter(|q| q.len() * 2 == a.len())
        .map(|q| 1.0 - dot(&mut q.iter().copied())))
}

fn flag(value: bool) -> f64 {
    f64::from(u8::from(value))
}

pub(crate) fn register(connection: &Connection, vectors: &Vectors) -> Result<()> {
    let volatile = FunctionFlags::SQLITE_UTF8;
    let pure = volatile | FunctionFlags::SQLITE_DETERMINISTIC;
    for name in ["now", "clock_timestamp"] {
        connection.create_scalar_function(name, 0, volatile, |_| {
            let elapsed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| fail(e.to_string()))?;
            i64::try_from(elapsed.as_millis())
                .ok()
                .and_then(hub_js::iso_string)
                .ok_or_else(|| fail("Invalid time value"))
        })?;
    }
    connection.create_scalar_function("gen_random_uuid", 0, volatile, |_| {
        Ok(uuid::Uuid::new_v4().to_string())
    })?;
    connection.create_scalar_function("lower", 1, pure, |c| {
        Ok(optional(c, 0)?.map(|s| hub_js::lower(&s).to_string()))
    })?;
    connection.create_scalar_function("upper", 1, pure, |c| {
        Ok(optional(c, 0)?.map(|s| hub_js::upper(&s).to_string()))
    })?;
    connection.create_scalar_function("md5", 1, pure, |c| {
        Ok(optional(c, 0)?.map(|s| hex::encode(Md5::digest(s.as_bytes()))))
    })?;
    connection.create_scalar_function("ilike", 2, pure, |c| {
        if c.get_raw(0) == ValueRef::Null || c.get_raw(1) == ValueRef::Null {
            return Ok(None);
        }
        let pattern = string(c.get_raw(1))?;
        let value = string(c.get_raw(0))?;
        let like: Arc<Like> = c.get_or_create_aux(1, |_| Like::new(&pattern))?;
        Ok(Some(flag(like.matches(&value))))
    })?;
    let expressions: Mutex<HashMap<String, Arc<regress::Regex>>> = Mutex::default();
    let expressions = Arc::new(expressions);
    connection.create_scalar_function("regexp_i", 2, pure, move |c| {
        let (Some(value), Some(pattern)) = (optional(c, 0)?, optional(c, 1)?) else {
            return Ok(None);
        };
        let mut cache = locked(&expressions);
        let expression = match cache.get(&pattern) {
            Some(found) => found.clone(),
            None => {
                let built = Arc::new(
                    regress::Regex::with_flags(&pattern, "iu").map_err(|e| fail(e.to_string()))?,
                );
                if cache.len() > CACHE_LIMIT {
                    cache.clear();
                }
                cache.insert(pattern, built.clone());
                built
            }
        };
        Ok(Some(flag(expression.find(&value).is_some())))
    })?;
    connection.create_scalar_function("jsonb_merge", 2, pure, |c| {
        let (a, b) = (c.get_raw(0), c.get_raw(1));
        if a == ValueRef::Null || b == ValueRef::Null {
            return Ok(Value::Null);
        }
        Ok(Value::Text(hub_js::stringify(&merge(json(a)?, json(b)?))))
    })?;
    connection.create_scalar_function("jsonb_contains", 2, pure, |c| {
        let (a, b) = (c.get_raw(0), c.get_raw(1));
        if a == ValueRef::Null || b == ValueRef::Null {
            return Ok(None);
        }
        Ok(Some(flag(contains(&json(a)?, &json(b)?))))
    })?;
    connection.create_scalar_function("memory_entity_text", 2, pure, |c| {
        Ok(joined_entity_text(
            &string(c.get_raw(0))?,
            &json(c.get_raw(1))?,
        ))
    })?;
    connection.create_scalar_function("ts", 1, pure, |c| timestamp(c.get_raw(0)))?;
    connection.create_scalar_function("memory_fp16", 1, pure, |c| fp16(c.get_raw(0)))?;
    let vectors = vectors.clone();
    connection.create_scalar_function("vec_distance", 2, pure, move |c| distance(c, &vectors))?;
    Ok(())
}
