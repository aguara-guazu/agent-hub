//! The requests of the memory to Google, Notion, Slack and Jira.

use hub_mcp::network::remote_client;
use hub_memory::connectors::http::{Web, WebAnswer, WebBody, WebRequest};
use hub_memory::{JobFailure, Reply};
use reqwest::header::CONTENT_TYPE;
use reqwest::{Client, Method};

pub struct Network(Client);

impl Network {
    pub fn new() -> Result<Self, String> {
        remote_client().map(Self).map_err(|error| error.to_string())
    }
}

fn unanswered(what: impl Into<String>) -> JobFailure {
    JobFailure {
        diagnostic: Some(what.into()),
        ..JobFailure::default()
    }
}

/// The address may carry a credential.
fn failed(error: reqwest::Error) -> JobFailure {
    let error = error.without_url();
    let cause = std::error::Error::source(&error);
    unanswered(cause.map_or_else(|| error.to_string(), |cause| format!("{error}: {cause}")))
}

impl Web for Network {
    fn send(&self, request: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        Box::pin(async move {
            let method = Method::from_bytes(request.method.as_bytes());
            let method = method.map_err(|error| unanswered(error.to_string()))?;
            let mut asked = self
                .0
                .request(method, &request.url)
                .timeout(request.timeout);
            for (name, value) in &request.headers {
                asked = asked.header(*name, value);
            }
            asked = match &request.body {
                None => asked,
                Some(WebBody::Json(body)) => asked
                    .header(CONTENT_TYPE, "application/json")
                    .body(hub_js::stringify(body)),
                Some(WebBody::Form(fields)) => {
                    let mut form = url::form_urlencoded::Serializer::new(String::new());
                    form.extend_pairs(fields);
                    let kind = "application/x-www-form-urlencoded;charset=UTF-8";
                    asked.header(CONTENT_TYPE, kind).body(form.finish())
                }
            };
            let answer = asked.send().await.map_err(failed)?;
            if matches!(answer.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Err(unanswered("unexpected redirect"));
            }
            let text = |value: &reqwest::header::HeaderValue| {
                String::from_utf8_lossy(value.as_bytes()).into_owned()
            };
            let headers = answer.headers().iter();
            let headers = headers.map(|(name, value)| (name.as_str().to_owned(), text(value)));
            Ok(WebAnswer {
                status: answer.status().as_u16(),
                headers: headers.collect(),
                body: answer.bytes().await.map_err(failed)?.into(),
            })
        })
    }
}
