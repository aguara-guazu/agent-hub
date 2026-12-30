//! The requests to a provider that fails, against 1.0.3. Needs `node` and the compiled packages.
#![allow(clippy::unwrap_used)]

mod common;

use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use common::{Nobody, fixtures, repository};
use hub_contracts::ContractError;
use hub_contracts::schema::{number, object};
use hub_js::{JsValue, parse_date};
use hub_memory::ai::{
    AiConfig, Embeddings, Extracted, Extraction, Extractor, Infer, PdfPage, Usage,
};

use hub_memory::{Cancel, CancelHandle, JobFailure, JobRun, Reply};
use serde_json::{Value, json};
use tokio::time::Instant;

/// Busy the first times and then as told.
struct Provider {
    busy: u64,
    broken: bool,
    asked: AtomicU64,
}

impl Infer for Provider {
    fn embed<'a>(
        &'a self,
        config: &'a AiConfig,
        texts: Vec<String>,
        query: bool,
        cancel: &'a Cancel,
    ) -> Reply<'a, Embeddings, JobFailure> {
        Nobody.embed(config, texts, query, cancel)
    }

    fn extract<'a>(
        &'a self,
        _: &'a AiConfig,
        asked: &'a Extraction,
        _: &'a Cancel,
    ) -> Reply<'a, Extracted, JobFailure> {
        assert!(asked.system.ends_with(". Do it."));
        let failed = |status| {
            let message = format!("El modelo local no pudo procesar la solicitud (HTTP {status})");
            let mut error = ContractError::new(502, message);
            error.transient = status >= 500;
            Err(error.into())
        };
        let asked = self.asked.fetch_add(1, Ordering::Relaxed);
        let answer = match (asked < self.busy, self.broken) {
            (true, _) => failed(503),
            (_, true) => failed(400),
            _ => Ok(Extracted {
                answer: json!({ "a": 1 }),
                usage: Usage {
                    input_tokens: 3.0,
                    output_tokens: 4.0,
                    model: "answered".to_owned(),
                },
            }),
        };
        Box::pin(async { answer })
    }

    fn pdf_page<'a>(&'a self, file: Vec<u8>, page: u32, cancel: &'a Cancel) -> Reply<'a, PdfPage> {
        Nobody.pdf_page(file, page, cancel)
    }
}

/// Cancels when it is told something for the time `stop`.
struct Run {
    told: Mutex<Vec<Value>>,
    stop: Option<u64>,
    handle: CancelHandle,
    cancel: Cancel,
}

impl JobRun for Run {
    fn progress(&self, value: JsValue) -> Reply<'_, (), JobFailure> {
        let mut value = value.to_serde();
        if let Some(at) = value["provider_retry_at"].as_str() {
            assert!(parse_date(at).is_some());
            value["provider_retry_at"] = "later".into();
        }
        let mut told = self.told.lock().unwrap();
        told.push(value);
        if self.stop == Some(told.len() as u64) {
            self.handle.cancel();
        }
        Box::pin(async { Ok(()) })
    }
    fn cancel(&self) -> &Cancel {
        &self.cancel
    }
    fn check(&self) -> Result<(), JobFailure> {
        Ok(())
    }
}

fn cases() -> Vec<Value> {
    let local = json!({ "extraction": "ollama" });
    let mut cases = vec![json!({ "config": {}, "busy": 0 })];
    for remote in ["deepseek", "opencode", "claude_code", "codex_cli", "kiro"] {
        cases.push(json!({ "config": { "extraction": remote }, "busy": 0 }));
    }
    for busy in 0..5 {
        cases.push(json!({ "config": local, "busy": busy }));
        cases.push(json!({ "config": local, "busy": busy, "broken": true }));
        cases.push(json!({ "config": local, "busy": busy, "stop": busy.max(1) }));
    }
    cases
}

#[tokio::test(start_paused = true)]
async fn a_busy_provider_is_asked_again_as_1_0_3_does() {
    let cases = cases();
    let output = Command::new("node")
        .arg(fixtures().join("extraction-reference.mjs"))
        .arg(Value::from(cases.clone()).to_string())
        .env("REPOSITORY", repository())
        .output()
        .unwrap();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}");
    let expected: Value = serde_json::from_slice(&output.stdout).unwrap();
    let waits: Vec<u64> = serde_json::from_value(expected["waits"].clone()).unwrap();
    let schema = object(vec![("a", number())]);

    for (case, expected) in cases.iter().zip(expected["results"].as_array().unwrap()) {
        let (handle, cancel) = Cancel::pair();
        let run = Run {
            told: Mutex::default(),
            stop: case["stop"].as_u64(),
            handle,
            cancel,
        };
        let provider = Provider {
            busy: case["busy"].as_u64().unwrap(),
            broken: case["broken"] == true,
            asked: AtomicU64::new(0),
        };
        let extraction = case["config"]["extraction"].as_str().unwrap_or("disabled");
        let config = AiConfig {
            extraction: extraction.to_owned(),
            ..AiConfig::default()
        };
        let extractor = Extractor {
            infer: &provider,
            config: &config,
            cancel: &run.cancel,
            run: Some(&run),
        };
        let start = Instant::now();
        let content = JsValue::Array(vec![JsValue::Number(1.0)]);
        let result = match extractor.ask("Do it.", content, &schema).await {
            Ok(Extracted { answer, usage }) => json!({
                "value": answer,
                "usage": {
                    "input_tokens": usage.input_tokens as u64,
                    "output_tokens": usage.output_tokens as u64,
                    "model": usage.model,
                },
            }),
            Err(JobFailure {
                error: Some(error), ..
            }) => json!({ "refused": [error.status, error.message] }),
            Err(_) => json!({ "stopped": true }),
        };
        let told = run.told.into_inner().unwrap();
        let retries = told
            .iter()
            .filter(|told| told["provider_retry"] != Value::Null);
        let mut waited = retries.count();
        if result["stopped"] == true {
            waited -= 1;
        }
        let asked = provider.asked.into_inner();
        let ours = json!({ "result": result, "told": told, "asked": asked });
        assert_eq!(&ours, expected, "{case}");
        let whole: u64 = waits[..waited].iter().sum();
        assert_eq!(start.elapsed(), Duration::from_millis(whole), "{case}");
    }
}
