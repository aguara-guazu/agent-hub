//! Validation with the observable behaviour of zod 4.1.5: issue order, paths, messages, defaults, output key order
//! and which checks run after a failure. Absent input (`undefined`) is `None`.

use hub_js::utf16_len;
use serde_json::{Map, Value};

use crate::js;

mod issue;
mod json;

pub use issue::{Code, Failure, Issue, Segment};

/// `Err` carries the message of an exception the check raises instead of recording an issue.
pub type Test = fn(&Value) -> Result<bool, &'static str>;
pub type Preprocess = fn(Option<Value>) -> Option<Value>;

#[derive(Clone, Copy)]
pub enum Unknown {
    Strip,
    Strict,
    Loose,
}

#[derive(Clone)]
enum Kind {
    String,
    Number {
        coerce: bool,
    },
    Boolean,
    Enum(&'static [&'static str]),
    Literal(Value),
    Array(Box<Schema>),
    Object {
        fields: Vec<(&'static str, Schema)>,
        unknown: Unknown,
    },
    Variants {
        key: &'static str,
        options: Vec<Schema>,
    },
    Union(Vec<Schema>),
    Record {
        keys: Option<&'static [&'static str]>,
        values: Box<Schema>,
    },
    Json,
    Any,
    Optional(Box<Schema>),
    Nullable(Box<Schema>),
    Default(Box<Schema>, Value),
    Prefault(Box<Schema>, Value),
    Preprocess(Preprocess, Box<Schema>),
}

#[derive(Clone, Copy)]
pub enum Format {
    Uuid,
    Email,
    Datetime,
    Date,
    Regex,
    RegexAnyCase,
}

#[derive(Clone)]
enum Check {
    Trim,
    Min(f64),
    Max(f64),
    Positive,
    Int,
    Pattern {
        regex: Option<regress::Regex>,
        source: &'static str,
        format: Format,
    },
    Url,
    /// The message, and the key it is about.
    Refine(Test, Option<&'static str>, Option<&'static str>),
}

#[derive(Clone)]
pub struct Schema {
    kind: Kind,
    checks: Vec<Check>,
}

const DATE: &str = r"(?:(?:\d\d[2468][048]|\d\d[13579][26]|\d\d0[48]|[02468][048]00|[13579][26]00)-02-29|\d{4}-(?:(?:0[13578]|1[02])-(?:0[1-9]|[12]\d|3[01])|(?:0[469]|11)-(?:0[1-9]|[12]\d|30)|(?:02)-(?:0[1-9]|1\d|2[0-8])))";
const TIME: &str = r"(?:[01]\d|2[0-3]):[0-5]\d(?::[0-5]\d(?:\.\d+)?)?";
const UUID: &str = r"^([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-8][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}|00000000-0000-0000-0000-000000000000|ffffffff-ffff-ffff-ffff-ffffffffffff)$";
const EMAIL: &str = r"^(?!\.)(?!.*\.\.)([A-Za-z0-9_'+\-\.]*)[A-Za-z0-9_+-]@([A-Za-z0-9][A-Za-z0-9\-]*\.)+[A-Za-z]{2,}$";
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

fn schema(kind: Kind) -> Schema {
    Schema {
        kind,
        checks: Vec::new(),
    }
}

pub fn string() -> Schema {
    schema(Kind::String)
}

pub fn number() -> Schema {
    schema(Kind::Number { coerce: false })
}

pub fn coerced_number() -> Schema {
    schema(Kind::Number { coerce: true })
}

pub fn boolean() -> Schema {
    schema(Kind::Boolean)
}

pub fn one_of(values: &'static [&'static str]) -> Schema {
    schema(Kind::Enum(values))
}

/// `z.literal(value)` of a string or a boolean.
pub fn literal(value: impl Into<Value>) -> Schema {
    schema(Kind::Literal(value.into()))
}

pub fn array(item: Schema) -> Schema {
    schema(Kind::Array(Box::new(item)))
}

pub fn object(fields: Vec<(&'static str, Schema)>) -> Schema {
    schema(Kind::Object {
        fields,
        unknown: Unknown::Strip,
    })
}

/// `z.discriminatedUnion(key, options)`. Each option is an object whose `key` is a [`one_of`] with
/// the values that choose it.
pub fn variants(key: &'static str, options: Vec<Schema>) -> Schema {
    schema(Kind::Variants { key, options })
}

/// `z.union(options)`.
pub fn union(options: Vec<Schema>) -> Schema {
    schema(Kind::Union(options))
}

/// `z.record(z.string(), values)`.
pub fn record(values: Schema) -> Schema {
    schema(Kind::Record {
        keys: None,
        values: Box::new(values),
    })
}

/// `z.partialRecord(z.enum(keys), values)`.
pub fn partial_record(keys: &'static [&'static str], values: Schema) -> Schema {
    schema(Kind::Record {
        keys: Some(keys),
        values: Box::new(values),
    })
}

