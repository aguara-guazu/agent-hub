//! Why a program failed. What it wrote can hold evidence or a credential: it is only classified.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_js::{JsValue, stringify};
use hub_memory::ai::CLAUDE_LOGIN_EXPIRED;
use hub_memory::clis::Cli;
use hub_memory::data::{same, truthy};
use regress::Regex;

pub fn label(cli: Cli) -> &'static str {
    match cli {
        Cli::ClaudeCode => "Claude Code",
        Cli::Codex => "Codex",
        Cli::Kiro => "Kiro CLI",
    }
}

pub fn refused(status: u16, message: impl Into<String>) -> ContractError {
    ContractError::new(status, message.into())
}

/// It may pass by itself. `code` is for whoever schedules it again.
pub fn transient(message: impl Into<String>, code: Option<&str>) -> ContractError {
    let mut error = ContractError::new(503, message.into());
    error.transient = true;
    error.code = code.map(str::to_owned);
    error
}

pub fn matches(pattern: &LazyLock<Option<Regex>>, text: &str) -> bool {
    pattern.as_ref().is_some_and(|it| it.find(text).is_some())
}

macro_rules! said {
    ($($name:ident = $source:literal;)*) => {$(
        static $name: std::sync::LazyLock<Option<regress::Regex>> =
            std::sync::LazyLock::new(|| regress::Regex::with_flags($source, "i").ok());
    )*};
}
pub(crate) use said;

said! {
    GIT_BASH = r"git-bash|CLAUDE_CODE_GIT_BASH_PATH";
    // A usage limit puts the work off until its window starts again. The rest is only tried again.
    QUOTA = r"rate.?limit|hit.{0,30}limit|usage limit|quota.{0,30}(?:exceed|exhaust)|too many requests|\b429\b";
    BUSY = r"overload|temporar|\b50[0234]\b|ECONNRESET|timed? ?out";
    ACCESS = r"log.?in|sign.?in|auth|credential|api.?key|\b40[123]\b|unauthorized|forbidden";
    MODEL = r"model|not found|not support|unknown (?:option|argument)|unexpected argument";
}

fn is(event: &JsValue, key: &str, value: &str) -> bool {
    same(event.get(key), Some(&JsValue::String(value.into())))
}

/// What Claude Code tells at the end of a run, and nothing of the way.
pub fn is_result(event: &JsValue) -> bool {
    !truthy(event.get("type")) || is(event, "type", "result")
}

/// The events of `stream-json`, and any other text among them.
pub fn claude_stream(output: &str) -> (Vec<JsValue>, Vec<&str>) {
    let (mut events, mut text) = (Vec::new(), Vec::new());
    for line in output.split('\n') {
        match hub_js::parse(line) {
            Ok(event @ (JsValue::Object(_) | JsValue::Array(_))) => events.push(event),
            _ if !line.trim().is_empty() => text.push(line),
            _ => {}
        }
    }
    (events, text)
}

pub fn failure(cli: Cli, output: &str) -> ContractError {
    let label = label(cli);
    let mut output = output.to_owned();
    if cli == Cli::ClaudeCode {
        let (events, text) = claude_stream(&output);
        let expired = |event: &JsValue| {
            is(event, "type", "assistant") && is(event, "error", "authentication_failed")
        };
        if events.iter().any(expired) {
            return ContractError::coded(409, CLAUDE_LOGIN_EXPIRED, "login_required");
        }
        let told = events.iter().filter(|event| is_result(event));
        let lines = text.into_iter().map(str::to_owned);
        output = lines
            .chain(told.map(stringify))
            .collect::<Vec<_>>()
            .join("\n");
    }
    let again =
        format!("{label} alcanzó un límite de uso o no respondió. Se reintentará automáticamente.");
    if matches(&GIT_BASH, &output) {
        let message = format!(
            "{label} necesita Git para Windows (Git Bash). Instálelo o defina la variable \
             CLAUDE_CODE_GIT_BASH_PATH con la ruta de bash.exe."
        );
        return refused(409, message);
    }
    if matches(&QUOTA, &output) {
        return transient(again, Some("quota_exhausted"));
    }
    if matches(&BUSY, &output) {
        return transient(again, Some("transient"));
    }
    if matches(&ACCESS, &output) {
        let message = format!(
            "{label} requiere acceso a la cuenta. Revisá su inicio de sesión y la autenticación \
             admitida en modo no interactivo."
        );
        return refused(409, message);
    }
    if matches(&MODEL, &output) {
        let message = format!(
            "{label} no admite el modelo o las opciones de extracción. Actualizá la CLI y \
             verificá el modelo en Ajustes."
        );
        return refused(409, message);
    }
    let message = format!(
        "{label} no completó la extracción. Revisá su instalación, cuenta y modelo desde Ajustes."
    );
    refused(502, message)
}
