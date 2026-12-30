//! A member that ended its first turn without joining gets one more invitation, once.

use std::sync::PoisonError;

use hub_js::parse_date;
use hub_store::Row;
use serde_json::json;

use super::super::guidance::RESIDENT_APPROVAL;
use super::super::room::{Room, id_of};
use super::plans::{Invitation, generation, some};
use super::rules::{Trail, is_active};
use super::runtime::Unsent;
use super::{Inner, Teams};
use crate::data::head;
use crate::error::Result;
use crate::sql::{one, text, texts};

/// What it was already asked for, with this process.
const ASKED: &str = "onboarding_retry";
const ASK_FAILED: &str = "onboarding_retry_failed";
const NOT_JOINED: &str = "onboarding_not_joined";

enum Step {
    Nothing,
    /// Its launch is not written down yet.
    Later,
    Ask {
        member: Box<Row>,
        failed_before: bool,
    },
}

fn is_waiting(member: &Row, generation_now: &str) -> bool {
    is_active(&text(member, "team_state"))
        && member.text("session_id").is_none()
        && member.text("invitation_used_at").is_none()
        && generation(member).as_deref() == Some(generation_now)
}

impl Inner {
    fn member_to_ask(&self, room: &Room<'_, '_>, member: &str) -> Result<Option<Row>> {
        let query = "SELECT m.*,p.state AS team_state,p.approval_source,\
                     p.plan->>'resident_project_id' AS resident FROM chat_team_members m JOIN \
                     chat_team_plans p ON p.id=m.team_id WHERE m.id=$1";
        one(room.sql, query, &[member.into()])
    }

    fn still_allowed(&self, room: &Room<'_, '_>, member: &Row) -> Result<()> {
        match member.text("approval_source") {
            Some(RESIDENT_APPROVAL) => self.require_resident(room, member.text("resident"), true),
            _ => Ok(()),
        }
    }

    fn first_step(&self, room: &Room<'_, '_>, id: &str, now: &str) -> Result<Step> {
        let member = self.member_to_ask(room, id)?;
        let waiting = |member: &Row| is_waiting(member, now) && self.runtime.is_enabled();
        let Some(member) = member.filter(waiting) else {
            return Ok(Step::Nothing);
        };
        self.still_allowed(room, &member)?;
        if member.text("state") == Some("launch_intent") {
            return Ok(Step::Later);
        }
        if member.text("state") != Some("accepted") || some(&member, "launch_handle").is_none() {
            return Ok(Step::Nothing);
        }
        let query = "SELECT type FROM chat_team_events WHERE member_id=$1 AND type IN \
                     ('onboarding_retry','onboarding_retry_failed','onboarding_not_joined') AND \
                     json_extract(payload,'$.generation')=$2";
        let done = texts(&room.sql.query(query, &[id.into(), now.into()])?, "type");
        let has = |what: &str| done.iter().any(|it| it == what);
        if has(NOT_JOINED) {
            return Ok(Step::Nothing);
        }
        if has(ASKED) {
            let trail = Trail::unsigned(&text(&member, "team_id"), None);
            let detail = json!({ "generation": now });
            trail.note(room.sql, Some(id), NOT_JOINED, detail)?;
            return Ok(Step::Nothing);
        }
        Ok(Step::Ask {
            member: Box::new(member),
            failed_before: has(ASK_FAILED),
        })
    }

    /// A new invitation in the place of the one that it has. `None` when something changed.
    fn invite_again(
        &self,
        room: &Room<'_, '_>,
        id: &str,
        now: &str,
        next: &str,
    ) -> Result<Option<(String, String)>> {
        let member = self.member_to_ask(room, id)?;
        let member = member.filter(|member| {
            let expires = member.text("invitation_expires_at").and_then(parse_date);
            is_waiting(member, now)
                && self.runtime.is_enabled()
                && member.text("state") == Some("accepted")
                && some(member, "launch_handle").is_some()
                && expires > Some(room.now)
        });
        let before = member.as_ref().and_then(|member| {
            let hash = some(member, "invitation_hash")?;
            Some((hash, text(member, "invitation_expires_at")))
        });
        let (Some(member), Some(before)) = (member, before) else {
            return Ok(None);
        };
        self.still_allowed(room, &member)?;
        let expires = Invitation::expires(room.now);
        set_invitation(room, id, next, &expires, &before.0)?;
        Ok(Some(before))
    }
}