/// `z.json()`.
pub fn json() -> Schema {
    schema(Kind::Json)
}

/// `z.unknown()`.
pub fn any() -> Schema {
    schema(Kind::Any)
}

pub fn preprocess(transform: Preprocess, inner: Schema) -> Schema {
    schema(Kind::Preprocess(transform, Box::new(inner)))
}

impl Schema {
    fn with(mut self, check: Check) -> Self {
        self.checks.push(check);
        self
    }

    fn pattern(self, source: &'static str, expression: &str, format: Format) -> Self {
        self.with(Check::Pattern {
            regex: regress::Regex::new(expression).ok(),
            source,
            format,
        })
    }

    pub fn trim(self) -> Self {
        self.with(Check::Trim)
    }

    /// Length in UTF-16 units for strings, item count for arrays, lower bound for numbers.
    pub fn min(self, bound: impl Into<f64>) -> Self {
        self.with(Check::Min(bound.into()))
    }

    pub fn max(self, bound: u32) -> Self {
        self.with(Check::Max(f64::from(bound)))
    }

    /// `z.number().positive()`.
    pub fn positive(self) -> Self {
        self.with(Check::Positive)
    }

    pub fn int(self) -> Self {
        self.with(Check::Int)
    }

    pub fn uuid(self) -> Self {
        self.pattern(UUID, UUID, Format::Uuid)
    }

    pub fn email(self) -> Self {
        self.pattern(EMAIL, EMAIL, Format::Email)
    }

    /// `z.iso.datetime()`; `offset` admits `±hh:mm` besides `Z`.
    pub fn datetime(self, offset: bool) -> Self {
        let zone = if offset {
            r"(?:Z|([+-](?:[01]\d|2[0-3]):[0-5]\d))"
        } else {
            "(?:Z)"
        };
        self.pattern("", &format!("^{DATE}T(?:{TIME}{zone})$"), Format::Datetime)
    }

    pub fn date(self) -> Self {
        self.pattern("", &format!("^{DATE}$"), Format::Date)
    }

    /// `source` is the expression between the slashes of the JavaScript literal; it is quoted in the message.
    pub fn regex(self, source: &'static str) -> Self {
        self.pattern(source, source, Format::Regex)
    }

    /// The literal with the `i` flag.
    pub fn regex_any_case(self, source: &'static str) -> Self {
        self.with(Check::Pattern {
            regex: regress::Regex::with_flags(source, "i").ok(),
            source,
            format: Format::RegexAnyCase,
        })
    }

    /// `z.url()`: parses the trimmed value and keeps it trimmed.
    pub fn url(self) -> Self {
        self.with(Check::Url)
    }

    pub fn refine(self, test: Test) -> Self {
        self.with(Check::Refine(test, None, None))
    }

    pub fn refine_with(self, test: Test, message: &'static str) -> Self {
        self.with(Check::Refine(test, Some(message), None))
    }

    /// With the `path` option of the refinement.
    pub fn refine_at(self, key: &'static str, test: Test, message: &'static str) -> Self {
        self.with(Check::Refine(test, Some(message), Some(key)))
    }

    pub fn strict(mut self) -> Self {
        if let Kind::Object { unknown, .. } = &mut self.kind {
            *unknown = Unknown::Strict;
        }
        self
    }

    pub fn loose(mut self) -> Self {
        if let Kind::Object { unknown, .. } = &mut self.kind {
            *unknown = Unknown::Loose;
        }
        self
    }

    /// `ZodObject.pick`: the result follows the order of `keys`. Refinements are dropped.
    pub fn pick(&self, keys: &[&str]) -> Self {
        match &self.kind {
            Kind::Object { fields, unknown } => {
                let picked = keys
                    .iter()
                    .filter_map(|key| fields.iter().find(|(name, _)| name == key).cloned())
                    .collect();
                schema(Kind::Object {
                    fields: picked,
                    unknown: *unknown,
                })
            }
            _ => self.clone(),
        }
    }

