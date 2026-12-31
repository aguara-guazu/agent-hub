//! Codex: the JSON-RPC of its `app-server`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::activity::{Kind, call};
use crate::claude::texts;
use crate::session::{Heard, Live, Session, Settles, given};
use crate::status::{Cause, Fault, State};

fn cause(error: &Value) -> Option<Cause> {
    // A limit that only asks to go slower has another name.
    (error["codexErrorInfo"] == "usageLimitExceeded").then_some(Cause::QuotaExhausted)
}

impl Session {
    /// Begins a turn. The folder goes with each one.
    pub async fn submit(self: &Arc<Self>, text: &str, limit: Duration) -> Result<(), Fault> {
        let params = {
            let mut live = self.lock();
            live.submitting = true;
            live.says(text);
            let status = &live.status;
            let mut params = json!({
                "threadId": status.known.native_id,
                "input": [{ "type": "text", "text": text }],
                "cwd": status.cwd,
                "model": status.model,
                "approvalPolicy": "never",
                "sandboxPolicy": { "type": "dangerFullAccess" },
            });
            if let Some(effort) = &status.known.effort {
                params["effort"] = json!(effort);
            }
            params
        };
        let begun = self
            .asked("turn/start", &params, Settles::Turn, limit)
            .await;
        self.lock().submitting = false;
        begun.map(|_| ())
    }
}

impl Live {
    /// What it says may have ended the turn before this answer.
    pub fn begins(&mut self, answer: Heard) -> Heard {
        self.submitting = false;
        let answer = answer?;
        let turn = &answer["turn"];
        let id = turn["id"].as_str().filter(|id| !id.is_empty());
        let id = id.ok_or(Fault("fleet_missing_turn_id"))?;
        if !self.is_live() || self.has_completed(id) {
            return Ok(answer);
        }
        self.turn(id);
        self.tell_questions();
        match turn["status"].as_str().unwrap_or_default() {
            "failed" => self.fail(Fault("fleet_turn_failed"), cause(&turn["error"])),
            "completed" | "interrupted" => self.turn_ended(turn),
            _ => (),
        }
        Ok(answer)
    }

    pub fn hear_codex(&mut self, packet: &Value) -> Result<(), Fault> {
        let method = packet["method"].as_str().unwrap_or_default();
        if packet.get("id").is_some() && given(&packet["method"]) {
            if method == "item/tool/requestUserInput" {
                return self.register(packet);
            }
            // Nothing else is granted, whatever the worker was allowed.
            self.write(&json!({
                "id": packet["id"],
                "error": { "code": -32601, "message": "Unsupported fleet client request" },
            }))?;
            self.fail(Fault("fleet_unexpected_server_request"), None);
            return Ok(());
        }
        let params = &packet["params"];
        let thread = params["threadId"].as_str();
        if thread.is_none() || thread != self.native() {
            return Ok(());
        }
        self.see_codex(method, params);
        let turn = &params["turn"];
        match method {
            "serverRequest/resolved" => self.withdraw(&params["requestId"]),
            "turn/started" => {
                let Some(id) = turn["id"].as_str() else {
                    return Ok(());
                };
                let expected = self.submitting || self.current_turn() == Some(id);
                if !self.has_completed(id) && expected {
                    self.turn(id);
                    self.tell_questions();
                }
            }
            "turn/completed" => self.turn_ended(turn),
            "error" if params["willRetry"] == false => {
                self.fail(Fault("fleet_turn_failed"), cause(&params["error"]));
            }
            _ => (),
        }
        Ok(())
    }

    fn turn_ended(&mut self, turn: &Value) {
        let Some(id) = turn["id"]
            .as_str()
            .filter(|id| self.current_turn() == Some(id))
        else {
            return;
        };
        self.complete(id);
        self.clear_questions();
        self.status.known.turn_id = None;
        match turn["status"].as_str().unwrap_or_default() {
            "completed" | "interrupted" => self.publish(State::Idle, None, None),
            "failed" => self.fail(Fault("fleet_turn_failed"), cause(&turn["error"])),
            _ => self.fail(Fault("fleet_invalid_turn_status"), None),
        }
    }

