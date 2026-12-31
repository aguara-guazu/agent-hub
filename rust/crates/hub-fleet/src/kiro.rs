//! Kiro: the Agent Client Protocol, with what its v3 engine adds. That engine takes its model and
//! its effort as settings of each conversation, and asks its client for each tool even when it was
//! started to trust all of them.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::time::timeout;
use uuid::Uuid;

use crate::activity::{Kind, call};
use crate::fleet::KiroInfo;
use crate::moment;
use crate::session::{Heard, Live, Session, Settles, given};
use crate::status::{Fault, State};

pub const V3_ARGUMENTS: [&str; 2] = ["acp", "--agent-engine=v3"];
const MODEL: &str = "model";
const EFFORT: &str = "effortLevel";
/// It works without stopping for the person, which is not the same as trusting its tools.
const AUTOPILOT: &str = "autopilot";
const OPENING: Duration = Duration::from_secs(60);
const CATALOG: Duration = Duration::from_secs(8);
const NEEDS_LOGIN: i64 = -32000;

const STOPS: [&str; 5] = [
    "end_turn",
    "cancelled",
    "max_tokens",
    "max_turn_requests",
    "refusal",
];

/// Whether the v3 engine began the conversation: the one before it gives bare UUIDs.
pub fn is_v3(conversation: &str) -> bool {
    conversation.starts_with("sess_")
}

/// The selector `id` of what a conversation offers.
fn option<'a>(offered: &'a Value, id: &str) -> Option<&'a Value> {
    let offered = offered.as_array()?.iter().find(|option| option["id"] == id);
    offered.filter(|option| option["options"].is_array())
}

fn values(option: &Value) -> impl Iterator<Item = &str> {
    let options = option["options"].as_array().map(Vec::as_slice);
    let values = options.unwrap_or_default().iter();
    let values = values.filter_map(|item| item["value"].as_str());
    values.filter(|value| !value.is_empty())
}

fn has_models(offered: &Value) -> bool {
    option(offered, MODEL).is_some_and(|models| values(models).next().is_some())
}

impl Live {
    pub fn refused_by_kiro(&mut self, error: &Value) -> Fault {
        if let Value::Number(code) = &error["code"] {
            self.status.known.acp_error_code = Some(code.clone());
        }
        if !self.own.trusts || error["code"].as_i64() != Some(NEEDS_LOGIN) {
            return Fault("fleet_rpc_error");
        }
        Fault(match self.status.known.phase {
            Some("session/load") => "fleet_kiro_auth_required_load",
            _ => "fleet_kiro_auth_required",
        })
    }

    pub fn hear_kiro(&mut self, packet: &Value) -> Result<(), Fault> {
        let method = packet["method"].as_str().unwrap_or_default();
        let params = &packet["params"];
        let session = params["sessionId"].as_str();
        let own = session.is_some() && session == self.native();
        if packet.get("id").is_some() && given(&packet["method"]) {
            return self.permit(packet, own);
        }
        let update = &params["update"];
        let offered = &update["configOptions"];
        if method == "session/update"
            && update["sessionUpdate"] == "config_option_update"
            && has_models(offered)
            && let (Some(known), Some(session)) = (&mut self.own.offered, session)
        {
            known.insert(session.to_owned(), offered.clone());
            if own {
                self.is_ready();
            }
        }
        if method == "session/update" && own {
            self.see_kiro(update);
        }
        Ok(())
    }