    pub fn extend(mut self, added: Vec<(&'static str, Schema)>) -> Self {
        if let Kind::Object { fields, .. } = &mut self.kind {
            fields.extend(added);
        }
        self
    }

    pub fn optional(self) -> Self {
        schema(Kind::Optional(Box::new(self)))
    }

    pub fn nullable(self) -> Self {
        schema(Kind::Nullable(Box::new(self)))
    }

    /// The default is returned as is, without validation.
    pub fn default(self, value: impl Into<Value>) -> Self {
        schema(Kind::Default(Box::new(self), value.into()))
    }

    /// The default is validated like received input.
    pub fn prefault(self, value: impl Into<Value>) -> Self {
        schema(Kind::Prefault(Box::new(self), value.into()))
    }

    /// Returns the parsed value; a schema that accepts `undefined` yields `Null` for it.
    pub fn parse(&self, input: Option<&Value>) -> Result<Value, Failure> {
        let outcome = self.run(input.cloned()).map_err(Failure::Thrown)?;
        if outcome.issues.is_empty() {
            return Ok(outcome.value.unwrap_or(Value::Null));
        }
        Err(Failure::Invalid(outcome.issues))
    }

    fn is_chosen_by(&self, key: &str, value: &str) -> bool {
        let Kind::Object { fields, .. } = &self.kind else {
            return false;
        };
        fields.iter().any(|(name, field)| {
            *name == key && matches!(&field.kind, Kind::Enum(values) if values.contains(&value))
        })
    }

    fn accepts_absent(&self) -> bool {
        match &self.kind {
            Kind::Optional(_) | Kind::Default(..) | Kind::Prefault(..) => true,
            Kind::Nullable(inner) => inner.accepts_absent(),
            _ => false,
        }
    }

    fn run(&self, input: Option<Value>) -> Result<Outcome, &'static str> {
        let outcome = self.parse_kind(input)?;
        self.run_checks(outcome)
    }

