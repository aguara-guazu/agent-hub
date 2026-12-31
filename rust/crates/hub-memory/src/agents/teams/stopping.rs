//! The fleet while the whole hub stops: what is proven of each process and how it is told to
//! leave.

use hub_contracts::error::check;
use hub_fleet::status::{Fault, State, Status};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::room::id_of;
use super::runtime::{Kept, Runtime};
use crate::data::list;
use crate::error::Result;

/// What is kept alone never proves that a process is gone.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub member_id: String,
    pub plan_id: String,
    pub session_id: Option<String>,
    pub ordinal: f64,
    pub generation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub state: String,
    pub owned: bool,
    pub live: bool,
    pub proof_complete: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Snapshot {
    pub fleet_live: usize,
    pub proof_complete: bool,
    pub members: Vec<Member>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Stopped,
    AlreadyTerminal,
    Uncertain,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Receipt {
    pub member_id: String,
    pub generation: String,
    pub before_state: String,
    pub outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

/// A member with what is kept of its process.
struct Found {
    id: String,
    plan: String,
    session: Option<String>,
    ordinal: f64,
    kept: Option<Kept>,
    /// The generations of which somebody saw the end.
    seen: Vec<String>,
}

impl Runtime {
    /// Of some plans, or of all of them.
    pub async fn snapshot(&self, plans: Option<Vec<String>>) -> Result<Snapshot> {
        let read = self.chat.read(move |room| {
            let plans = plans.filter(|plans| !plans.is_empty());
            let any = plans.is_none().into();
            let query = "SELECT m.id,m.team_id,m.session_id,m.ordinal,m.runtime,(SELECT \
                         json_group_array(i.generation) FROM process_incidents i WHERE \
                         i.subject_kind='fleet_member' AND i.subject_id=m.id AND i.action IN \
                         ('terminated','already_exited')) AS seen FROM chat_team_members m JOIN \
                         chat_team_plans p ON p.id=m.team_id WHERE $1=1 OR p.id IN (SELECT value \
                         FROM json_each($2)) ORDER BY p.id,m.ordinal,m.id";
            let rows = room
                .sql
                .query(query, &[any, list(plans.unwrap_or_default())])?;
            let found = rows.iter().map(|row| {
                let seen = row.text("seen").map(serde_json::from_str::<Vec<Value>>);
                let seen = seen.and_then(std::result::Result::ok).unwrap_or_default();
                let text = |value: &Value| value.as_str().map(str::to_owned);
                Found {
                    id: id_of(row),
                    plan: row.text("team_id").unwrap_or_default().to_owned(),
                    session: row.text("session_id").map(str::to_owned),
                    ordinal: row.number("ordinal").unwrap_or_default(),
                    kept: Kept::of(row),
                    seen: seen.iter().filter_map(text).collect(),
                }
            });
            Ok(found.collect::<Vec<_>>())
        });
        let found = read.await?;
        let processes = self.fleet.live_ids();
        let proof = |member: Found| {
            let is_live = processes.contains(&member.id);
            self.proof(member, is_live)
        };
        let members: Vec<_> = found.into_iter().map(proof).collect();
        Ok(Snapshot {
            fleet_live: self.live().len(),
            proof_complete: members.iter().all(|member| member.proof_complete),
            members,
        })
    }

    fn proof(&self, found: Found, is_live: bool) -> Member {
        let id = found.id;
        let status = self.fleet.status(&id);
        let (current, launching) = {
            let course = self.course();
            let current = course.generations.get(&id).cloned();
            (current, course.launching.contains(&id))
        };
        let kept = found.kept;
        let generation = kept.as_ref().map(Kept::generation);
        let generation = generation.or_else(|| current.clone()).unwrap_or_default();
        let is_current = !generation.is_empty() && current.as_ref() == Some(&generation);
        let owned = status.as_ref().filter(|_| is_current);
        let state = match (launching, owned) {
            (true, _) => "starting".to_owned(),
            (false, Some(status)) => status.state.as_str().to_owned(),
            (false, None) => {
                let kept = kept.as_ref().and_then(|kept| kept.text("state"));
                kept.unwrap_or_else(|| "unowned".to_owned())
            }
        };
        let proof_complete = match owned {
            Some(_) => !["unknown", "failed"].contains(&&*state) || self.fleet.is_gone(&id),
            // One that was never launched has no process to wait for.
            None => {
                launching
                    || kept.is_none()
                    || ["failed", "stopped"].contains(&&*state)
                    || found.seen.contains(&generation)
            }
        };
        let pid = status.as_ref().and_then(|status| status.known.pid);
        let before = || {
            let kept = kept.as_ref()?.0.get("pid")?.to_serde();
            u32::try_from(kept.as_u64()?).ok()
        };
        Member {
            pid: pid.or_else(before),
            plan_id: found.plan,
            session_id: found.session.filter(|session| !session.is_empty()),
            ordinal: found.ordinal,
            owned: owned.is_some() || launching,
            live: is_live || launching,
            member_id: id,
            generation,
            state,
            proof_complete,
        }
    }

    /// From here on nothing begins and nothing is told.
    pub fn begin_stop(&self, stop: &str) -> Result<()> {
        let mut course = self.course();
        let own = course.stopping.as_deref().is_none_or(|held| held == stop);
        check(own, "Otra parada coordinada ya controla la flota.", 409)?;
        course.stopping = Some(stop.to_owned());
        Ok(())
    }

    pub fn end_stop(&self, stop: &str) {
        let mut course = self.course();
        if course.stopping.as_deref() == Some(stop) {
            course.stopping = None;
        }
    }

    pub fn is_stopping(&self) -> bool {
        self.course().stopping.is_some()
    }

    /// One after another, with a receipt for each. Without `force`, who is working is left alone.
    pub async fn stop_in_order(
        &self,
        stop: &str,
        mut members: Vec<Member>,
        force: bool,
    ) -> Result<Vec<Receipt>> {
        self.begin_stop(stop)?;
        members.sort_by(|a, b| {
            let plan = a.plan_id.cmp(&b.plan_id);
            let place = || a.ordinal.total_cmp(&b.ordinal);
            plan.then_with(place)
                .then_with(|| a.member_id.cmp(&b.member_id))
        });
        let mut receipts = Vec::with_capacity(members.len());
        for member in members {
            let (outcome, detail) = self.stop_one(&member, force).await;
            receipts.push(Receipt {
                member_id: member.member_id,
                generation: member.generation,
                before_state: member.state,
                outcome,
                detail,
            });
        }
        Ok(receipts)
    }

    async fn stop_one(&self, member: &Member, force: bool) -> (Outcome, Option<Value>) {
        let id = &member.member_id;
        if force && member.owned && !member.proof_complete {
            return self.left(self.fleet.stop_again(id).await);
        }
        if !member.live {
            return match member.proof_complete {
                true => (Outcome::AlreadyTerminal, None),
                false => (Outcome::Uncertain, None),
            };
        }
        let works = ["starting", "busy", "waiting_input"].contains(&&*member.state);
        if !member.owned || (!force && works) {
            let reason = match member.owned {
                true => "turn_active",
                false => "process_not_owned",
            };
            return (Outcome::Uncertain, Some(json!({ "reason": reason })));
        }
        self.left(self.fleet.stop(id).await)
    }

    fn left(&self, stopped: Result<Status, Fault>) -> (Outcome, Option<Value>) {
        match stopped {
            Ok(status)
                if status.state == State::Stopped
                    || (status.state == State::Failed && self.fleet.is_gone(&status.id)) =>
            {
                (Outcome::Stopped, None)
            }
            Ok(status) => {
                let code = status.known.error_code;
                let detail = json!({ "state": status.state.as_str(), "error_code": code });
                (Outcome::Uncertain, Some(detail))
            }
            Err(Fault(code)) => (Outcome::Uncertain, Some(json!({ "reason": code }))),
        }
    }
}
