//! The answer to `positions_request` (`sharing/network.ts`), which a hub sends after restoring a
//! backup to be told everything again.

use hub_js::JsValue;

use crate::schema::is_uuid;
use crate::{NetError, NetFuture, PeerSession};

/// What a hub tells a peer that asks for it again. Both calls send their own frames.
pub trait ExchangePort: Send + Sync {
    /// Offers every shared project again, including the ones already offered on this connection.
    fn offer_again(&self) -> NetFuture<'_, ()>;
    /// Announces the channel logs again, forgetting what was told and heard on this connection.
    fn exchange(&self) -> NetFuture<'_, ()>;
}

impl PeerSession {
    /// Sends what the port holds and then `positions_sent`. An error means that the connection is
    /// to be closed, which includes a request from a peer without `POSITIONS_V1`.
    pub async fn answer_positions_request(
        &self,
        frame: &JsValue,
        port: &dyn ExchangePort,
    ) -> Result<(), NetError> {
        let request = self
            .positions
            .then(|| frame.get("request"))
            .flatten()
            .and_then(JsValue::as_str_units)
            .and_then(hub_js::JsString::to_utf8)
            .filter(|request| is_uuid(request))
            .ok_or_else(|| {
                NetError::invalid("positions_request_invalid", "Mensaje P2P desconocido")
            })?;
        port.offer_again().await?;
        port.exchange().await?;
        self.send(&JsValue::Object(vec![
            ("type".into(), JsValue::String("positions_sent".into())),
            ("request".into(), JsValue::String(request.as_str().into())),
        ]))
        .await
    }
}