    fn parse_kind(&self, input: Option<Value>) -> Result<Outcome, &'static str> {
        Ok(match &self.kind {
            Kind::String => match input {
                Some(value @ Value::String(_)) => Outcome::ok(value),
                other => Outcome::wrong_type("string", other),
            },
            Kind::Number { coerce } => {
                let received = if *coerce {
                    js::coerce_number(input.as_ref())
                } else {
                    match &input {
                        Some(Value::Number(n)) => js::number_value(n),
                        _ => f64::NAN,
                    }
                };
                if received.is_finite() {
                    Outcome::ok(js::number(received))
                } else {
                    // Coercion replaces the value, so the issue names what coercion produced.
                    let name = if *coerce || matches!(input, Some(Value::Number(_))) {
                        if received.is_nan() { "NaN" } else { "number" }
                    } else {
                        issue::type_name(input.as_ref())
                    };
                    Outcome::failed(input, Issue::invalid_type("number", name))
                }
            }
            Kind::Boolean => match input {
                Some(value @ Value::Bool(_)) => Outcome::ok(value),
                other => Outcome::wrong_type("boolean", other),
            },
            Kind::Enum(values) => match input {
                Some(Value::String(text)) if values.contains(&text.as_str()) => {
                    Outcome::ok(Value::String(text))
                }
                other => Outcome::failed(other, Issue::invalid_value(values)),
            },
            Kind::Literal(wanted) if input.as_ref() == Some(wanted) => Outcome::ok(wanted.clone()),
            Kind::Literal(wanted) => Outcome::failed(input, Issue::not_literal(wanted)),
            Kind::Array(item) => match input {
                Some(Value::Array(items)) => {
                    let mut issues = Vec::new();
                    let mut output = Vec::with_capacity(items.len());
                    for (index, element) in items.into_iter().enumerate() {
                        let outcome = item.run(Some(element))?;
                        issues.extend(
                            outcome
                                .issues
                                .into_iter()
                                .map(|issue| issue.under(Segment::Index(index))),
                        );
                        output.push(outcome.value.unwrap_or(Value::Null));
                    }
                    Outcome {
                        value: Some(Value::Array(output)),
                        issues,
                    }
                }
                other => Outcome::wrong_type("array", other),
            },
            Kind::Object { fields, unknown } => match input {
                Some(Value::Object(map)) => parse_object(fields, *unknown, &map)?,
                other => Outcome::wrong_type("object", other),
            },
            Kind::Variants { key, options } => match input {
                Some(value @ Value::Object(_)) => {
                    let chosen = value.get(key).and_then(Value::as_str);
                    let chosen = chosen.and_then(|chosen| {
                        let mut options = options.iter();
                        options.find(|option| option.is_chosen_by(key, chosen))
                    });
                    match chosen {
                        Some(option) => option.run(Some(value))?,
                        None => {
                            let issue = Issue::invalid_union();
                            let issue = issue.under(Segment::Key((*key).to_owned()));
                            Outcome::failed(Some(value), issue)
                        }
                    }
                }
                other => Outcome::wrong_type("object", other),
            },
            Kind::Union(options) => {
                let mut told = Vec::new();
                for option in options {
                    let outcome = option.run(input.clone())?;
                    if outcome.issues.is_empty() {
                        return Ok(outcome);
                    }
                    told.push(outcome);
                }
                // The reasons of the only option that got as far as its checks, if there is one.
                told.retain(|outcome| !outcome.issues.iter().any(Issue::aborts));
                match told.pop() {
                    Some(only) if told.is_empty() => only,
                    _ => Outcome::failed(input, Issue::invalid_union()),
                }
            }
            Kind::Record { keys, values } => match input {
                Some(Value::Object(map)) => {
                    let mut issues = Vec::new();
                    let mut output = Map::new();
                    for (key, value) in js::entries(&map) {
                        if key == "__proto__" {
                            continue;
                        }
                        if keys.is_some_and(|allowed| !allowed.contains(&key.as_str())) {
                            issues.push(Issue::invalid_key().under(Segment::Key(key.clone())));
                            continue;
                        }
                        let outcome = values.run(Some(value.clone()))?;
                        issues.extend(
                            outcome
                                .issues
                                .into_iter()
                                .map(|issue| issue.under(Segment::Key(key.clone()))),
                        );
                        if let Some(parsed) = outcome.value {
                            output.insert(key.clone(), parsed);
                        }
                    }
                    Outcome {
                        value: Some(Value::Object(output)),
                        issues,
                    }
                }
                other => Outcome::wrong_type("record", other),
            },
            Kind::Json => match input.as_ref().and_then(canonical) {
                Some(value) => Outcome::ok(value),
                None => Outcome::failed(input, Issue::invalid_union()),
            },
            Kind::Any => Outcome {
                value: input.map(|value| canonical(&value).unwrap_or(value)),
                issues: Vec::new(),
            },
            Kind::Optional(inner) => {
                if inner.accepts_absent() {
                    let absent = input.is_none();
                    let outcome = inner.run(input)?;
                    if absent && !outcome.issues.is_empty() {
                        Outcome {
                            value: None,
                            issues: Vec::new(),
                        }
                    } else {
                        outcome
                    }
                } else if input.is_none() {
                    Outcome {
                        value: None,
                        issues: Vec::new(),
                    }
                } else {
                    inner.run(input)?
                }
            }
            Kind::Nullable(inner) => match input {
                Some(Value::Null) => Outcome::ok(Value::Null),
                other => inner.run(other)?,
            },
            Kind::Default(inner, fallback) => match input {
                None => Outcome::ok(fallback.clone()),
                present => {
                    let mut outcome = inner.run(present)?;
                    outcome.value.get_or_insert_with(|| fallback.clone());
                    outcome
                }
            },
            Kind::Prefault(inner, fallback) => {
                inner.run(input.or_else(|| Some(fallback.clone())))?
            }
            Kind::Preprocess(transform, inner) => inner.run(transform(input))?,
        })
    }

    fn run_checks(&self, mut outcome: Outcome) -> Result<Outcome, &'static str> {
        let numeric = matches!(self.kind, Kind::Number { .. });
        let mut aborted = outcome.issues.iter().any(Issue::aborts);
        for check in &self.checks {
            let before = outcome.issues.len();
            match check {
                // Length checks run even after a failure, on whatever has a length.
                Check::Min(bound) if !numeric => {
                    if let Some((length, origin)) = outcome.value.as_ref().and_then(measure)
                        && length < *bound
                    {
                        outcome.issues.push(Issue::too_small(origin, *bound));
                    }
                }
                Check::Max(bound) if !numeric => {
                    if let Some((length, origin)) = outcome.value.as_ref().and_then(measure)
                        && length > *bound
                    {
                        outcome.issues.push(Issue::too_big(origin, *bound));
                    }
                }
                _ if aborted => continue,
                Check::Min(bound) => {
                    if outcome.number().is_some_and(|value| value < *bound) {
                        outcome.issues.push(Issue::number_too_small(*bound));
                    }
                }
                Check::Positive => {
                    if outcome.number().is_some_and(|value| value <= 0.0) {
                        outcome.issues.push(Issue::not_positive());
                    }
                }
                Check::Max(bound) => {
                    if outcome.number().is_some_and(|value| value > *bound) {
                        outcome.issues.push(Issue::number_too_big(*bound));
                    }
                }
                Check::Int => {
                    let issue = outcome.number().and_then(|value| {
                        if value.fract() != 0.0 {
                            Some(Issue::invalid_type("int", "number"))
                        } else {
                            (value.abs() > MAX_SAFE_INTEGER).then(|| Issue::unsafe_integer(value))
                        }
                    });
                    outcome.issues.extend(issue);
                }
                Check::Trim => {
                    if let Some(Value::String(text)) = &mut outcome.value {
                        *text = js::trim(text).to_owned();
                    }
                }
                Check::Pattern {
                    regex,
                    source,
                    format,
                } => {
                    if let Some(Value::String(text)) = &outcome.value
                        && !regex
                            .as_ref()
                            .is_some_and(|expression| expression.find(text).is_some())
                    {
                        outcome.issues.push(Issue::invalid_format(*format, source));
                    }
                }
                Check::Url => {
                    if let Some(Value::String(text)) = &mut outcome.value {
                        let trimmed = js::trim(text);
                        if js::url(trimmed).is_some() {
                            *text = trimmed.to_owned();
                        } else {
                            outcome.issues.push(Issue::invalid_url());
                        }
                    }
                }
                Check::Refine(test, message, key) => {
                    if !test(outcome.value.as_ref().unwrap_or(&Value::Null))? {
                        let issue = Issue::custom(message.unwrap_or("Invalid input"));
                        outcome.issues.push(match key {
                            Some(key) => issue.under(Segment::Key((*key).to_owned())),
                            None => issue,
                        });
                    }
                }
            }
            aborted = aborted || outcome.issues.iter().skip(before).any(Issue::aborts);
        }
        Ok(outcome)
    }
}

