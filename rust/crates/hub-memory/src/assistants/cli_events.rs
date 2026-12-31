//! What each terminal client is started with, and what its output says about a turn.

use std::sync::LazyLock;

use hub_js::{JsValue, stringify};
use regress::Regex;
use serde_json::{Value, json};

use super::terminal::TerminalInput;
use crate::error::{Error, Result};
use hub_js::utf16_len;

/// The MCP server of the team of one turn.
#[derive(Clone, Debug)]
pub(super) struct Bridge {
    pub command: String,
    pub args: Vec<String>,
}

fn refused(status: u16, message: impl Into<String>) -> Error {
    hub_contracts::ContractError::new(status, message.into()).into()
}

pub(super) fn is_kiro_v3(session: Option<&str>) -> bool {
    // The engine before v3 gives bare UUIDs.
    session.is_some_and(|session| session.starts_with("sess_"))
}

fn quoted(value: impl Into<Value>) -> String {
    value.into().to_string()
}

pub(super) struct Invocation {
    pub args: Vec<String>,
    pub prompt: String,
}

/// The arguments of a turn that needs no file of configuration. `structured` says whether the
/// client was given the schema, which otherwise goes in the prompt.
pub(super) fn invocation(input: &TerminalInput, team: Option<&Bridge>) -> Invocation {
    let (model, effort, session) = (&input.model, &input.effort, input.session.as_deref());
    let mut args: Vec<String> = Vec::new();
    let mut add = |words: &[&str]| args.extend(words.iter().map(|word| (*word).to_owned()));
    let mut structured = false;
    let cwd = input.cwd.to_string_lossy();
    match input.provider.as_str() {
        "claude_code" => {
            let named = |name: &&String| {
                (1..=128).contains(&name.len())
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            };
            let tools = input.read_tools.iter().filter(named);
            let mut allowed: Vec<String> = tools.map(|name| format!("mcp__hub__{name}")).collect();
            if let Some(team) = team {
                let server = json!({ "type": "stdio", "command": team.command, "args": team.args, "env": bridge_env() });
                add(&[
                    "--mcp-config",
                    &json!({ "mcpServers": { "resident_team": server } }).to_string(),
                ]);
                allowed.push("mcp__resident_team__team".to_owned());
            }
            add(&[
                "--print",
                "--output-format",
                "stream-json",
                "--verbose",
                "--model",
                model,
            ]);
            if !allowed.is_empty() {
                add(&["--allowedTools", &allowed.join(",")]);
            }
            // The client takes draft-07, and the declaration of the dialect is of another.
            let mut schema = input.schema.clone();
            if let JsValue::Object(entries) = &mut schema {
                let dialect = JsValue::from(&json!("https://json-schema.org/draft/2020-12/schema"));
                entries
                    .retain(|(key, value)| key.to_string_lossy() != "$schema" || *value != dialect);
            }
            add(&["--json-schema", &stringify(&schema)]);
            structured = true;
            if !effort.is_empty() {
                add(&["--effort", effort]);
            }
            if let Some(session) = session {
                add(&["--resume", session]);
            }
        }
        "codex_cli" => {
            add(&["exec"]);
            if session.is_some() {
                add(&["resume"]);
            }
            add(&["--skip-git-repo-check", "--json", "--model", model]);
            if !effort.is_empty() {
                add(&[
                    "-c",
                    &format!("model_reasoning_effort={}", quoted(effort.as_str())),
                ]);
            }
            if let Some(team) = team {
                add(&[
                    "-c",
                    &format!(
                        "mcp_servers.resident_team.command={}",
                        quoted(team.command.as_str())
                    ),
                    "-c",
                    &format!(
                        "mcp_servers.resident_team.args={}",
                        quoted(team.args.clone())
                    ),
                    "-c",
                    "mcp_servers.resident_team.tools.team.approval_mode=\"approve\"",
                    "-c",
                    "mcp_servers.resident_team.env.ELECTRON_RUN_AS_NODE=\"1\"",
                ]);
            }
            if let Some(session) = session {
                add(&[session]);
            }
            add(&["-"]);
        }
        "kiro" if team.is_some() => {
            // A conversation begun with the v3 engine continues on it.
            if is_kiro_v3(session) {
                add(&["acp", "--agent-engine", "v3"]);
            } else {
                add(&["acp", "--agent-engine", "v2", "--model", model]);
                add(&["--trust-tools", "@resident_team/team"]);
                if !effort.is_empty() {
                    add(&["--effort", effort]);
                }
            }
        }
        "kiro" => {
            add(&[
                "chat",
                "--no-interactive",
                "--output-format",
                "stream-json",
                "--model",
                model,
            ]);
            if !effort.is_empty() {
                add(&["--effort", effort]);
            }
            if let Some(session) = session {
                add(&["--resume-id", session]);
            }
        }
        _ => {
            add(&["run", "--dir", &cwd, "--format", "json", "--model", model]);
            if !effort.is_empty() {
                add(&["--variant", effort]);
            }
            if let Some(session) = session {
                add(&["--session", session]);
            }
        }
    }
    let prompt = match structured {
        true => input.prompt.clone(),
        false => format!(
            "{}\n\nAl terminar, devolvé la respuesta final en JSON con este esquema:\n{}",
            input.prompt,
            stringify(&input.schema)
        ),
    };
    Invocation { args, prompt }
}

