//! Reporting of tool calls to the control plane (`audit.ts`). Records carry a digest of the
//! arguments, never the arguments.

use std::time::Duration;

use hub_contracts::Secret;
use hub_js::JsValue;
use hub_mcp::network::{self, Follow, Outbound};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::{Client, Method, Url};

pub const DEFAULT_REPORT_PATH: &str = "/sync/tool-call";
pub const DEFAULT_REPORT_TIMEOUT: Duration = Duration::from_millis(5000);

/// The `ToolCallRequest` of the API.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallRecord {
    pub agent_id: String,
    pub server_slug: String,
    pub tool_name: String,
    pub exposed_name: String,
    pub decision: String,
    pub args_digest: String,
    pub duration_ms: u64,
    pub denial_reason: String,
    pub error: String,
}

impl ToolCallRecord {
    fn payload(&self) -> String {
        let text = |value: &str| JsValue::String(value.into());
        let fields = [
            ("agent_id", text(&self.agent_id)),
            ("server_slug", text(&self.server_slug)),
            ("tool_name", text(&self.tool_name)),
            ("exposed_name", text(&self.exposed_name)),
            ("decision", text(&self.decision)),
            ("denial_reason", text(&self.denial_reason)),
            ("args_digest", text(&self.args_digest)),
            ("duration_ms", JsValue::Number(self.duration_ms as f64)),
            ("error", text(&self.error)),
        ];
        hub_js::stringify(&JsValue::Object(
            fields
                .into_iter()
                .map(|(name, value)| (name.into(), value))
                .collect(),
        ))
    }
}

/// Why a record did not reach the control plane. It never changes the outcome of the call.
#[derive(Debug)]
pub struct ReportError(&'static str);

impl std::fmt::Display for ReportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for ReportError {}

pub struct HttpReporter {
    client: Client,
    url: String,
    token: Secret,
    timeout: Duration,
}

impl HttpReporter {
    pub fn new(client: Client, base_url: &str, token: Secret) -> Self {
        Self {
            client,
            url: format!("{}{DEFAULT_REPORT_PATH}", base_url.trim_end_matches('/')),
            token,
            timeout: DEFAULT_REPORT_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Posts the record. The status of the answer is not looked at.
    pub async fn report(&self, record: &ToolCallRecord) -> Result<(), ReportError> {
        let url = Url::parse(&self.url).map_err(|_| ReportError("la URL no es válida"))?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", self.token.expose()))
            .map_err(|_| ReportError("el token no es un encabezado válido"))?;
        authorization.set_sensitive(true);
        let mut own = HeaderMap::new();
        own.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        own.insert(AUTHORIZATION, authorization);
        let outbound = Outbound {
            method: Method::POST,
            url,
            own,
            configured: HeaderMap::new(),
            home: None,
            body: Some(record.payload()),
        };
        tokio::time::timeout(
            self.timeout,
            network::fetch(&self.client, outbound, Follow::Any),
        )
        .await
        .map_err(|_| ReportError("tiempo de espera agotado"))?
        .map_err(|_| ReportError("no se pudo enviar"))?;
        Ok(())
    }
}