struct Outcome {
    value: Option<Value>,
    issues: Vec<Issue>,
}

impl Outcome {
    fn ok(value: Value) -> Self {
        Self {
            value: Some(value),
            issues: Vec::new(),
        }
    }

    fn failed(value: Option<Value>, issue: Issue) -> Self {
        Self {
            value,
            issues: vec![issue],
        }
    }

    fn wrong_type(expected: &str, value: Option<Value>) -> Self {
        let issue = Issue::invalid_type(expected, issue::type_name(value.as_ref()));
        Self::failed(value, issue)
    }

    fn number(&self) -> Option<f64> {
        match &self.value {
            Some(Value::Number(n)) => Some(js::number_value(n)),
            _ => None,
        }
    }
}

fn measure(value: &Value) -> Option<(f64, &'static str)> {
    match value {
        Value::String(text) => Some((utf16_len(text) as f64, "string")),
        Value::Array(items) => Some((items.len() as f64, "array")),
        Value::Object(map) => match map.get("length") {
            Some(Value::Number(n)) => Some((js::number_value(n), "unknown")),
            _ => None,
        },
        _ => None,
    }
}

fn parse_object(
    fields: &[(&'static str, Schema)],
    unknown: Unknown,
    map: &Map<String, Value>,
) -> Result<Outcome, &'static str> {
    let mut issues = Vec::new();
    let mut output = Map::new();
    for (name, field) in fields {
        let outcome = field.run(map.get(*name).cloned())?;
        issues.extend(
            outcome
                .issues
                .into_iter()
                .map(|issue| issue.under(Segment::Key((*name).to_owned()))),
        );
        if let Some(value) = outcome.value {
            output.insert((*name).to_owned(), value);
        }
    }
    let extra = js::entries(map)
        .into_iter()
        .filter(|(key, _)| !fields.iter().any(|(name, _)| name == key));
    match unknown {
        Unknown::Strip => {}
        Unknown::Strict => {
            let keys: Vec<&str> = extra.map(|(key, _)| key.as_str()).collect();
            if !keys.is_empty() {
                issues.push(Issue::unrecognized_keys(&keys));
            }
        }
        Unknown::Loose => {
            for (key, value) in extra {
                output.insert(
                    key.clone(),
                    canonical(value).unwrap_or_else(|| value.clone()),
                );
            }
        }
    }
    Ok(Outcome {
        value: Some(Value::Object(output)),
        issues,
    })
}

/// The value `JSON.parse` would have produced; `None` when it holds a non-finite number.
fn canonical(value: &Value) -> Option<Value> {
    Some(match value {
        Value::Number(n) => {
            let number = js::number_value(n);
            if !number.is_finite() {
                return None;
            }
            js::number(number)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect::<Option<_>>()?),
        Value::Object(map) => Value::Object(
            js::entries(map)
                .into_iter()
                .filter(|(key, _)| *key != "__proto__")
                .map(|(key, item)| Some((key.clone(), canonical(item)?)))
                .collect::<Option<_>>()?,
        ),
        other => other.clone(),
    })
}
