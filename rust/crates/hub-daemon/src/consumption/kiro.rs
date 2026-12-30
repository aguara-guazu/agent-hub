//! The usage a Kiro ACP session reports in its updates (`usage-consumption/kiro.ts`).

use hub_contracts::usage::{ConsumptionEvent, KiroSessionContext, parse_kiro_session_info};
use serde_json::Value;

/// The observer of the `session/update` packets of one session. A format mismatch is told once and
/// the session stays without data.
pub struct KiroConsumptionObserver {
    hub_session_id: String,
    native_session_id: String,
    model: Option<String>,
    sequence: i64,
    last_context_pct: Option<f64>,
    warned: bool,
}

impl KiroConsumptionObserver {
    pub fn new(hub_session_id: &str, native_session_id: &str, model: Option<&str>) -> Self {
        Self {
            hub_session_id: hub_session_id.into(),
            native_session_id: native_session_id.into(),
            model: model.map(str::to_owned),
            sequence: 0,
            last_context_pct: None,
            warned: false,
        }
    }

    /// The event to ingest; `Err` is the reason of the only warning of this observer.
    pub fn observe(&mut self, update: &Value) -> Result<Option<ConsumptionEvent>, &'static str> {
        self.sequence += 1;
        let at = hub_contracts::core::now_iso();
        let context = KiroSessionContext {
            hub_session_id: &self.hub_session_id,
            native_session_id: &self.native_session_id,
            seq: self.sequence,
            at: &at,
            last_context_pct: self.last_context_pct,
        };
        let Some(parsed) = parse_kiro_session_info(update, &context) else {
            if std::mem::replace(&mut self.warned, true) {
                return Ok(None);
            }
            return Err("format_mismatch");
        };
        if parsed.context_pct.is_some() {
            self.last_context_pct = parsed.context_pct;
        }
        Ok(parsed.event.map(|mut event| {
            event.model.clone_from(&self.model);
            event
        }))
    }
}
