//! Models and programs that are what the last step `engines` of a comparison says, and remember
//! what they were asked. The reference program has the same ones.

use std::path::PathBuf;
use std::sync::Mutex;

use hub_contracts::ContractError;
use hub_js::JsValue;
use hub_memory::Reply;
use hub_memory::cancel::Cancel;
use hub_memory::engines::{Engines, LocalModel, OllamaModel, Program};
use hub_store::{Database, DatabaseOptions};
use serde_json::{Value, json};

#[derive(Default)]
pub struct Machine {
    pub database: PathBuf,
    pub says: Mutex<Value>,
    pub asked: Mutex<Vec<String>>,
}

fn name(model: LocalModel) -> &'static str {
    match model {
        LocalModel::Embeddings => "embeddings",
        LocalModel::Ocr => "ocr",
        LocalModel::Decoder => "decoder",
        LocalModel::Vision => "vision",
        LocalModel::Audio => "audio",
        LocalModel::Speech => "speech",
        LocalModel::SpeechSmall => "speech_small",
        LocalModel::Diarization => "diarization",
    }
}

fn named(program: Program) -> &'static str {
    match program {
        Program::OpenCode => "opencode",
        Program::Cli(cli) => cli.name(),
    }
}

impl Machine {
    pub fn says(&self, more: &Value) {
        let mut says = self.says.lock().unwrap();
        for (key, value) in more.as_object().unwrap() {
            says[key] = value.clone();
        }
    }

    fn known(&self, key: &str) -> Value {
        self.says.lock().unwrap()[key].clone()
    }

    fn remember(&self, asked: String) {
        self.asked.lock().unwrap().push(asked);
    }
}

impl Engines for Machine {
    fn model(&self, model: LocalModel) -> JsValue {
        let mut status = json!({ "model": name(model), "state": "missing" });
        for (key, value) in self.known(name(model)).as_object().into_iter().flatten() {
            status[key] = value.clone();
        }
        JsValue::from(&status)
    }

    fn install(&self, model: LocalModel) -> Result<JsValue, ContractError> {
        self.remember(format!("install {}", name(model)));
        let state = self.known(name(model))["state"].take();
        if state != "ready" && state != "downloading" {
            self.says(&json!({ name(model): { "state": "downloading" } }));
        }
        Ok(self.model(model))
    }

    fn cancel(&self, model: LocalModel) -> Reply<'_, JsValue> {
        self.remember(format!("cancel {}", name(model)));
        if self.known(name(model))["state"] == "downloading" {
            let error = "Descarga cancelada. Podés reintentar.";
            self.says(&json!({ name(model): { "state": "error", "error": error } }));
        }
        Box::pin(async move { Ok(self.model(model)) })
    }

    fn unload(&self, model: LocalModel) -> Reply<'_, ()> {
        self.remember(format!("unload {}", name(model)));
        Box::pin(async { Ok(()) })
    }

    fn program<'a>(&'a self, program: Program, _: &'a Cancel) -> Reply<'a, JsValue> {
        let name = named(program);
        self.remember(format!("status {name}"));
        Box::pin(async move {
            if let Some(query) = self.known("meanwhile").as_str() {
                let db = Database::open(&self.database, DatabaseOptions::default()).unwrap();
                db.query(query.to_owned(), vec![]).await.unwrap();
                db.close();
            }
            let status = self.known(name);
            let missing = format!("Falta {name}");
            let missing = json!({ "installed": false, "models": [], "detail": missing });
            Ok(JsValue::from(if status.is_null() {
                &missing
            } else {
                &status
            }))
        })
    }

    fn test<'a>(
        &'a self,
        program: Program,
        model: &'a str,
        effort: &'a str,
        _: &'a Cancel,
    ) -> Reply<'a, JsValue> {
        self.remember(format!("test {} {model} {effort}", named(program)));
        let refused = self.known("refused");
        Box::pin(async move {
            match refused.get("status").and_then(Value::as_u64) {
                Some(status) => {
                    let detail = refused["detail"].as_str().unwrap();
                    Err(ContractError::new(u16::try_from(status).unwrap(), detail))
                }
                None => Ok(JsValue::from(&json!({ "ok": true, "model": model }))),
            }
        })
    }

    fn ollama<'a>(&'a self, url: &'a str, _: &'a Cancel) -> Reply<'a, Vec<OllamaModel>> {
        self.remember(format!("ollama {url}"));
        Box::pin(async {
            let models = self.known("ollama");
            let models = models.as_array().ok_or_else(ContractError::internal)?;
            let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
            let model = |model: &Value| OllamaModel {
                name: text(&model["name"]),
                family: text(&model["family"]),
            };
            Ok(models.iter().map(model).collect())
        })
    }

    fn preferred(&self) -> &'static str {
        let engines = ["claude_code", "codex_cli", "opencode", "kiro", "ollama"];
        let preferred = self.known("preferred");
        let known = engines.into_iter().find(|engine| preferred == *engine);
        known.unwrap_or("deepseek")
    }
}
