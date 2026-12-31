//! The models that each program says it has.

use hub_contracts::error::check;
use hub_js::{JsValue, iso_string};
use hub_memory::JobFailure;
use hub_memory::context::{Clock as _, SystemClock};
use hub_memory::data::{head, js, object, string, to_text};

const EFFORTS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub default: Option<bool>,
    pub description: Option<String>,
    pub context_window_tokens: Option<f64>,
    pub rate_multiplier: Option<f64>,
    pub efforts: Vec<String>,
    /// Whether the program told its efforts.
    pub native: bool,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub installed: bool,
    pub models: Vec<Model>,
    pub checked_at: String,
    pub detail: Option<String>,
}

pub fn now() -> String {
    iso_string(SystemClock.now_ms()).unwrap_or_default()
}

impl Status {
    pub fn new(installed: bool, models: Vec<Model>, detail: impl Into<String>) -> Self {
        Self {
            installed,
            models,
            checked_at: now(),
            detail: Some(detail.into()),
        }
    }

    pub fn json(&self) -> JsValue {
        let models = self.models.iter().map(Model::json).collect();
        let mut fields = vec![
            ("installed", js(self.installed)),
            ("models", JsValue::Array(models)),
            ("checked_at", js(self.checked_at.as_str())),
            ("source", js("native")),
        ];
        fields.extend(self.detail.as_deref().map(|detail| ("detail", js(detail))));
        with(fields)
    }
}

pub fn with(fields: Vec<(&str, JsValue)>) -> JsValue {
    let fields = fields.into_iter().map(|(key, value)| (key.into(), value));
    JsValue::Object(fields.collect())
}

pub fn texts(items: &[String]) -> JsValue {
    JsValue::Array(items.iter().map(|item| js(item.as_str())).collect())
}

impl Model {
    pub fn source(&self) -> &'static str {
        if self.native { "native" } else { "fallback" }
    }

    /// What the program told of it besides its name.
    pub fn told(&self) -> Vec<(&'static str, JsValue)> {
        let number = |value: Option<f64>| value.map(JsValue::Number);
        let optional = [
            ("context_window_tokens", number(self.context_window_tokens)),
            ("rate_multiplier", number(self.rate_multiplier)),
            ("default", self.default.map(js)),
        ];
        let optional = optional.into_iter();
        optional
            .filter_map(|(key, value)| Some((key, value?)))
            .collect()
    }

    fn json(&self) -> JsValue {
        let mut fields = vec![
            ("id", js(self.id.as_str())),
            ("name", js(self.name.as_str())),
        ];
        let description = self.description.as_deref();
        fields.extend(description.map(|text| ("description", js(text))));
        fields.extend(self.told());
        fields.push(("reasoning_efforts", texts(&self.efforts)));
        fields.push(("reasoning_efforts_source", js(self.source())));
        with(fields)
    }
}

pub fn valid_model(id: &str) -> bool {
    let known = |c: char| !c.is_whitespace() && c != '\u{feff}' && !c.is_ascii_control();
    (1..=200).contains(&hub_js::utf16_len(id)) && id.chars().all(known) && !id.starts_with('-')
}

/// The ones that can be asked for. One that is told twice stays in its first place as the last.
pub fn known(models: Vec<Model>) -> Vec<Model> {
    let mut all: Vec<Model> = Vec::new();
    for model in models.into_iter().filter(|model| valid_model(&model.id)) {
        match all.iter_mut().find(|known| known.id == model.id) {
            Some(same) => *same = model,
            None => all.push(model),
        }
    }
    all
}

/// `Number(value)`, or `None` for what is not a number.
fn number(value: Option<&JsValue>) -> Option<f64> {
    let number = match value? {
        JsValue::Number(number) => *number,
        JsValue::String(text) => text.to_string_lossy().trim().parse().ok()?,
        JsValue::Bool(flag) => f64::from(*flag),
        _ => return None,
    };
    Some(number).filter(|number| number.is_finite() && *number > 0.0)
}

pub fn efforts(values: Option<&JsValue>) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for value in list(values) {
        let level = string(Some(value)).unwrap_or_default();
        if EFFORTS.contains(&level.as_str()) && !all.contains(&level) {
            all.push(level);
        }
    }
    all
}