    /// Kiro's own client grants each tool of a session that trusts them; so does the hub, once and
    /// only for its own, without leaving a rule in the settings of the person.
    fn permit(&mut self, packet: &Value, own: bool) -> Result<(), Fault> {
        let id = &packet["id"];
        let method = packet["method"].as_str().unwrap_or_default();
        if method == "session/request_permission" {
            let options = packet["params"]["options"].as_array();
            let once =
                |option: &&Value| option["kind"] == "allow_once" && option["optionId"].is_string();
            let allowed = options.and_then(|options| options.iter().find(once));
            let allowed = allowed.filter(|_| self.own.trusts && own);
            let outcome = match allowed {
                Some(option) => json!({ "outcome": "selected", "optionId": option["optionId"] }),
                None => json!({ "outcome": "cancelled" }),
            };
            return self
                .write(&json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome } }));
        }
        self.write(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": "Unsupported fleet client request" },
        }))?;
        // The optional ones begin with `_`; no other was offered by this client.
        if !method.starts_with('_') {
            self.fail(Fault("fleet_unexpected_server_request"), None);
        }
        Ok(())
    }

    fn see_kiro(&mut self, update: &Value) {
        let Some(turn) = self.current_turn().map(str::to_owned) else {
            return;
        };
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let tool = text(&update["toolCallId"]);
        match (kind, tool) {
            ("session_info_update", _) => {
                self.own.told += 1;
                let info = KiroInfo {
                    id: self.status.id.clone(),
                    conversation: self.native().unwrap_or_default().to_owned(),
                    model: self.status.model.clone(),
                    update: update.clone(),
                    seq: self.own.told,
                    at: moment::now(),
                };
                self.told_by_kiro(info);
            }
            ("agent_message_chunk", _) if update["content"]["type"] == "text" => {
                let key = format!("kiro:{turn}:text:{}", self.own.segment);
                let text = update["content"]["text"].as_str().unwrap_or_default();
                self.record.stream(&key, Kind::Assistant, text, false);
            }
            ("tool_call", Some(tool)) => {
                self.own.segment += 1;
                self.record.settle();
                let title = update["title"].as_str().unwrap_or("tool");
                let told = call(title, update.get("rawInput"));
                let key = format!("kiro:{turn}:call:{tool}");
                self.record.stream(&key, Kind::Tool, &told, true);
            }
            ("tool_call_update", Some(tool)) => {
                let ended = ["completed", "failed"];
                let ended = update["status"]
                    .as_str()
                    .is_some_and(|it| ended.contains(&it));
                // Only what is text: the rest was in the call.
                let blocks = update["content"].as_array().filter(|_| ended);
                let texts = blocks.map(Vec::as_slice).unwrap_or_default().iter();
                let texts = texts.filter(|block| {
                    block["type"] == "content" && block["content"]["type"] == "text"
                });
                let texts: Vec<&str> = texts
                    .filter_map(|block| block["content"]["text"].as_str())
                    .collect();
                let key = format!("kiro:{turn}:result:{tool}");
                self.record
                    .stream(&key, Kind::Tool, &texts.join("\n"), true);
            }
            _ => (),
        }
    }

    /// Its answer comes when the turn ends, and only it can tell that the worker is free.
    pub fn tell_kiro(&mut self, text: &str) -> Result<(), Fault> {
        let turn = Uuid::new_v4().to_string();
        self.turn(&turn);
        self.phase("session/prompt");
        self.own.segment = 0;
        self.says(text);
        let mut params = json!({
            "sessionId": self.status.known.native_id,
            "prompt": [{ "type": "text", "text": text }],
        });
        if self.own.trusts {
            params["_meta"] = json!({ "kiro": { "contextBreakdown": "summary" } });
        }
        self.request("session/prompt", &params, Settles::Prompt(turn))?;
        self.publish(State::Busy, None, None);
        Ok(())
    }

    pub fn ends(&mut self, turn: &str, answer: &Heard) {
        if !self.is_live() || self.current_turn() != Some(turn) {
            return;
        }
        match answer {
            Ok(result) => {
                self.status.known.turn_id = None;
                let reason = result["stopReason"].as_str();
                let known = STOPS.into_iter().find(|stop| reason == Some(stop));
                self.status.known.stop_reason = Some(known.unwrap_or("unknown"));
                let odd = known
                    .is_none()
                    .then_some(Fault("fleet_unknown_stop_reason"));
                self.publish(State::Idle, odd, None);
            }
            Err(code @ Fault("fleet_rpc_error")) => {
                self.status.known.turn_id = None;
                self.publish(State::Idle, Some(*code), None);
            }
            Err(code) => self.fail(*code, None),
        }
    }
}

pub(crate) struct Opening<'a> {
    pub prompt: &'a str,
    pub effort: Option<&'a str>,
    /// The conversation that goes on.
    pub resumes: Option<&'a str>,
    /// Without telling it anything.
    pub silent: bool,
}

