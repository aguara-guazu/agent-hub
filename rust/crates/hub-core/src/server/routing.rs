//! Which route a request is for.

use hub_contracts::ContractError;
use hub_js::JsValue;
use hub_memory::data::js;

struct Entry<T> {
    method: &'static str,
    segments: Vec<&'static str>,
    target: T,
}

/// The routes of a server. Where two match, the one with a literal segment goes before the one with
/// a parameter in its place.
pub struct Table<T>(Vec<Entry<T>>);

pub type Params = Vec<(String, String)>;

fn parameter(segment: &str) -> Option<&str> {
    segment.strip_prefix(':')
}

impl<T: Copy> Table<T> {
    /// Of `(method, template, target)`.
    pub fn new(routes: impl IntoIterator<Item = (&'static str, &'static str, T)>) -> Self {
        let entries = routes.into_iter().map(|(method, path, target)| Entry {
            method,
            segments: path.split('/').collect(),
            target,
        });
        let mut entries: Vec<_> = entries.collect();
        let order = |entry: &Entry<T>| -> Vec<bool> {
            let segments = entry.segments.iter();
            segments.map(|part| parameter(part).is_some()).collect()
        };
        entries.sort_by_key(order);
        Self(entries)
    }

    pub fn find(&self, method: &str, path: &Path) -> Option<(T, Params)> {
        self.0.iter().find_map(|entry| {
            if entry.method != method || entry.segments.len() != path.0.len() {
                return None;
            }
            let mut params = Params::new();
            for (ours, theirs) in entry.segments.iter().zip(&path.0) {
                match parameter(ours) {
                    Some(name) if !theirs.is_empty() => {
                        params.push((name.to_owned(), theirs.clone()));
                    }
                    None if ours == theirs => {}
                    _ => return None,
                }
            }
            Some((entry.target, params))
        })
    }
}

/// The decoded segments of a path.
pub struct Path(Vec<String>);

impl Path {
    pub fn parse(path: &str) -> Result<Self, ContractError> {
        let segments = path.split('/').map(|segment| {
            decoded(segment).ok_or_else(|| {
                let message = format!("'{path}' is not a valid url component");
                ContractError::new(400, message)
            })
        });
        segments.collect::<Result<_, _>>().map(Self)
    }

    pub fn is(&self, path: &str) -> bool {
        self.0.iter().map(String::as_str).eq(path.split('/'))
    }

    pub fn decoded(&self) -> String {
        self.0.join("/")
    }
}

/// `decodeURIComponent`
fn decoded(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        rest = tail;
        if *first != b'%' {
            bytes.push(*first);
            continue;
        }
        let digits = std::str::from_utf8(tail.get(..2)?).ok()?;
        if !digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
            return None;
        }
        bytes.push(u8::from_str_radix(digits, 16).ok()?);
        rest = tail.get(2..)?;
    }
    String::from_utf8(bytes).ok()
}

/// The parameters after the `?`. What is badly encoded stays as it came.
pub fn query(text: &str) -> JsValue {
    let plain = |text: &str| {
        let text = text.replace('+', " ");
        decoded(&text).unwrap_or(text)
    };
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    for pair in text.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let (key, value) = (plain(key), plain(value));
        match found.iter_mut().find(|(known, _)| *known == key) {
            Some((_, values)) => values.push(value),
            None => found.push((key, vec![value])),
        }
    }
    let entries = found.into_iter().map(|(key, values)| {
        let value = match <[String; 1]>::try_from(values) {
            Ok([value]) => js(value),
            Err(values) => js(values),
        };
        (key.as_str().into(), value)
    });
    JsValue::Object(entries.collect())
}