pub fn list(value: Option<&JsValue>) -> &[JsValue] {
    match value {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

pub fn is_list(value: Option<&JsValue>) -> bool {
    matches!(value, Some(JsValue::Array(_)))
}

/// What was used, or nothing when it is not a count.
pub fn tokens(value: Option<&JsValue>) -> f64 {
    match value {
        Some(JsValue::Number(number)) if number.is_finite() && *number >= 0.0 => *number,
        _ => 0.0,
    }
}

/// `value`, unless it is null or missing.
pub fn given(value: Option<&JsValue>) -> Option<&JsValue> {
    value.filter(|value| **value != JsValue::Null)
}

fn described(text: Option<String>) -> Option<String> {
    let text = text.unwrap_or_default();
    let text = head(text.trim(), 2000).to_string_lossy();
    (!text.is_empty()).then_some(text)
}

fn described_model(model: &JsValue) -> Option<String> {
    let text = string(model.get("description")).or_else(|| string(model.get("model_description")));
    described(text)
}

fn context_window(model: &JsValue) -> Option<f64> {
    let whole = |number: &f64| number.fract() == 0.0 && *number <= 9_007_199_254_740_991.0;
    number(model.get("context_window_tokens")).filter(whole)
}

/// The model whose identifier and name are the first ones that `model` has. `None` for what cannot
/// be asked for.
fn model(model: &JsValue, ids: &[&str], names: &[&str]) -> Option<Model> {
    let first = |keys: &[&str]| {
        let mut keys = keys.iter();
        keys.find_map(|key| given(model.get(key)))
    };
    Some(Model {
        id: string(first(ids))?,
        name: first(names).map(to_text).unwrap_or_default(),
        default: None,
        description: described_model(model),
        context_window_tokens: context_window(model),
        rate_multiplier: number(model.get("rate_multiplier")),
        efforts: Vec::new(),
        native: true,
    })
}

fn flag(value: Option<&JsValue>) -> bool {
    value == Some(&JsValue::Bool(true))
}

/// In the answer to `initialize`.
pub fn of_claude(answer: &JsValue) -> Option<Vec<Model>> {
    let told = answer
        .get("models")
        .filter(|models| is_list(Some(models)))?;
    let read = |told: &JsValue| {
        let default = told.get("value") == Some(&js("default")) || flag(told.get("isDefault"));
        let supports = hub_memory::data::truthy(told.get("supportsEffort"));
        let levels = told.get("supportedEffortLevels").filter(|_| supports);
        Some(Model {
            default: Some(default),
            efforts: efforts(levels),
            ..model(told, &["resolvedModel", "value"], &["displayName", "value"])?
        })
    };
    Some(list(Some(told)).iter().filter_map(read).collect())
}

/// One page of `model/list`.
pub fn of_codex(page: &JsValue) -> Vec<Model> {
    let reads = |told: &&JsValue| {
        let hidden = hub_memory::data::truthy(told.get("hidden"));
        let inputs = given(told.get("inputModalities"));
        !hidden && inputs.is_none_or(|kinds| list(Some(kinds)).contains(&js("text")))
    };
    let read = |told: &JsValue| {
        let levels = list(told.get("supportedReasoningEfforts")).iter();
        let levels = levels.filter_map(|level| level.get("reasoningEffort").cloned());
        let levels = JsValue::Array(levels.collect());
        Some(Model {
            default: Some(flag(told.get("isDefault"))),
            efforts: efforts(Some(&levels)),
            ..model(told, &["model", "id"], &["displayName", "model", "id"])?
        })
    };
    let all = list(page.get("data")).iter();
    all.filter(reads).filter_map(read).collect()
}

/// Its list says no efforts: these are the ones it documents for each model
/// (<https://kiro.dev/docs/models/effort/>, 2026-10-07).
fn efforts_of_kiro(model: &str) -> Vec<String> {
    let levels: &[&str] = match model {
        "claude-opus-4.6" | "claude-sonnet-4.6" => &["low", "medium", "high", "max"],
        "claude-opus-4.7" | "claude-opus-4.8" | "claude-opus-5" | "claude-opus-5.5"
        | "claude-sonnet-5" | "claude-sonnet-5.5" | "gpt-5.6-sol" | "gpt-5.6-terra"
        | "gpt-5.6-luna" => &["low", "medium", "high", "xhigh", "max"],
        _ => &[],
    };
    levels.iter().map(|level| (*level).to_owned()).collect()
}

/// The answer to `chat --list-models`.
pub fn of_kiro(output: &str) -> Result<Vec<Model>, JobFailure> {
    let data = hub_js::parse(output).map_err(|error| JobFailure {
        diagnostic: Some(error.to_string()),
        ..JobFailure::default()
    })?;
    let outdated = "Actualizá Kiro CLI para consultar sus modelos.";
    check(is_list(data.get("models")), outdated, 409)?;
    let read = |told: &JsValue| {
        let levels = told.get("supported_effort_levels");
        let native = is_list(levels);
        let read = model(told, &["model_id"], &["model_name", "model_id"])?;
        let efforts = match native {
            true => efforts(levels),
            false => efforts_of_kiro(&read.id),
        };
        Some(Model {
            efforts,
            native,
            ..read
        })
    };
    Ok(list(data.get("models")).iter().filter_map(read).collect())
}

/// The ones of its third engine, which come as the options of a session.
pub fn of_kiro_session(options: Option<&JsValue>) -> Vec<Model> {
    let is_model = |option: &&JsValue| option.get("id") == Some(&js("model"));
    let Some(option) = list(options).iter().find(is_model) else {
        return Vec::new();
    };
    let current = option.get("currentValue");
    let read = |told: &JsValue| {
        let id = string(told.get("value")).filter(|id| !id.is_empty())?;
        let meta = told.get("_meta").and_then(|meta| meta.get("kiro"));
        let meta = |key: &str| meta.and_then(|meta| meta.get(key));
        let levels = match (meta("effortLevels"), meta("hasEffort")) {
            (levels, _) if is_list(levels) => Some(efforts(levels)),
            (_, Some(JsValue::Bool(false))) => Some(Vec::new()),
            _ => None,
        };
        let name = string(told.get("name")).filter(|name| !name.is_empty());
        Some(Model {
            name: name.unwrap_or_else(|| id.clone()),
            default: (current == Some(&js(id.as_str()))).then_some(true),
            description: described(string(told.get("description"))),
            context_window_tokens: None,
            rate_multiplier: number(meta("rateMultiplier")),
            native: levels.is_some(),
            efforts: levels.unwrap_or_else(|| efforts_of_kiro(&id)),
            id,
        })
    };
    let models = list(option.get("options")).iter().filter_map(read);
    known(models.collect())
}

/// `/^[\w-]{1,most}$/`.
pub fn is_word(text: &str, most: usize) -> bool {
    let known = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-';
    (1..=most).contains(&text.len()) && text.bytes().all(known)
}

/// `{"jsonrpc": "2.0", "id": …, "method": …, "params": …}`.
pub fn call(id: u32, method: &str, params: JsValue) -> JsValue {
    object([
        ("jsonrpc", js("2.0")),
        ("id", js(id)),
        ("method", js(method)),
        ("params", params),
    ])
}
