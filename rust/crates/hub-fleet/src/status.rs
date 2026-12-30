//! What is known of a worker. No prompts, no output and no text of its errors.

use serde::{Serialize, Serializer};
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Cli {
    #[serde(rename = "claude_code")]
    Claude,
    #[serde(rename = "codex_cli")]
    Codex,
    #[serde(rename = "kiro")]
    Kiro,
}

impl Cli {
    pub fn named(name: &str) -> Option<Self> {
        [Self::Claude, Self::Codex, Self::Kiro]
            .into_iter()
            .find(|cli| cli.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude_code",
            Self::Codex => "codex_cli",
            Self::Kiro => "kiro",
        }
    }

    pub fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Kiro => "kiro-cli",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Starting,
    Busy,
    Idle,
    Stopped,
    Failed,
    Unknown,
    WaitingInput,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Busy => "busy",
            Self::Idle => "idle",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::WaitingInput => "waiting_input",
        }
    }

    pub fn ended(self) -> bool {
        matches!(self, Self::Stopped | Self::Failed)
    }
}

/// Why something of the fleet could not be, by its code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fault(pub &'static str);

/// What the program itself said about why it failed. Without it the failure has no known cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    QuotaExhausted,
    LoginRequired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Choice {
    pub label: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Question {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Option<Vec<Choice>>,
    #[serde(rename = "isOther")]
    pub is_other: bool,
    #[serde(rename = "isSecret")]
    pub is_secret: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Asked {
    pub id: String,
    pub questions: Vec<Question>,
}

/// How the process ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ended {
    pub at: String,
    pub code: Option<i32>,
    pub signal: Option<&'static str>,
}

fn flat<S: Serializer>(ended: &Option<Ended>, to: S) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Fields<'a> {
        exit_at: &'a str,
        exit_code: Option<i32>,
        exit_signal: Option<&'static str>,
    }
    let fields = ended.as_ref().map(|ended| Fields {
        exit_at: &ended.at,
        exit_code: ended.code,
        exit_signal: ended.signal,
    });
    fields.serialize(to)
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Status {
    pub id: String,
    pub cli: Cli,
    pub cwd: String,
    pub model: String,
    pub state: State,
    pub started_at: String,
    #[serde(flatten)]
    pub known: Known,
}

/// What a worker may not have, or not yet.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(default)]
pub struct Known {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// With `pid`, tells the process from another that took its number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_started: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase_started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acp_method: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acp_error_code: Option<serde_json::Number>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_error: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_cause: Option<Cause>,
    /// Goes with `error_cause`: always the protocol of the program.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_evidence: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr_category: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub packet_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub packet_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_signal: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_signal_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_signal_order: Option<&'static str>,
    #[serde(flatten, serialize_with = "flat")]
    pub ended: Option<Ended>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_state: Option<&'static str>,
    /// Whether everything that it started is known to be gone. Without it, nobody has looked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_error: Option<&'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub persistence_failed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub questions: Option<Vec<Asked>>,
}

impl Status {
    pub fn to_value(&self) -> Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(fields)) => fields,
            _ => Map::new(),
        }
    }
}