    /// Only the fields that are for the person: never the rest of the packet.
    fn see_codex(&mut self, method: &str, params: &Value) {
        let before = self.record.worked_at;
        self.see_item(method, params);
        let other = |turn: &str| self.current_turn().is_some_and(|current| current != turn);
        if params["turnId"].as_str().is_some_and(other) {
            self.record.worked_at = before;
        }
    }

    fn see_item(&mut self, method: &str, params: &Value) {
        let item = &params["item"];
        let of = |value: &Value| match value {
            Value::Null => None,
            Value::String(text) => Some(text.clone()),
            other => Some(other.to_string()),
        };
        let turn = of(&params["turnId"]).or_else(|| self.current_turn().map(str::to_owned));
        let id = of(&params["itemId"]).or_else(|| of(&item["id"]));
        let key = format!("{}:{}", turn.unwrap_or_default(), id.unwrap_or_default());
        let record = &mut self.record;
        let mut tell = |what: &str, kind: Kind, text: &str, ended: bool| {
            record.stream(&format!("{key}:{what}"), kind, text, ended);
        };
        let delta = params["delta"]
            .as_str()
            .filter(|_| params["itemId"].is_string());
        match (method, delta) {
            ("item/agentMessage/delta", Some(delta)) => tell("text", Kind::Assistant, delta, false),
            ("item/commandExecution/outputDelta", Some(delta)) => {
                tell("output", Kind::Tool, delta, false);
            }
            _ => (),
        }
        let ended = method == "item/completed";
        if !(ended || method == "item/started") || !item["id"].is_string() {
            return;
        }
        let text = |name: &str| item[name].as_str().unwrap_or_default();
        match text("type") {
            "agentMessage" if ended => tell("text", Kind::Assistant, text("text"), true),
            "commandExecution" => {
                tell("command", Kind::Tool, text("command"), true);
                if ended {
                    tell("output", Kind::Tool, text("aggregatedOutput"), true);
                }
            }
            kind @ ("mcpToolCall" | "dynamicToolCall") if item["tool"].is_string() => {
                let (scope, content, block) = match kind {
                    "mcpToolCall" => (&item["server"], &item["result"]["content"], "text"),
                    _ => (&item["namespace"], &item["contentItems"], "inputText"),
                };
                let scope = scope.as_str().map(|scope| format!("{scope}/"));
                let name = format!("{}{}", scope.unwrap_or_default(), text("tool"));
                tell(
                    "call",
                    Kind::Tool,
                    &call(&name, item.get("arguments")),
                    true,
                );
                if ended {
                    tell("result", Kind::Tool, &texts(content, block), true);
                }
            }
            "fileChange" if ended => tell("files", Kind::Tool, &changes(&item["changes"]), true),
            "webSearch" if ended => tell("search", Kind::Tool, &search(item), true),
            _ => (),
        }
    }
}

fn changes(changes: &Value) -> String {
    let told = |change: &Value| {
        let kind = change["kind"]["type"].as_str();
        let kind = kind.filter(|kind| ["add", "delete", "update"].contains(kind))?;
        let (path, diff) = (change["path"].as_str()?, change["diff"].as_str()?);
        Some(format!("{kind} {path}\n{diff}"))
    };
    let changes = changes.as_array().map(Vec::as_slice).unwrap_or_default();
    let told: Vec<String> = changes.iter().filter_map(told).collect();
    told.join("\n")
}

fn search(item: &Value) -> String {
    let action = &item["action"];
    let kind = action["type"].as_str().unwrap_or_default();
    let mut parts = vec![item["query"].as_str()];
    if kind == "search" {
        parts.push(action["query"].as_str());
        let several = action["queries"].as_array().map(Vec::as_slice);
        parts.extend(several.unwrap_or_default().iter().map(Value::as_str));
    }
    if ["openPage", "findInPage"].contains(&kind) {
        parts.push(action["url"].as_str());
    }
    if kind == "findInPage" {
        parts.push(action["pattern"].as_str());
    }
    let mut once: Vec<&str> = Vec::new();
    for part in parts.into_iter().flatten() {
        if !once.contains(&part) {
            once.push(part);
        }
    }
    format!("webSearch {}", once.join("\n"))
}
