//! Claude Code: one JSON object in each line, for what it is told and for what it says.

use serde_json::{Value, json};
use uuid::Uuid;

use crate::activity::{Kind, call};
use crate::session::{Live, given};
use crate::status::{Cause, Fault, State};

const MISMATCH: Fault = Fault("fleet_session_mismatch");

impl Live {
    /// The id of the message is the turn; Claude gives the one of the conversation.
    pub fn tell_claude(&mut self, text: &str) -> Result<(), Fault> {
        let turn = Uuid::new_v4().to_string();
        self.turn(&turn);
        self.says(text);
        let packet = json!({
            "type": "user",
            "uuid": turn,
            "session_id": self.own.conversation,
            "message": { "role": "user", "content": text },
            "parent_tool_use_id": null,
        });
        self.write(&packet)
    }

    pub fn hear_claude(&mut self, packet: &Value) -> Result<(), Fault> {
        let session = packet["session_id"].as_str();
        if session.is_some() && session == self.native() {
            // The field of the protocol, not the text, which changes with each version.
            if packet["type"] == "assistant" && packet["error"] == "authentication_failed" {
                self.own.login_required = true;
            }
            self.see_claude(packet);
        }
        let request = &packet["request_id"];
        let answer = |response: Value| json!({ "type": "control_response", "response": response });
        match packet["type"].as_str().unwrap_or_default() {
            "control_request" if packet["request"]["subtype"] == "can_use_tool" => {
                if packet["request"]["tool_name"] == "AskUserQuestion" {
                    return self.register(packet);
                }
                self.write(&answer(json!({
                    "subtype": "success",
                    "request_id": request,
                    "response": { "behavior": "deny", "message": "Unsupported interactive fleet request" },
                })))
            }
            "control_request" => self.write(&answer(json!({
                "subtype": "error",
                "request_id": request,
                "error": "Unsupported fleet control request",
            }))),
            "control_cancel_request" => {
                self.withdraw(request);
                Ok(())
            }
            "system" if packet["subtype"] == "init" => {
                if session.is_none() || session != self.own.conversation.as_deref() {
                    self.fail(MISMATCH, None);
                    return Ok(());
                }
                self.status.known.native_id = session.map(str::to_owned);
                self.publish(State::Busy, None, None);
                self.is_ready();
                Ok(())
            }
            "result" => {
                self.result(packet);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn result(&mut self, packet: &Value) {
        let session = packet["session_id"].as_str();
        if session.is_none() || session != self.native() {
            self.fail(MISMATCH, None);
            return;
        }
        if let Some(result) = packet["uuid"].as_str()
            && !self.complete(result)
        {
            return;
        }
        if !matches!(self.status.state, State::Busy | State::WaitingInput) {
            return;
        }
        self.clear_questions();
        self.status.known.turn_id = None;
        let login = std::mem::take(&mut self.own.login_required);
        let error = given(&packet["is_error"]);
        if error || packet["subtype"] != "success" {
            let cause = (error && login).then_some(Cause::LoginRequired);
            self.fail(Fault("fleet_turn_failed"), cause);
        } else {
            self.publish(State::Idle, None, None);
        }
    }

    fn see_claude(&mut self, packet: &Value) {
        let kind = packet["type"].as_str().unwrap_or_default();
        if kind == "stream_event" {
            let event = &packet["event"];
            if event["type"] == "message_start"
                && let Some(message) = event["message"]["id"].as_str()
            {
                self.own.message = Some(message.to_owned());
            }
            if event["type"] == "content_block_delta"
                && event["delta"]["type"] == "text_delta"
                && let Some(message) = self.own.message.as_ref().filter(|it| !it.is_empty())
                && let Some(index) = event["index"].as_i64()
                && let Some(text) = event["delta"]["text"].as_str()
            {
                let key = format!("claude:{message}:{index}");
                self.record.stream(&key, Kind::Assistant, text, false);
            }
            return;
        }
        let Some(blocks) = packet["message"]["content"].as_array() else {
            return;
        };
        let message = match &packet["message"]["id"] {
            Value::Null => &packet["uuid"],
            message => message,
        };
        let Some(message) = message
            .as_str()
            .filter(|_| ["assistant", "user"].contains(&kind))
        else {
            return;
        };
        for (index, block) in blocks.iter().enumerate() {
            let key = format!("claude:{message}:{index}");
            match block["type"].as_str().unwrap_or_default() {
                "text" if kind == "assistant" => {
                    let text = block["text"].as_str().unwrap_or_default();
                    self.record.stream(&key, Kind::Assistant, text, true);
                }
                "tool_use" => {
                    let name = block["name"].as_str();
                    if let Some(name) = name.filter(|name| *name != "AskUserQuestion") {
                        let text = call(name, block.get("input"));
                        self.record.stream(&key, Kind::Tool, &text, true);
                    }
                }
                "tool_result" => {
                    let text = match &block["content"] {
                        Value::String(text) => text.clone(),
                        content => texts(content, "text"),
                    };
                    self.record.stream(&key, Kind::Tool, &text, true);
                }
                _ => (),
            }
        }
    }
}

/// The text of each block of this type, one under another.
pub(crate) fn texts(blocks: &Value, kind: &str) -> String {
    let blocks = blocks.as_array().map(Vec::as_slice).unwrap_or_default();
    let own = blocks.iter().filter(|block| block["type"] == kind);
    let texts: Vec<&str> = own.filter_map(|block| block["text"].as_str()).collect();
    texts.join("\n")
}
