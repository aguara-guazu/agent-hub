//! Issues and their English messages, as produced by zod's `en` locale.

use hub_js::format_number;
use serde_json::Value;

use super::Format;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    InvalidType,
    InvalidValue,
    TooSmall,
    TooBig,
    InvalidFormat,
    UnrecognizedKeys,
    InvalidKey,
    InvalidUnion,
    Custom,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidType => "invalid_type",
            Self::InvalidValue => "invalid_value",
            Self::TooSmall => "too_small",
            Self::TooBig => "too_big",
            Self::InvalidFormat => "invalid_format",
            Self::UnrecognizedKeys => "unrecognized_keys",
            Self::InvalidKey => "invalid_key",
            Self::InvalidUnion => "invalid_union",
            Self::Custom => "custom",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Segment {
    Key(String),
    Index(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Issue {
    pub code: Code,
    pub path: Vec<Segment>,
    pub message: String,
    /// Refinements still run after an issue that continues.
    continues: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    Invalid(Vec<Issue>),
    /// A check raised an exception; 1.0.1 lets it reach the generic error handler.
    Thrown(&'static str),
}

impl Issue {
    fn new(code: Code, message: String, continues: bool) -> Self {
        Self {
            code,
            path: Vec::new(),
            message,
            continues,
        }
    }

    pub(super) fn aborts(&self) -> bool {
        !self.continues
    }

    pub(super) fn under(mut self, segment: Segment) -> Self {
        self.path.insert(0, segment);
        self
    }

    /// `path.join('.')`.
    pub fn dotted_path(&self) -> String {
        self.path
            .iter()
            .map(|segment| match segment {
                Segment::Key(key) => key.clone(),
                Segment::Index(index) => index.to_string(),
            })
            .collect::<Vec<_>>()
            .join(".")
    }

    pub(super) fn invalid_type(expected: &str, received: &str) -> Self {
        Self::new(
            Code::InvalidType,
            format!("Invalid input: expected {expected}, received {received}"),
            false,
        )
    }

    pub(super) fn invalid_value(values: &[&str]) -> Self {
        let quoted: Vec<String> = values.iter().map(|value| format!("\"{value}\"")).collect();
        let message = match quoted.as_slice() {
            [only] => format!("Invalid input: expected {only}"),
            _ => format!("Invalid option: expected one of {}", quoted.join("|")),
        };
        Self::new(Code::InvalidValue, message, false)
    }

    pub(super) fn not_literal(value: &serde_json::Value) -> Self {
        let message = format!("Invalid input: expected {value}");
        Self::new(Code::InvalidValue, message, false)
    }

    pub(super) fn too_small(origin: &str, bound: f64) -> Self {
        let unit = if origin == "string" {
            "characters"
        } else {
            "items"
        };
        let bound = format_number(bound);
        let message = if origin == "unknown" {
            format!("Too small: expected unknown to be >={bound}")
        } else {
            format!("Too small: expected {origin} to have >={bound} {unit}")
        };
        Self::new(Code::TooSmall, message, true)
    }

    pub(super) fn too_big(origin: &str, bound: f64) -> Self {
        let unit = if origin == "string" {
            "characters"
        } else {
            "items"
        };
        let bound = format_number(bound);
        let message = if origin == "unknown" {
            format!("Too big: expected unknown to be <={bound}")
        } else {
            format!("Too big: expected {origin} to have <={bound} {unit}")
        };
        Self::new(Code::TooBig, message, true)
    }

    pub(super) fn number_too_small(bound: f64) -> Self {
        Self::new(
            Code::TooSmall,
            format!(
                "Too small: expected number to be >={}",
                format_number(bound)
            ),
            true,
        )
    }

    pub(super) fn not_positive() -> Self {
        let message = "Too small: expected number to be >0";
        Self::new(Code::TooSmall, message.to_owned(), true)
    }

    pub(super) fn number_too_big(bound: f64) -> Self {
        Self::new(
            Code::TooBig,
            format!("Too big: expected number to be <={}", format_number(bound)),
            true,
        )
    }

    pub(super) fn unsafe_integer(value: f64) -> Self {
        if value > 0.0 {
            Self::new(
                Code::TooBig,
                "Too big: expected int to be <9007199254740991".to_owned(),
                true,
            )
        } else {
            Self::new(
                Code::TooSmall,
                "Too small: expected int to be >-9007199254740991".to_owned(),
                true,
            )
        }
    }

    pub(super) fn invalid_format(format: Format, source: &str) -> Self {
        let message = match format {
            Format::Uuid => "Invalid UUID".to_owned(),
            Format::Email => "Invalid email address".to_owned(),
            Format::Datetime => "Invalid ISO datetime".to_owned(),
            Format::Date => "Invalid ISO date".to_owned(),
            Format::Regex => format!("Invalid string: must match pattern /{source}/"),
            Format::RegexAnyCase => format!("Invalid string: must match pattern /{source}/i"),
        };
        Self::new(Code::InvalidFormat, message, true)
    }

    pub(super) fn invalid_url() -> Self {
        Self::new(Code::InvalidFormat, "Invalid URL".to_owned(), true)
    }

    pub(super) fn unrecognized_keys(keys: &[&str]) -> Self {
        let plural = if keys.len() > 1 { "s" } else { "" };
        let quoted: Vec<String> = keys.iter().map(|key| format!("\"{key}\"")).collect();
        Self::new(
            Code::UnrecognizedKeys,
            format!("Unrecognized key{plural}: {}", quoted.join(", ")),
            false,
        )
    }

    pub(super) fn invalid_key() -> Self {
        Self::new(Code::InvalidKey, "Invalid key in record".to_owned(), false)
    }

    pub(super) fn invalid_union() -> Self {
        Self::new(Code::InvalidUnion, "Invalid input".to_owned(), false)
    }

    pub(super) fn custom(message: &str) -> Self {
        Self::new(Code::Custom, message.to_owned(), true)
    }
}

pub(super) fn type_name(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}
