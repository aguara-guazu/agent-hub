//! What a worker asks the person, and what they answer.

use std::collections::HashSet;

use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::session::Live;
use crate::status::{Asked, Choice, Cli, Fault, Question, State};

const MOST: usize = 32;

pub(crate) struct Pending {
    asked: Asked,
    /// The one of the program.
    request: Value,
    turn: String,
    /// The turn does not go on without the answer.
    blocks: bool,
    answering: bool,
    /// What Claude gets back with the answers.
    given: Option<Value>,
}

/// A text without control characters, of at most `most` UTF-16 units.
fn clean(value: &Value, most: usize) -> Option<&str> {
    let text = value.as_str().filter(|text| !text.is_empty())?;
    let odd = |character: char| matches!(character, '\0'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{7f}');
    (text.encode_utf16().count() <= most && !text.contains(odd)).then_some(text)
}

/// One of the answers of the person.
fn reply(text: &Value) -> Option<&str> {
    let text = text.as_str().filter(|text| !text.is_empty())?;
    (text.encode_utf16().count() <= 10_000 && !text.contains('\0')).then_some(text)
}

fn choices(options: &Value) -> Option<Option<Vec<Choice>>> {
    if options.is_null() {
        return Some(None);
    }
    let options = options.as_array().filter(|options| options.len() <= 20)?;
    let choice = |option: &Value| {
        let description = option["description"].as_str()?;
        (description.encode_utf16().count() <= 2000).then_some(Choice {
            label: clean(&option["label"], 300)?.to_owned(),
            description: description.to_owned(),
        })
    };
    options.iter().map(choice).collect::<Option<_>>().map(Some)
}

fn listed(raw: &Value) -> Option<&Vec<Value>> {
    raw.as_array().filter(|raw| (1..=8).contains(&raw.len()))
}

fn asked(raw: &Value, claude: bool) -> Option<Vec<Question>> {
    let raw = listed(raw)?;
    let mut questions = Vec::new();
    for (at, item) in raw.iter().enumerate() {
        let id = match claude {
            true => format!("q{}", at + 1),
            false => clean(&item["id"], 200)?.to_owned(),
        };
        if ["__proto__", "constructor", "prototype"].contains(&id.as_str()) {
            return None;
        }
        questions.push(Question {
            id,
            header: clean(&item["header"], 200)?.to_owned(),
            question: clean(&item["question"], 6000)?.to_owned(),
            options: choices(&item["options"])?,
            is_other: claude || item["isOther"] == true,
            is_secret: !claude && item["isSecret"] == true,
        });
    }
    let different = |of: fn(&Question) -> &str| {
        questions.iter().map(of).collect::<HashSet<_>>().len() == questions.len()
    };
    (different(|question| &question.id) && (!claude || different(|question| &question.question)))
        .then_some(questions)
}

impl Live {
    pub fn clear_questions(&mut self) {
        self.questions.clear();
        self.status.known.questions = Some(Vec::new());
    }

    /// Tells them, and whether the turn waits for one.
    pub fn tell_questions(&mut self) {
        let asked = self.questions.iter().map(|pending| pending.asked.clone());
        self.status.known.questions = Some(asked.collect());
        let waits = self.questions.iter().any(|pending| pending.blocks);
        self.publish(
            match waits {
                true => State::WaitingInput,
                false => State::Busy,
            },
            None,
            None,
        );
    }

    pub fn withdraw(&mut self, request: &Value) {
        let before = self.questions.len();
        self.questions.retain(|pending| pending.request != *request);
        if self.questions.len() != before {
            self.tell_questions();
        }
    }

    pub fn register(&mut self, packet: &Value) -> Result<(), Fault> {
        let claude = self.status.cli == Cli::Claude;
        let (request, raw) = match claude {
            true => (
                &packet["request_id"],
                &packet["request"]["input"]["questions"],
            ),
            false => (&packet["id"], &packet["params"]["questions"]),
        };
        let turn = match claude {
            true => self.current_turn().map(str::to_owned),
            false => clean(&packet["params"]["turnId"], 512).map(str::to_owned),
        };
        let known = clean(request, 512).is_some() || request.is_i64() || request.is_u64();
        let here = claude || packet["params"]["threadId"].as_str() == self.native();
        let turn = turn.filter(|turn| match self.current_turn() {
            Some(current) => current == turn,
            None => self.submitting,
        });
        let fits = known && self.native().is_some() && here && self.questions.len() < MOST;
        let fits = fits && listed(raw).is_some();
        let known = |pending: &Pending| pending.request == *request;
        if fits && turn.is_some() && self.questions.iter().any(known) {
            return Ok(());
        }
        let (Some(turn), Some(questions), true) = (turn, asked(raw, claude), fits) else {
            return self.write(&match claude {
                true => json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "error",
                        "request_id": request,
                        "error": "Invalid fleet question request",
                    },
                }),
                false => json!({
                    "id": request,
                    "error": { "code": -32602, "message": "Invalid fleet question request" },
                }),
            });
        };
        let given = claude.then(|| {
            let several = |at: usize| raw[at]["multiSelect"] == true;
            let given = questions.iter().enumerate().map(|(at, question)| {
                json!({
                    "question": question.question,
                    "header": question.header,
                    "options": question.options.as_deref().unwrap_or_default(),
                    "multiSelect": several(at),
                })
            });
            Value::Array(given.collect())
        });
        self.questions.push(Pending {
            asked: Asked {
                id: Uuid::new_v4().to_string(),
                questions,
            },
            request: request.clone(),
            blocks: claude || packet["params"]["isBlocking"] != false,
            turn: turn.clone(),
            answering: false,
            given,
        });
        self.turn(&turn);
        self.tell_questions();
        Ok(())
    }

    /// Sends what the person answered: `{id: {answers: [text]}}`.
    pub fn answer(&mut self, id: &str, answers: &Value) -> Result<oneshot::Receiver<bool>, Fault> {
        if !self.is_live() {
            return Err(Fault("fleet_process_unavailable"));
        }
        let turn = self.current_turn().map(str::to_owned);
        let pending = self.questions.iter_mut().find(|pending| {
            pending.asked.id == id && turn.as_ref() == Some(&pending.turn) && !pending.answering
        });
        let pending = pending.ok_or(Fault("fleet_question_unavailable"))?;
        let invalid = Fault("fleet_invalid_answers");
        let answers = answers.as_object().ok_or(invalid)?;
        if answers.len() != pending.asked.questions.len() {
            return Err(invalid);
        }
        let mut each = Vec::new();
        for question in &pending.asked.questions {
            let texts = answers.get(&question.id).map(|answer| &answer["answers"]);
            let texts = texts.and_then(Value::as_array).ok_or(invalid)?;
            let texts: Option<Vec<&str>> = texts.iter().map(reply).collect();
            let texts = texts.filter(|texts| (1..=20).contains(&texts.len()));
            each.push((question, texts.ok_or(invalid)?));
        }
        let packet = match &pending.given {
            None => {
                let answers = each
                    .iter()
                    .map(|(question, texts)| (question.id.clone(), json!({ "answers": texts })));
                let answers: Map<String, Value> = answers.collect();
                json!({ "id": pending.request, "result": { "answers": answers } })
            }
            Some(given) => {
                let answers = each
                    .iter()
                    .map(|(question, texts)| (question.question.clone(), texts.join(", ").into()));
                let answers: Map<String, Value> = answers.collect();
                json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": pending.request,
                        "response": {
                            "behavior": "allow",
                            "updatedInput": { "questions": given, "answers": answers },
                        },
                    },
                })
            }
        };
        for (question, texts) in &each {
            if question.is_secret {
                for text in texts {
                    self.record.hide(text);
                }
            }
        }
        pending.answering = true;
        self.deliver(&packet)
    }

    pub fn answered(&mut self, id: &str, delivered: bool) {
        let Some(at) = self
            .questions
            .iter()
            .position(|pending| pending.asked.id == id)
        else {
            return;
        };
        if delivered && self.is_live() {
            self.questions.remove(at);
            self.tell_questions();
        } else if let Some(pending) = self.questions.get_mut(at) {
            pending.answering = false;
        }
    }
}
