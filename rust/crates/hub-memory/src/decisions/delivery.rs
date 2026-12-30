//! Delivery of a decision request to the own account by mail.

use crate::connectors::email_html::{EmailDecision, render_self_email};
use crate::connectors::gmail_send::{GmailSelfSender, SelfMessage, SendOutcome};
use crate::data::new_id;
use crate::decisions::codes::{format_code, normalize_code};
use crate::decisions::contract::{DeliveryReceipt, PublicDecisionRequest, Result};
use crate::decisions::store::{DecisionStore, NativeReceipt, ReserveDeliveryInput};

#[derive(Clone, Debug)]
pub struct GmailDelivery {
    pub request_id: String,
    pub connector_id: String,
    pub subject: String,
    /// Synthesized text of the artifact. The codes are added here, after the synthesis, and never
    /// go back to an agent.
    pub text: String,
}

/// Pending items, reply line with the code and expiry; `None` when nothing is left to decide.
pub fn decision_of(request: &PublicDecisionRequest, code: &str) -> Option<EmailDecision> {
    let pending = request.items.iter().filter(|item| item.state == "pending");
    let items: Vec<(i64, String)> = pending
        .map(|item| (item.ordinal, item.summary.clone()))
        .collect();
    if items.is_empty() {
        return None;
    }
    let shown = format_code(&normalize_code(code).unwrap_or_else(|| code.to_owned()));
    Some(EmailDecision {
        items,
        reply_line: format!(
            "aprobar {shown} 1,2  ·  {shown} ok (todo)  ·  rechazar {shown} 2  ·  {shown} 2=1.5 \
             (corregir)"
        ),
        expires: request.expires_at.clone(),
    })
}

/// Footer with the instruction to reply and the pending items.
pub fn render_decision_footer(request: &PublicDecisionRequest, code: &str) -> String {
    let Some(decision) = decision_of(request, code) else {
        return String::new();
    };
    let mut lines = vec![
        String::new(),
        "---".to_owned(),
        "Para decidir, responde a este mismo mensaje con una sola línea:".to_owned(),
    ];
    let items = decision.items.iter();
    lines.extend(items.map(|(ordinal, summary)| format!("{ordinal}. {summary}")));
    lines.push(decision.reply_line);
    lines.push(format!("Vence: {}", decision.expires));
    lines.join("\n")
}

fn receipt(
    state: &'static str,
    error_code: &'static str,
    outbox_ref: Option<&str>,
) -> DeliveryReceipt {
    DeliveryReceipt {
        state,
        error_code: Some(error_code),
        outbox_ref: outbox_ref.map(str::to_owned),
    }
}

/// Reserve, store `sending`, send and record the receipt. An ambiguous result leaves the delivery
/// `uncertain` with its binding in quarantine; `failed` is only recorded when Google refused the
/// request or there was none. `message_id` replaces the generated `Message-ID`.
pub async fn deliver_decision_by_gmail(
    store: &DecisionStore,
    sender: &GmailSelfSender,
    input: &GmailDelivery,
    message_id: Option<&(dyn Fn() -> String + Send + Sync)>,
) -> Result<DeliveryReceipt> {
    let Some(account) = sender.account(&input.connector_id).await? else {
        return Ok(receipt("failed", "identity_unverified", None));
    };
    let correlation = message_id.map_or_else(
        || format!("<hub-{}@agent-hub.invalid>", new_id()),
        |generate| generate(),
    );
    let reserved = store
        .reserve_delivery(&ReserveDeliveryInput {
            request_id: input.request_id.clone(),
            integration: "gmail".to_owned(),
            account: account.clone(),
            provenance: "oauth-gmail-send".to_owned(),
            correlation,
            ..ReserveDeliveryInput::default()
        })
        .await;
    let reservation = match reserved {
        Ok(reservation) => reservation,
        Err(error) => {
            let Some(code) = error.code() else {
                return Err(error);
            };
            if code == "request_not_open" {
                return Ok(receipt("skipped", code, None));
            }
            let prior = store
                .bindings_of(&input.request_id)?
                .into_iter()
                .rfind(|binding| {
                    binding.integration == "gmail"
                        && binding.account == account
                        && binding.delivery_state != "failed"
                });
            return match prior {
                Some(prior) if code == "delivery_already_dispatched" => {
                    let state = if prior.delivery_state == "sent" {
                        "sent"
                    } else {
                        "uncertain"
                    };
                    Ok(receipt(state, code, None))
                }
                _ => Err(error),
            };
        }
    };
    let delivery = reservation.delivery_id.as_str();
    let in_flight = || receipt("uncertain", "delivery_in_flight", Some(delivery));
    if reservation.state == "sending" || !store.begin_send(delivery)? {
        return Ok(in_flight());
    }
    let request = store.public_request(&input.request_id)?;
    let code = store.code_for(&input.request_id)?;
    let message = SelfMessage {
        message_id: reservation.correlation.clone(),
        subject: input.subject.clone(),
        text: format!(
            "{}\n{}",
            input.text.trim_end_matches(hub_contracts::memory::is_space),
            render_decision_footer(&request, &code)
        ),
        html: Some(render_self_email(
            &input.subject,
            &input.text,
            decision_of(&request, &code).as_ref(),
            None,
        )),
        ..SelfMessage::default()
    };
    let sent = sender
        .send(&input.connector_id, &message, Some(&account))
        .await;
    let (native_id, thread_id) = match sent {
        Err(_) => {
            store.mark_delivery_uncertain(delivery)?;
            return Ok(receipt("uncertain", "send_threw", Some(delivery)));
        }
        Ok(SendOutcome::Failed(reason)) => {
            store.mark_delivery_failed(delivery)?;
            return Ok(receipt("failed", reason, Some(delivery)));
        }
        Ok(SendOutcome::Uncertain(reason)) => {
            store.mark_delivery_uncertain(delivery)?;
            return Ok(receipt("uncertain", reason, Some(delivery)));
        }
        Ok(SendOutcome::Sent {
            native_id,
            thread_id,
        }) => (native_id, thread_id),
    };
    let native = NativeReceipt {
        native_id,
        thread_id,
        ..NativeReceipt::default()
    };
    if store.record_native(delivery, &native).await.is_err() {
        return Ok(receipt("uncertain", "receipt_not_recorded", Some(delivery)));
    }
    Ok(DeliveryReceipt {
        state: "sent",
        outbox_ref: Some(delivery.to_owned()),
        error_code: None,
    })
}
