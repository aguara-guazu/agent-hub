//! DeepSeek, with the key of the person, and Ollama, which answers in this same computer.

use std::sync::Arc;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_js::{JsValue, stringify};
use hub_memory::JobFailure;
use hub_memory::ai::{AiConfig, Embeddings, Extracted, Extraction, Usage, local_url};
use hub_memory::cancel::Cancel;
use hub_memory::connectors::http::{Web, WebAnswer, WebBody, WebRequest};
use hub_memory::data::{js, object, string};
use hub_memory::engines::OllamaModel;

use crate::failure::{refused, transient};
use crate::models::{list, tokens};
use crate::programs::Key;

const DEEPSEEK: &str = "https://api.deepseek.com/chat/completions";
const ANSWERS: Duration = Duration::from_secs(120);
const LISTS: Duration = Duration::from_secs(10);
const MOST_DIMENSIONS: usize = 16_000;

pub struct Services {
    web: Arc<dyn Web>,
    deepseek_key: Key,
}

fn cut() -> JobFailure {
    JobFailure::default()
}

fn post(url: String, body: JsValue) -> WebRequest {
    WebRequest {
        method: "POST",
        url,
        headers: Vec::new(),
        body: Some(WebBody::Json(body)),
        timeout: ANSWERS,
    }
}

fn messages(asked: &Extraction) -> JsValue {
    let message = |role: &str, content: JsValue| object([("role", js(role)), ("content", content)]);
    JsValue::Array(vec![
        message("system", js(asked.system.as_str())),
        message("user", js(stringify(&asked.content))),
    ])
}

fn model_of(body: &JsValue, config: &AiConfig) -> String {
    string(body.get("model")).unwrap_or_else(|| config.extraction_model.clone())
}

fn read(message: Option<&JsValue>, usage: Usage) -> Result<Extracted, JobFailure> {
    let answer = message.and_then(|message| match message.get("content")? {
        // The model left it without an answer.
        JsValue::Null => Some(JsValue::Null),
        content => hub_js::parse(&string(Some(content))?).ok(),
    });
    let answer = answer.ok_or_else(|| refused(502, "El modelo no devolvió JSON válido"))?;
    Ok(Extracted {
        answer: answer.to_serde(),
        usage,
    })
}

impl Services {
    pub fn new(web: Arc<dyn Web>, deepseek_key: Key) -> Self {
        Self { web, deepseek_key }
    }

    async fn send(
        &self,
        request: WebRequest,
        provider: &str,
        cancel: &Cancel,
    ) -> Result<WebAnswer, JobFailure> {
        let answer = cancel.or(self.web.send(request)).await;
        answer.ok_or_else(cut)?.map_err(|failure| {
            let message = format!(
                "{provider} no respondió a tiempo o cortó la conexión; se reintentará \
                 automáticamente."
            );
            JobFailure {
                diagnostic: failure.diagnostic,
                ..transient(message, None).into()
            }
        })
    }

    pub async fn deepseek(
        &self,
        config: &AiConfig,
        asked: &Extraction,
        cancel: &Cancel,
    ) -> Result<Extracted, JobFailure> {
        let key = (self.deepseek_key)().filter(|key| !key.is_empty());
        let key = key.ok_or_else(|| refused(409, "Falta la clave de DeepSeek"))?;
        let body = object([
            ("model", js(config.extraction_model.as_str())),
            ("messages", messages(asked)),
            ("response_format", object([("type", js("json_object"))])),
            ("max_tokens", js(6000)),
            ("thinking", object([("type", js("disabled"))])),
        ]);
        let request = WebRequest {
            headers: vec![("Authorization", format!("Bearer {key}"))],
            ..post(DEEPSEEK.to_owned(), body)
        };
        let answer = self.send(request, "DeepSeek", cancel).await?;
        if !answer.ok() {
            let message = format!(
                "DeepSeek no pudo procesar la solicitud (HTTP {})",
                answer.status
            );
            let mut error = refused(502, message);
            error.transient = answer.status == 429 || answer.status >= 500;
            return Err(error.into());
        }
        let body = answer.json()?;
        let choice = list(body.get("choices")).first();
        let whole = choice.and_then(|choice| choice.get("finish_reason")) == Some(&js("stop"));
        let cut = "La extracción quedó incompleta; reducí el lote o reintentá";
        check(whole, cut, 502)?;
        let message = choice.and_then(|choice| choice.get("message"));
        let usage = body.get("usage");
        let count = |key: &str| tokens(usage.and_then(|usage| usage.get(key)));
        let usage = Usage {
            input_tokens: count("prompt_tokens"),
            output_tokens: count("completion_tokens"),
            model: model_of(&body, config),
        };
        read(message, usage)
    }