pub(super) fn bridge_env() -> Value {
    json!({ "ELECTRON_RUN_AS_NODE": "1" })
}

fn pattern(source: &str, flags: &str) -> Option<Regex> {
    Regex::with_flags(source, flags).ok()
}

/// `JSON.parse` of what a client writes: unpaired surrogates and deep nesting are accepted.
fn read(text: &str) -> Option<Value> {
    hub_js::parse(text).ok().map(|value| value.to_serde())
}

/// `util.stripVTControlCharacters`.
pub(super) fn plain(text: &str) -> String {
    static CONTROLS: LazyLock<Option<Regex>> = LazyLock::new(|| {
        pattern(
            r"[\u001B\u009B][\[\]()#;?]*(?:(?:(?:(?:;[-a-zA-Z\d\/#&.:=?%@~_]+)*|[a-zA-Z\d]+(?:;[-a-zA-Z\d\/#&.:=?%@~_]*)*)?(?:\u0007|\u001B\u005C|\u009C))|(?:(?:\d{1,4}(?:;\d{0,4})*)?[\dA-PR-TZcf-nq-uy=><~]))",
            "",
        )
    });
    let mut kept = String::with_capacity(text.len());
    let mut from = 0;
    for found in CONTROLS.iter().flat_map(|p| p.find_iter(text)) {
        kept.push_str(text.get(from..found.start()).unwrap_or_default());
        from = found.end();
    }
    kept.push_str(text.get(from..).unwrap_or_default());
    kept
}

/// `String(value ?? '')`, for what a client writes about a failure.
fn told(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(told).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_owned(),
        other => other.to_string(),
    }
}

fn tokens(value: &Value) -> f64 {
    value.as_f64().filter(|n| *n >= 0.0).unwrap_or_default()
}

pub(super) fn valid_session(session: &str) -> bool {
    let mut letters = session.chars();
    letters.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && session.len() <= 128
        && letters.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The selector `id` that a conversation of Kiro offers: what it has now and what it may take.
fn kiro_option<'a>(offered: &'a Value, id: &str) -> Option<(&'a Value, Vec<&'a str>)> {
    let found = offered
        .as_array()?
        .iter()
        .find(|option| option["id"] == id)?;
    let options = found["options"].as_array()?;
    let values = options.iter().filter_map(|item| item["value"].as_str());
    let values = values.filter(|value| !value.is_empty()).collect();
    Some((&found["currentValue"], values))
}

/// What the output of a client has said of a turn.
pub(super) struct Reading {
    provider: String,
    model: String,
    effort: String,
    cwd: String,
    prompt: String,
    requested: Option<String>,
    /// Kiro speaks its protocol when it has a team.
    bridge: Option<Bridge>,
    pub session: Option<String>,
    pub value: Option<Value>,
    text: String,
    /// Of `text`, as JavaScript counts it.
    text_length: usize,
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub completed: bool,
    pub started: bool,
    pub failed: bool,
    pub login_expired: bool,
    pub diagnostic: String,
    /// Lines for the program, which the caller sends and empties.
    pub replies: Vec<Value>,
    /// The turn is over and the program may linger.
    pub finished: bool,
    /// The program has to be ended now.
    pub ended: bool,
}

