//! What the clock of the scheduler asks of the rest of the Hub.

use hub_js::JsValue;

use crate::agents::runtime::Process;
use crate::ai::Extraction;
use crate::cancel::Cancel;
use crate::error::Error;
use crate::module::Reply;

/// Who would answer a synthesis.
#[derive(Clone, Debug)]
pub struct Engine {
    /// `None` for a provider that is not a command line program.
    pub cli: Option<String>,
    pub model: String,
}

#[derive(Clone, Debug)]
pub struct Synthesized {
    pub value: JsValue,
    pub model: String,
    pub input_tokens: f64,
    pub output_tokens: f64,
}

/// Why a synthesis gave nothing.
#[derive(Clone, Debug, Default)]
pub struct SynthesisFailure {
    pub quota_exhausted: bool,
}

/// Model access of the synthesis phase, without tools.
pub trait Synthesizer: Send + Sync {
    /// `None` when no engine is configured or remote processing is off.
    fn engine(&self) -> Reply<'_, Option<Engine>, Error>;

    fn run<'a>(
        &'a self,
        asked: &'a Extraction,
        cancel: &'a Cancel,
    ) -> Reply<'a, Synthesized, SynthesisFailure>;
}

/// What the accounts of a program have left.
#[derive(Clone, Debug, Default)]
pub struct Usability {
    /// `available`, `low`, `cooldown`, `exhausted` or `unknown`.
    pub status: String,
    /// When each window of the pools starts again.
    pub resets: Vec<String>,
    pub binding_ids: Vec<String>,
    pub pool_ids: Vec<String>,
    /// The source of the first pool.
    pub adapter: Option<String>,
}

pub trait Quota: Send + Sync {
    fn for_program<'a>(&'a self, cli: &'a str, model: &'a str) -> Reply<'a, Usability, Error>;
}

/// The processes of this computer, for what a previous start left behind.
pub trait Processes: Send + Sync {
    fn inspect(&self, pid: u32) -> Reply<'_, Process, Error>;

    /// `force` kills instead of asking to end; `group` signals the group of the process.
    fn signal(&self, pid: u32, force: bool, group: bool);

    /// Pids working inside `directory`; `None` when they cannot be listed.
    fn holders<'a>(&'a self, directory: &'a str) -> Reply<'a, Option<Vec<u32>>, Error>;
}

/// Who is told of the changes of the runs.
pub trait RunEvents: Send + Sync {
    /// `schedule.changed`, `run.persisted`, `run.finished` or `runs.changed`.
    fn emitted(&self, name: &str, payload: JsValue);
}