    pub async fn local(
        &self,
        config: &AiConfig,
        asked: &Extraction,
        cancel: &Cancel,
    ) -> Result<Extracted, JobFailure> {
        let url = format!("{}/api/chat", local_url(&config.ollama_url)?);
        let body = object([
            ("model", js(config.extraction_model.as_str())),
            ("messages", messages(asked)),
            ("format", asked.schema.clone()),
            ("stream", js(false)),
        ]);
        let answer = self
            .send(post(url, body), "El modelo local", cancel)
            .await?;
        if !answer.ok() {
            let message = format!(
                "El modelo local no pudo procesar la solicitud (HTTP {})",
                answer.status
            );
            let mut error = refused(502, message);
            error.transient = answer.status >= 500;
            return Err(error.into());
        }
        let body = answer.json()?;
        let usage = Usage {
            input_tokens: tokens(body.get("prompt_eval_count")),
            output_tokens: tokens(body.get("eval_count")),
            model: model_of(&body, config),
        };
        read(body.get("message"), usage)
    }

    pub async fn embed(
        &self,
        config: &AiConfig,
        texts: Vec<String>,
        cancel: &Cancel,
    ) -> Result<Embeddings, JobFailure> {
        let url = format!("{}/api/embed", local_url(&config.ollama_url)?);
        let count = texts.len();
        let body = object([
            ("model", js(config.embedding_model.as_str())),
            ("input", JsValue::Array(texts.into_iter().map(js).collect())),
            ("truncate", js(false)),
        ]);
        let answer = cancel.or(self.web.send(post(url, body))).await;
        let answer = answer.ok_or_else(cut)??;
        let message = format!("Ollama no pudo generar embeddings (HTTP {})", answer.status);
        check(answer.ok(), &message, 502)?;
        let body = answer.json()?;
        let told = list(body.get("embeddings"));
        check(
            told.len() == count,
            "Respuesta de embeddings incompleta",
            502,
        )?;
        let vector = |vector: &JsValue| {
            let finite = |value: &JsValue| match value {
                JsValue::Number(number) if number.is_finite() => Some(*number),
                _ => None,
            };
            let numbers = list(Some(vector)).iter().map(finite);
            numbers.collect::<Option<Vec<f64>>>()
        };
        let vectors: Option<Vec<Vec<f64>>> = told.iter().map(vector).collect();
        let vectors = vectors.filter(|vectors| {
            let size = vectors.first().map_or(0, Vec::len);
            (1..=MOST_DIMENSIONS).contains(&size) && vectors.iter().all(|it| it.len() == size)
        });
        Ok(Embeddings {
            model: config.embedding_model.clone(),
            vectors: vectors.ok_or_else(|| refused(502, "Vectores inválidos"))?,
        })
    }

    /// The models that Ollama has. `url` was already checked to be of this computer.
    pub async fn models(&self, url: &str) -> Result<Vec<OllamaModel>, ContractError> {
        let request = WebRequest {
            method: "GET",
            url: format!("{url}/api/tags"),
            headers: Vec::new(),
            body: None,
            timeout: LISTS,
        };
        let answer = self.web.send(request).await;
        let body = answer.and_then(|answer| answer.json());
        let body = body.map_err(|_| ContractError::internal())?;
        let model = |model: &JsValue| {
            let details = model.get("details");
            let family = details.and_then(|details| string(details.get("family")));
            Some(OllamaModel {
                name: string(model.get("name"))?,
                family: family.unwrap_or_default(),
            })
        };
        Ok(list(body.get("models")).iter().filter_map(model).collect())
    }
}
