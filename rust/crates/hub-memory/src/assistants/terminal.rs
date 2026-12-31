//! A turn of an assistant in the terminal client of the person.

use std::path::PathBuf;
use std::sync::Arc;

use hub_js::JsValue;

use crate::cancel::Cancel;
use crate::error::Error;
use crate::module::Reply;

/// Whether an answer is what the turn asked for.
pub type Accepts = Arc<dyn Fn(&JsValue) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct TerminalInput {
    /// `claude_code`, `codex_cli`, `kiro` or `opencode`.
    pub provider: String,
    pub model: String,
    pub effort: String,
    pub cwd: PathBuf,
    pub prompt: String,
    /// The JSON Schema of the answer.
    pub schema: JsValue,
    pub accepts: Accepts,
    /// The conversation of the program to continue.
    pub session: Option<String>,
    /// Added to the environment of the program.
    pub env: Vec<(String, String)>,
    /// Names of the Hub tools that only read, as the client has them in this turn.
    pub read_tools: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TerminalAnswer {
    pub value: JsValue,
    pub session: Option<String>,
    pub input_tokens: f64,
    pub output_tokens: f64,
}

pub trait Terminal: Send + Sync {
    fn run<'a>(
        &'a self,
        input: TerminalInput,
        cancel: &'a Cancel,
    ) -> Reply<'a, TerminalAnswer, Error>;
}
