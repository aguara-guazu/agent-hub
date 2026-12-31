//! Delivery of an artifact through an own channel. The destination never comes from the caller.

use std::sync::Arc;

use hub_memory::Reply;
use hub_memory::connectors::email_html::render_self_email;
use hub_memory::connectors::gmail_send::{GmailSelfSender, SelfMessage, SendOutcome, SenderStatus};
use hub_memory::data::new_id;
use hub_memory::decisions::contract::{
    DecisionError, DeliveryReceipt, Exclusion, ExclusionSink, Result,
};
use hub_memory::decisions::delivery::{GmailDelivery, deliver_decision_by_gmail};
use hub_memory::decisions::store::DecisionStore;
use hub_memory::schedules::contract::{Availabilities, Availability};

use super::slack::{SlackAvailability, SlackSelf};

/// What the schedules kept of a run.
#[derive(Clone, Debug)]
pub struct Artifact {
    pub kind: String,
    pub title: String,
    pub body_md: String,
    /// The decision request, when the artifact proposes actions.
    pub decision_request_ref: Option<String>,
}

pub trait Artifacts: Send + Sync {
    fn load<'a>(
        &'a self,
        run_id: &'a str,
        artifact_id: &'a str,
    ) -> Reply<'a, Option<Artifact>, DecisionError>;
}

/// The Google sources that can send or only read mail.
pub trait MailSources: Send + Sync {
    /// The source with sending turned on.
    fn sender(&self) -> Reply<'_, Option<String>, DecisionError>;

    /// A source that reads mail while none sends, with the account of its last sync.
    fn awaiting_send(&self) -> Reply<'_, Option<Option<String>>, DecisionError>;
}

/// The reminders of the assistants that the brief carries by mail; empty when they are off.
pub trait Reminders: Send + Sync {
    fn brief(&self) -> Reply<'_, String, DecisionError>;
}

pub struct Deliveries {
    pub store: Arc<DecisionStore>,
    pub artifacts: Arc<dyn Artifacts>,
    pub reminders: Arc<dyn Reminders>,
    pub exclusions: Arc<dyn ExclusionSink>,
    pub slack: SlackSelf,
    pub mail: Arc<GmailSelfSender>,
    pub sources: Arc<dyn MailSources>,
}

fn off(reason: &str, destination: Option<String>) -> Availability {
    Availability {
        available: false,
        reason: Some(reason.to_owned()),
        destination,
    }
}

fn on(destination: Option<String>) -> Availability {
    Availability {
        available: true,
        reason: None,
        destination,
    }
}

fn receipt(state: &'static str, error_code: Option<&'static str>) -> DeliveryReceipt {
    DeliveryReceipt {
        state,
        error_code,
        outbox_ref: None,
    }
}

impl Deliveries {
    pub async fn available(&self) -> Result<Availabilities> {
        let gmail_self = match self.sources.sender().await? {
            Some(connector) => match self.mail.status(&connector).await? {
                SenderStatus::Ok { account } => on(Some(account)),
                SenderStatus::ScopeMissing => off("scope_missing", None),
                SenderStatus::IdentityUnverified => off("identity_unverified", None),
            },
            None => match self.sources.awaiting_send().await? {
                Some(account) => off("scope_missing", account.filter(|one| !one.is_empty())),
                None => off("not_connected", None),
            },
        };
        let slack_self = match self.slack.available().await {
            SlackAvailability::Ready { .. } => on(None),
            SlackAvailability::Off(reason) => off(reason, None),
        };
        Ok(Availabilities {
            gmail_self,
            slack_self,
        })
    }

    /// Without a decision request, the artifact goes as a control message left out of ingestion.
    async fn mail_plain(&self, connector: &str, artifact: &Artifact) -> Result<DeliveryReceipt> {
        let account = match self.mail.status(connector).await? {
            SenderStatus::Ok { account } => account,
            SenderStatus::ScopeMissing => return Ok(receipt("failed", Some("scope_missing"))),
            SenderStatus::IdentityUnverified => {
                return Ok(receipt("failed", Some("identity_unverified")));
            }
        };
        let excluded = |kind, native_id: &str| Exclusion {
            integration: "gmail".to_owned(),
            account: account.clone(),
            kind,
            native_id: native_id.to_owned(),
        };
        let message_id = format!("<hub-{}@agent-hub.invalid>", new_id());
        let own = vec![excluded("rfc_message_id", &message_id)];
        if self.exclusions.add(own).await.is_err() {
            return Ok(receipt("failed", Some("exclusion_not_recorded")));
        }
        let message = SelfMessage {
            message_id,
            subject: artifact.title.clone(),
            text: artifact.body_md.clone(),
            html: Some(render_self_email(
                &artifact.title,
                &artifact.body_md,
                None,
                None,
            )),
            ..SelfMessage::default()
        };
        let outcome = self.mail.send(connector, &message, Some(&account)).await?;
        let (native_id, thread_id) = match outcome {
            SendOutcome::Failed(reason) => return Ok(receipt("failed", Some(reason))),
            SendOutcome::Uncertain(reason) => return Ok(receipt("uncertain", Some(reason))),
            SendOutcome::Sent {
                native_id,
                thread_id,
            } => (native_id, thread_id),
        };
        let mut sent = vec![excluded("message", &native_id)];
        let thread = thread_id.filter(|thread| !thread.is_empty());
        sent.extend(thread.map(|thread| excluded("thread", &thread)));
        let recorded = self.exclusions.add(sent).await.is_ok();
        Ok(receipt(
            "sent",
            (!recorded).then_some("exclusion_not_recorded"),
        ))
    }

    pub async fn deliver(
        &self,
        run_id: &str,
        artifact_id: &str,
        target: &str,
    ) -> Result<DeliveryReceipt> {
        let by_mail = match target {
            "gmail_self" => true,
            "slack_self" => false,
            _ => return Ok(receipt("failed", Some("target_not_allowed"))),
        };
        let Some(mut artifact) = self.artifacts.load(run_id, artifact_id).await? else {
            return Ok(receipt("failed", Some("artifact_missing")));
        };
        if by_mail && artifact.kind == "brief" {
            let reminders = self.reminders.brief().await?;
            if !reminders.is_empty() {
                artifact.body_md = format!("{}\n\n{reminders}", artifact.body_md);
            }
        }
        let request = artifact.decision_request_ref.as_deref();
        let request = request.filter(|request| !request.is_empty());
        let text = format!("{}\n\n{}", artifact.title, artifact.body_md);
        if !by_mail {
            return match request {
                Some(request) => self.slack.deliver(request, &text).await,
                None => Ok(self.slack.deliver_plain(&text).await),
            };
        }
        let Some(connector_id) = self.sources.sender().await? else {
            return Ok(receipt("failed", Some("not_connected")));
        };
        let Some(request) = request else {
            return self.mail_plain(&connector_id, &artifact).await;
        };
        let input = GmailDelivery {
            request_id: request.to_owned(),
            connector_id,
            subject: artifact.title.clone(),
            text: artifact.body_md.clone(),
        };
        deliver_decision_by_gmail(&self.store, &self.mail, &input, None).await
    }
}
