//! The JSON Schema of an answer, with the keys and the order of `z.toJSONSchema`, for the model
//! that is to give it.

use hub_js::{JsString, JsValue};

use super::{Check, Format, Kind, MAX_SAFE_INTEGER, Schema, Unknown};

type Entries = Vec<(JsString, JsValue)>;

fn text(value: &str) -> JsValue {
    JsValue::String(value.into())
}

fn entry(key: &str, value: JsValue) -> (JsString, JsValue) {
    (key.into(), value)
}

fn only(key: &str, value: JsValue) -> JsValue {
    JsValue::Object(vec![entry(key, value)])
}

/// `z.json()`, which contains itself.
fn any_json() -> JsValue {
    let itself = || only("$ref", text("#/$defs/__schema0"));
    let mut options: Vec<JsValue> = ["string", "number", "boolean", "null"]
        .map(|kind| only("type", text(kind)))
        .into();
    options.push(JsValue::Object(vec![
        entry("type", text("array")),
        entry("items", itself()),
    ]));
    options.push(JsValue::Object(record(itself())));
    only("__schema0", only("anyOf", JsValue::Array(options)))
}

fn record(values: JsValue) -> Entries {
    vec![
        entry("type", text("object")),
        entry("propertyNames", only("type", text("string"))),
        entry("additionalProperties", values),
    ]
}

impl Schema {
    pub fn json_schema(&self) -> JsValue {
        let draft = text("https://json-schema.org/draft/2020-12/schema");
        let mut schema = vec![entry("$schema", draft)];
        let mut recursive = false;
        schema.extend(self.described(&mut recursive));
        if recursive {
            schema.push(entry("$defs", any_json()));
        }
        JsValue::Object(schema)
    }

    fn bound(&self, which: impl Fn(&Check) -> Option<f64>) -> Option<JsValue> {
        self.checks.iter().find_map(which).map(JsValue::Number)
    }

    fn limits(&self, [low, high]: [&str; 2]) -> Entries {
        let min = self.bound(|check| match check {
            Check::Min(bound) => Some(*bound),
            _ => None,
        });
        let max = self.bound(|check| match check {
            Check::Max(bound) => Some(*bound),
            _ => None,
        });
        let limits = [(low, min), (high, max)];
        let given = |(key, bound): (&str, Option<JsValue>)| bound.map(|bound| entry(key, bound));
        limits.into_iter().filter_map(given).collect()
    }

    fn described(&self, recursive: &mut bool) -> Entries {
        match &self.kind {
            Kind::String => self.string(),
            Kind::Number { .. } => self.number(),
            Kind::Boolean => vec![entry("type", text("boolean"))],
            Kind::Enum(values) => {
                let values = values.iter().map(|value| text(value)).collect();
                vec![
                    entry("type", text("string")),
                    entry("enum", JsValue::Array(values)),
                ]
            }
            Kind::Literal(value) => {
                let kind = if value.is_boolean() {
                    "boolean"
                } else {
                    "string"
                };
                vec![
                    entry("type", text(kind)),
                    entry("const", JsValue::from(value)),
                ]
            }
            Kind::Array(item) => {
                let mut schema = self.limits(["minItems", "maxItems"]);
                schema.push(entry("type", text("array")));
                schema.push(entry("items", JsValue::Object(item.described(recursive))));
                schema
            }
            Kind::Object { fields, unknown } => object(fields, *unknown, recursive),
            Kind::Variants { options, .. } | Kind::Union(options) => {
                let options = options.iter();
                let options = options.map(|option| JsValue::Object(option.described(recursive)));
                vec![entry("anyOf", JsValue::Array(options.collect()))]
            }
            Kind::Record { values, .. } => record(JsValue::Object(values.described(recursive))),
            Kind::Json => {
                *recursive = true;
                vec![entry("$ref", text("#/$defs/__schema0"))]
            }
            Kind::Any => Vec::new(),
            Kind::Optional(inner) | Kind::Prefault(inner, _) | Kind::Preprocess(_, inner) => {
                inner.described(recursive)
            }
            Kind::Nullable(inner) => {
                let options = vec![
                    JsValue::Object(inner.described(recursive)),
                    only("type", text("null")),
                ];
                vec![entry("anyOf", JsValue::Array(options))]
            }
            Kind::Default(inner, value) => {
                let mut schema = vec![entry("default", JsValue::from(value))];
                schema.extend(inner.described(recursive));
                schema
            }
        }
    }

    fn string(&self) -> Entries {
        let mut schema = vec![entry("type", text("string"))];
        schema.extend(self.limits(["minLength", "maxLength"]));
        for check in &self.checks {
            if let Check::Pattern { source, format, .. } = check {
                let format = match format {
                    Format::Uuid => Some("uuid"),
                    Format::Email => Some("email"),
                    Format::Datetime => Some("date-time"),
                    Format::Date => Some("date"),
                    Format::Regex | Format::RegexAnyCase => None,
                };
                schema.extend(format.map(|format| entry("format", text(format))));
                // The expression of a date, which no answer asks for, is not kept.
                if !source.is_empty() {
                    schema.push(entry("pattern", text(source)));
                }
            }
        }
        schema
    }

    fn number(&self) -> Entries {
        let has = |wanted: fn(&Check) -> bool| self.checks.iter().any(wanted);
        let int = has(|check| matches!(check, Check::Int));
        let positive = has(|check| matches!(check, Check::Positive));
        let kind = if int { "integer" } else { "number" };
        let mut schema = vec![entry("type", text(kind))];
        if positive {
            schema.push(entry("exclusiveMinimum", JsValue::Number(0.0)));
        }
        let mut limits = self.limits(["minimum", "maximum"]);
        let known =
            |limits: &Entries, key: &str| limits.iter().any(|(name, _)| *name == key.into());
        if int && !positive && !known(&limits, "minimum") {
            limits.insert(0, entry("minimum", JsValue::Number(-MAX_SAFE_INTEGER)));
        }
        if int && !known(&limits, "maximum") {
            limits.push(entry("maximum", JsValue::Number(MAX_SAFE_INTEGER)));
        }
        schema.extend(limits);
        schema
    }
}

fn object(fields: &[(&str, Schema)], unknown: Unknown, recursive: &mut bool) -> Entries {
    let required = fields
        .iter()
        .filter(|(_, schema)| !matches!(schema.kind, Kind::Optional(_)))
        .map(|(key, _)| text(key))
        .collect::<Vec<_>>();
    let mut properties = Entries::new();
    for (key, schema) in fields {
        properties.push(entry(key, JsValue::Object(schema.described(recursive))));
    }
    let mut schema = vec![
        entry("type", text("object")),
        entry("properties", JsValue::Object(properties)),
    ];
    if !required.is_empty() {
        schema.push(entry("required", JsValue::Array(required)));
    }
    let more = match unknown {
        Unknown::Loose => JsValue::Object(Vec::new()),
        Unknown::Strip | Unknown::Strict => JsValue::Bool(false),
    };
    schema.push(entry("additionalProperties", more));
    schema
}