/// Only in the place of the one that is known.
fn set_invitation(
    room: &Room<'_, '_>,
    id: &str,
    hash: &str,
    expires: &str,
    before: &str,
) -> Result<()> {
    let query = "UPDATE chat_team_members SET invitation_hash=$2,invitation_expires_at=$3,\
                 updated_at=now() WHERE id=$1 AND session_id IS NULL AND invitation_used_at IS \
                 NULL AND invitation_hash=$4";
    let values = [id, hash, expires, before].map(Into::into);
    room.sql.query(query, &values)?;
    Ok(())
}

impl Teams {
    pub(super) fn hear_unjoined(&self) {
        let own = std::sync::Arc::downgrade(&self.0);
        self.0
            .runtime
            .when_unjoined(Box::new(move |member, generation| {
                let own = own.clone();
                Box::pin(async move {
                    if let Some(own) = own.upgrade() {
                        // Without it the member is told as it is: accepted and without a session.
                        let _ = Teams(own).ask_again(&member, &generation).await;
                    }
                })
            }));
    }

    pub(super) fn forget_unjoined(&self, member: &str) {
        let waiting = self.0.unjoined.lock();
        waiting
            .unwrap_or_else(PoisonError::into_inner)
            .remove(member);
    }

    /// Once the launch of a member is written down.
    pub(super) fn retry_unjoined(&self, member: &str) {
        let waiting = self.0.unjoined.lock();
        let waiting = waiting
            .unwrap_or_else(PoisonError::into_inner)
            .remove(member);
        for generation in waiting.into_iter().flatten() {
            let (teams, member) = (self.clone(), member.to_owned());
            tokio::spawn(async move {
                let _ = teams.ask_again(&member, &generation).await;
            });
        }
    }

    async fn ask_again(&self, member: &str, generation: &str) -> Result<()> {
        let _turn = self.0.serial.turn(member).await;
        let (id, now) = (member.to_owned(), generation.to_owned());
        let step = self.write(move |own, room| own.first_step(room, &id, &now));
        let (row, failed_before) = match step.await? {
            Step::Nothing => return Ok(()),
            Step::Later => {
                let waiting = self.0.unjoined.lock();
                let mut waiting = waiting.unwrap_or_else(PoisonError::into_inner);
                let waiting = waiting.entry(member.to_owned()).or_default();
                waiting.insert(generation.to_owned());
                return Ok(());
            }
            Step::Ask {
                member,
                failed_before,
            } => (member, failed_before),
        };
        // The process may have changed since it told that it was free.
        let kept = self.0.runtime.status(member).await.ok().flatten();
        let is_free =
            kept.is_some_and(|kept| kept.generation() == generation && kept.is("state", "idle"));
        if !is_free {
            return Ok(());
        }
        let invitation = Invitation::new()?;
        let (id, now) = (member.to_owned(), generation.to_owned());
        let next = invitation.hash.clone();
        let write = self.write(move |own, room| {
            let before = own.invite_again(room, &id, &now, &next)?;
            let query = "SELECT 1 FROM chat_team_events WHERE member_id=$1 AND type='joined' \
                         LIMIT 1";
            let again = room.has(query, &[id.into()])?;
            Ok(before.map(|before| (before, again)))
        });
        let Some(((hash, expires), again)) = write.await? else {
            return Ok(());
        };
        let prompt = self.first_prompt(&invitation.token, again, None);
        let not_yet = "Agent Hub: you have not joined your team yet. ";
        let prompt = prompt.replacen("Agent Hub: ", not_yet, 1);
        let sent = self.0.runtime.send(member, &prompt).await;
        let reason = match sent {
            Ok(status) if !status.state.ended() => None,
            Ok(status) => Some(format!("send_{}", status.state.as_str())),
            Err(Unsent::Fault(fault)) => Some(fault.0.to_owned()),
            Err(Unsent::Refused(error)) => {
                let told = error.to_string();
                let told = told.replace(&invitation.token, "[redacted]");
                let first = told
                    .split(|it: char| it.is_whitespace() || it == ':')
                    .next();
                Some(head(first.unwrap_or_default(), 80).to_string_lossy())
            }
        };
        let trail = Trail::unsigned(&text(&row, "team_id"), None);
        let (id, generation) = (id_of(&row), generation.to_owned());
        let write = self.write(move |_, room| {
            let mut detail = json!({ "generation": generation });
            let what = match (&reason, failed_before) {
                (None, _) => ASKED,
                (Some(_), false) => ASK_FAILED,
                (Some(_), true) => NOT_JOINED,
            };
            if let Some(reason) = reason {
                // Nothing tells that it arrived: the member still has the one from before.
                set_invitation(room, &id, &hash, &expires, &invitation.hash)?;
                detail["reason"] = reason.into();
            }
            trail.note(room.sql, Some(&id), what, detail)
        });
        write.await
    }
}