impl Session {
    pub(crate) async fn open_kiro(self: &Arc<Self>, how: Opening<'_>) -> Result<(), Fault> {
        let limit = self.shared.timing.request();
        self.lock().phase("initialize");
        let params = json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": { "readTextFile": false, "writeTextFile": false },
                "terminal": false,
            },
            "clientInfo": { "name": "agent-hub-fleet", "version": "1" },
        });
        let able = self.ask("initialize", &params, limit).await?;
        let loads = given(&able["agentCapabilities"]["loadSession"]);
        if how.resumes.is_some() && !loads {
            return Err(Fault("fleet_resume_unsupported"));
        }
        let (cwd, v3) = {
            let mut live = self.lock();
            live.own.offered = live.own.trusts.then(HashMap::new);
            live.phase(match how.resumes {
                Some(_) => "session/load",
                None => "session/new",
            });
            (live.status.cwd.clone(), live.own.trusts)
        };
        // The servers of its own settings, the hub among them, are enough.
        let mut params = json!({ "cwd": cwd, "mcpServers": [] });
        let opened = match how.resumes {
            Some(session) => {
                params["sessionId"] = json!(session);
                self.ask("session/load", &params, OPENING).await?
            }
            None => self.ask("session/new", &params, OPENING).await?,
        };
        let session = how.resumes.or(opened["sessionId"].as_str());
        let session = session.filter(|session| !session.is_empty());
        let session = session.ok_or(Fault("fleet_session_mismatch"))?;
        self.lock().status.known.native_id = Some(session.to_owned());
        if v3 {
            let offered = self.offered(session, &opened["configOptions"]).await?;
            self.lock().own.offered = None;
            self.configure(offered, session, how.effort).await?;
        }
        self.act(|live| match how.silent {
            true => {
                live.status.known.recovery_state = Some("resumed_same_session");
                live.publish(State::Idle, None, None);
                Ok(())
            }
            false => live.tell_kiro(how.prompt),
        })
    }

    /// What the conversation offers, which Kiro may tell before or after opening it.
    async fn offered(self: &Arc<Self>, session: &str, opened: &Value) -> Heard {
        let known = |live: &Live| live.own.offered.as_ref()?.get(session).cloned();
        let ready = {
            let mut live = self.lock();
            if let Some(offered) = known(&live) {
                return Ok(offered);
            }
            if has_models(opened) {
                return Ok(opened.clone());
            }
            if !live.is_live() {
                return Err(Fault("fleet_process_unavailable"));
            }
            let (ready, told) = oneshot::channel();
            live.ready = Some(ready);
            told
        };
        let limit = self.shared.timing.request.unwrap_or(CATALOG);
        let told = timeout(limit, ready).await;
        let mut live = self.lock();
        live.ready = None;
        match told {
            Ok(Ok(told)) => told?,
            _ => return Err(Fault("fleet_kiro_model_catalog_timeout")),
        }
        Ok(known(&live).unwrap_or_default())
    }

    /// Kiro takes in silence a value that it does not have, and then fails with the first message:
    /// each one has to be among those it offers and be there afterwards.
    async fn configure(
        self: &Arc<Self>,
        mut offered: Value,
        session: &str,
        effort: Option<&str>,
    ) -> Result<(), Fault> {
        let model = self.lock().status.model.clone();
        let mut wanted = vec![(MODEL, model.as_str(), "fleet_model_unavailable")];
        wanted.extend(effort.map(|effort| (EFFORT, effort, "fleet_effort_unavailable")));
        wanted.push((AUTOPILOT, "on", "fleet_config_rejected"));
        for (id, value, missing) in wanted {
            let known = option(&offered, id);
            let offers = known.is_some_and(|known| values(known).any(|offer| offer == value));
            if !offers {
                if id == AUTOPILOT {
                    continue;
                }
                return Err(Fault(missing));
            }
            if known.is_some_and(|known| known["currentValue"] == value) {
                continue;
            }
            let params = json!({ "sessionId": session, "configId": id, "value": value });
            let limit = self.shared.timing.request();
            let set = self.ask("session/set_config_option", &params, limit);
            offered = set.await?["configOptions"].clone();
            if option(&offered, id).is_none_or(|known| known["currentValue"] != value) {
                return Err(Fault("fleet_config_rejected"));
            }
        }
        Ok(())
    }
}