impl Reading {
    pub fn new(input: &TerminalInput, prompt: String, team: Option<Bridge>) -> Self {
        Self {
            provider: input.provider.clone(),
            model: input.model.clone(),
            effort: input.effort.clone(),
            cwd: input.cwd.to_string_lossy().into_owned(),
            prompt,
            requested: input.session.clone(),
            bridge: team.filter(|_| input.provider == "kiro"),
            session: None,
            value: None,
            text: String::new(),
            text_length: 0,
            input_tokens: 0.0,
            output_tokens: 0.0,
            completed: false,
            started: false,
            failed: false,
            login_expired: false,
            diagnostic: String::new(),
            replies: Vec::new(),
            finished: false,
            ended: false,
        }
    }

    pub fn speaks_acp(&self) -> bool {
        self.bridge.is_some()
    }

    pub fn rpc(&mut self, id: u8, method: &str, params: Value) {
        self.replies
            .push(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    }

    fn observe(&mut self, seen: &Value) -> Result<()> {
        if seen.is_null() {
            return Ok(());
        }
        let session = seen.as_str().filter(|session| {
            valid_session(session)
                && self
                    .session
                    .as_deref()
                    .is_none_or(|known| known == *session)
                && self
                    .requested
                    .as_deref()
                    .is_none_or(|asked| asked == *session)
        });
        let Some(session) = session else {
            return Err(refused(
                502,
                "La CLI devolvió una sesión distinta de la solicitada.",
            ));
        };
        self.session = Some(session.to_owned());
        Ok(())
    }

    fn complain(&mut self, what: &str) {
        self.diagnostic.push('\n');
        self.diagnostic.push_str(what);
    }

    pub fn line(&mut self, line: &str) -> Result<()> {
        // Startup notices, hooks and progress share the output.
        let Some(event) = read(&plain(line)) else {
            return Ok(());
        };
        if self.bridge.is_some() && event["jsonrpc"] == "2.0" {
            return self.acp(&event);
        }
        let Some(kind) = event["type"].as_str() else {
            return Ok(());
        };
        match self.provider.as_str() {
            "claude_code" => self.claude(kind, &event),
            "codex_cli" => self.codex(kind, &event),
            "kiro" => self.kiro(kind, &event),
            _ => self.opencode(kind, &event),
        }
    }

    fn claude(&mut self, kind: &str, event: &Value) -> Result<()> {
        if kind == "assistant" || kind == "user" {
            self.started = true;
        }
        if kind == "assistant" && event["error"] == "authentication_failed" {
            self.login_expired = true;
        }
        if kind != "result" {
            return Ok(());
        }
        self.finished = true;
        if crate::data::truthy(Some(&JsValue::from(&event["is_error"])))
            || event["subtype"] != "success"
        {
            self.failed = true;
            let parts = ["subtype", "result", "errors"].map(|name| told(&event[name]));
            self.complain(&parts.join("\n"));
            return Ok(());
        }
        self.observe(&event["session_id"])?;
        self.completed = true;
        self.value = event.get("structured_output").cloned();
        self.retell(event["result"].as_str().unwrap_or_default());
        let usage = &event["usage"];
        self.input_tokens = [
            "input_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ]
        .iter()
        .map(|name| tokens(&usage[*name]))
        .sum();
        self.output_tokens = tokens(&usage["output_tokens"]);
        Ok(())
    }

    fn codex(&mut self, kind: &str, event: &Value) -> Result<()> {
        if kind == "thread.started" {
            self.observe(&event["thread_id"])?;
        }
        if matches!(kind, "turn.started" | "item.started" | "item.completed") {
            self.started = true;
        }
        let item = &event["item"];
        if kind == "item.completed"
            && item["type"] == "agent_message"
            && let Some(text) = item["text"].as_str()
        {
            self.retell(text);
        }
        match kind {
            "turn.completed" => {
                self.completed = true;
                self.input_tokens = tokens(&event["usage"]["input_tokens"]);
                self.output_tokens = tokens(&event["usage"]["output_tokens"]);
                self.finished = true;
            }
            // An error of the stream that is retried can be followed by a turn that succeeds.
            "turn.failed" => {
                self.failed = true;
                self.complain(&told(&event["error"]["message"]));
                self.finished = true;
            }
            "error" => self.complain(&told(&event["message"])),
            _ => {}
        }
        Ok(())
    }

    fn kiro(&mut self, kind: &str, event: &Value) -> Result<()> {
        let data = &event["data"];
        if kind == "runError" {
            self.failed = true;
            self.complain(&told(&data["message"]));
            self.finished = true;
            return Ok(());
        }
        if matches!(kind, "runStarted" | "sessionUpdate" | "toolCall") {
            self.started = true;
        }
        self.observe(&data["sessionId"])?;
        if kind != "runFinished" {
            return Ok(());
        }
        self.finished = true;
        self.completed = data["status"] == "success"
            && data["stopReason"] == "end_turn"
            && !crate::data::truthy(Some(&JsValue::from(&data["finalTextTruncated"])));
        self.retell(data["finalText"].as_str().unwrap_or_default());
        Ok(())
    }

    fn opencode(&mut self, kind: &str, event: &Value) -> Result<()> {
        self.observe(&event["sessionID"])?;
        if kind == "error" {
            self.failed = true;
            self.complain(&told(&event["error"]["data"]["message"]));
            self.finished = true;
            return Ok(());
        }
        if matches!(kind, "step_start" | "tool_use" | "text") {
            self.started = true;
        }
        if kind == "step_start" {
            self.retell("");
            self.completed = false;
        }
        let part = &event["part"];
        if kind == "text"
            && let Some(text) = part["text"].as_str()
        {
            self.tell(text);
        }
        if kind != "step_finish" {
            return Ok(());
        }
        let used = &part["tokens"];
        self.input_tokens += tokens(&used["input"])
            + tokens(&used["cache"]["read"])
            + tokens(&used["cache"]["write"]);
        self.output_tokens += tokens(&used["output"]);
        self.completed = part["reason"] == "stop";
        if self.completed {
            self.finished = true;
        }
        Ok(())
    }

    /// The grant of a permission: only the tool of the team, once, during the turn.
    fn permission(&mut self, event: &Value) {
        let id = event["id"].clone();
        if event["method"] != "session/request_permission" {
            let error = json!({ "code": -32601, "message": "Unsupported client request" });
            self.replies
                .push(json!({ "jsonrpc": "2.0", "id": id, "error": error }));
            return;
        }
        // Kiro resolves the identity of the tool. Titles and inputs are no evidence of it.
        let params = &event["params"];
        let meta = &params["_meta"];
        let envelope = &meta["kiro"]["mcpTool"];
        let identity = if envelope["version"] == 1 {
            Some(&envelope["identity"])
        } else {
            let old = !is_kiro_v3(self.session.as_deref());
            old.then(|| &meta["mcpToolIdentity"])
        };
        let authorized = self.started
            && self.session.as_deref() == params["sessionId"].as_str()
            && identity.is_some_and(|tool| {
                tool["serverName"] == "resident_team" && tool["toolName"] == "team"
            });
        let options = params["options"].as_array().filter(|_| authorized);
        let option = options.and_then(|options| {
            options
                .iter()
                .find(|o| o["kind"] == "allow_once" && o["optionId"].is_string())
        });
        let outcome = match option {
            Some(option) => json!({ "outcome": "selected", "optionId": option["optionId"] }),
            None => json!({ "outcome": "cancelled" }),
        };
        self.replies
            .push(json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome } }));
    }

    fn acp(&mut self, event: &Value) -> Result<()> {
        if event.get("id").is_some() && event["method"].is_string() {
            self.permission(event);
            return Ok(());
        }
        if event["method"] == "session/update" {
            let params = &event["params"];
            let update = &params["update"];
            if !self.started
                || self.session.is_none()
                || params["sessionId"].as_str() != self.session.as_deref()
            {
                return Ok(());
            }
            if update["sessionUpdate"] == "tool_call" {
                self.retell("");
            }
            if update["sessionUpdate"] == "agent_message_chunk"
                && update["content"]["type"] == "text"
            {
                self.tell(&told(&update["content"]["text"]));
            }
            return Ok(());
        }
        let Some(id) = event["id"].as_u64().filter(|_| event["method"].is_null()) else {
            return Ok(());
        };
        if !event["error"].is_null() {
            self.diagnostic = told(&event["error"]["message"]);
            self.failed = true;
            self.ended = true;
            return Ok(());
        }
        let result = &event["result"];
        match id {
            0 => self.open(result),
            1..=3 => self.configure(id, result),
            4 => {
                self.completed = result["stopReason"] == "end_turn";
                let usage = &result["usage"];
                if usage.is_object() {
                    self.input_tokens = tokens(&usage["inputTokens"]);
                    self.output_tokens = tokens(&usage["outputTokens"]);
                }
                self.ended = true;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn open(&mut self, result: &Value) -> Result<()> {
        let requested = self.requested.clone();
        let loads = &result["agentCapabilities"]["loadSession"];
        if requested.is_some() && !crate::data::truthy(Some(&JsValue::from(loads))) {
            return Err(refused(409, "Kiro no admite reanudar esta sesión."));
        }
        let Some(bridge) = self.bridge.clone() else {
            return Ok(());
        };
        let server = json!({
            "name": "resident_team", "command": bridge.command, "args": bridge.args,
            "env": [{ "name": "ELECTRON_RUN_AS_NODE", "value": "1" }],
        });
        let mut params = json!({ "cwd": self.cwd });
        let method = match requested {
            Some(session) => {
                params["sessionId"] = json!(session);
                "session/load"
            }
            None => "session/new",
        };
        params["mcpServers"] = json!([server]);
        self.rpc(1, method, params);
        Ok(())
    }

    /// Sets the model and the effort the engine of v3 takes by the conversation, then asks.
    fn configure(&mut self, id: u64, result: &Value) -> Result<()> {
        if id == 1 {
            let given = result.get("sessionId").filter(|s| !s.is_null()).cloned();
            let given = given.unwrap_or_else(|| json!(self.requested));
            self.observe(&given)?;
            if self.session.is_none() {
                return Err(refused(502, "Kiro no devolvió una sesión."));
            }
        }
        let session = self.session.clone();
        if is_kiro_v3(session.as_deref()) {
            let wanted = [
                (2, "model", self.model.clone()),
                (3, "effortLevel", self.effort.clone()),
            ];
            for (request, key, expected) in wanted {
                if expected.is_empty() {
                    continue;
                }
                let option = kiro_option(&result["configOptions"], key);
                if option.as_ref().is_some_and(|(now, _)| **now == *expected) {
                    continue;
                }
                let offered = option.is_some_and(|(_, values)| values.contains(&expected.as_str()));
                if id >= u64::from(request) || !offered {
                    return Err(refused(409, "Kiro no ofrece el modelo o esfuerzo elegido."));
                }
                let params = json!({ "sessionId": session, "configId": key, "value": expected });
                self.rpc(request, "session/set_config_option", params);
                return Ok(());
            }
        }
        self.started = true;
        let params =
            json!({ "sessionId": session, "prompt": [{ "type": "text", "text": self.prompt }] });
        self.rpc(4, "session/prompt", params);
        Ok(())
    }

    fn retell(&mut self, text: &str) {
        self.text.clear();
        self.text_length = 0;
        self.tell(text);
    }

    fn tell(&mut self, text: &str) {
        self.text.push_str(text);
        self.text_length += utf16_len(text);
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn text_length(&self) -> usize {
        self.text_length
    }
}

/// The answer a client wrote as text: JSON, alone or in its last fence.
pub(super) fn answer_from_text(text: &str, schema: &JsValue) -> Result<Value> {
    static FENCE: LazyLock<Option<Regex>> =
        LazyLock::new(|| pattern(r"```(?:json)?[ \t]*\r?\n([\s\S]*?)\r?\n```", "gi"));
    let trimmed = super::trimmed(text);
    let fenced = FENCE
        .iter()
        .flat_map(|p| p.find_iter(trimmed))
        .last()
        .and_then(|found| found.group(1))
        .and_then(|range| trimmed.get(range));
    if let Some(value) = read(fenced.unwrap_or(trimmed)) {
        return Ok(value);
    }
    // Some models answer in prose after using tools. Only a conversation accepts that.
    let schema = schema.to_serde();
    let prose = !trimmed.is_empty()
        && fenced.is_none()
        && !trimmed.starts_with(['[', '{', '`'])
        && schema["type"] == "object"
        && schema["required"] == json!(["reply"]);
    if prose {
        return Ok(json!({ "reply": trimmed }));
    }
    let message = "La terminal del asistente devolvió una respuesta que no se pudo leer como JSON.";
    Err(refused(502, message))
}
