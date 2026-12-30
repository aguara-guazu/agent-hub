//! The members that stopped because their quota ran out go on once it comes back. Each process
//! that failed gets one attempt, with the same account and model.

use std::collections::BTreeMap;

use hub_contracts::core::sha256;
use hub_js::{JsValue, parse_date, stringify};
use hub_store::Row;
use serde_json::{Value, json};

use super::super::access::iso;
use super::super::allowance::{Allowance, State, Transition};
use super::super::quota::TeamNotice;
use super::super::room::{Room, id_of};
use super::Teams;
use super::launch::{Reason, Verdict};
use super::leaders::Continued;
use super::runtime::Kept;
use crate::data::{js, new_id, object};
use crate::error::Result;
use crate::sql::text;

/// It has nothing of the task: the conversation is what tells it.
const GO_ON: &str =
    "Quota restored: resume exactly your current task; check inbox and last work_update.";
/// A program may tell its limit after it stopped.
const TOLD_LATE_MS: i64 = 120_000;

/// How the hub knows that the quota is why it stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Evidence {
    Protocol,
    Observed,
}

impl Evidence {
    fn as_str(self) -> &'static str {
        match self {
            Self::Protocol => "protocol",
            Self::Observed => "protocol+quota_observation",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovered {
    Resumed,
    /// In another conversation, in the same folder.
    Restarted,
    Unsupported,
    Failed,
    Skipped,
}

impl Recovered {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resumed => "resumed",
            Self::Restarted => "restarted",
            Self::Unsupported => "unsupported",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

/// What became of a member.
#[derive(Clone, Debug)]
pub struct Recovery {
    pub member: String,
    pub team: String,
    pub worktree: String,
    pub cli: String,
    pub model: String,
    /// Of the process that failed.
    pub generation: String,
    pub result: Recovered,
    pub reason: &'static str,
}

impl Recovery {
    fn to(mut self, result: Recovered, reason: &'static str) -> Self {
        self.result = result;
        self.reason = reason;
        self
    }

    fn told(&self) -> JsValue {
        object([
            ("member_id", js(self.member.as_str())),
            ("worktree_name", js(self.worktree.as_str())),
            ("cli", js(self.cli.as_str())),
            ("model", js(self.model.as_str())),
            ("result", js(self.result.as_str())),
            ("reason", js(self.reason)),
        ])
    }
}

struct Failure {
    evidence: Evidence,
    pool: Option<String>,
}

/// Codex tells why it stopped. Of Claude Code only what the hub saw of its quota around the
/// failure tells it. Nothing tells it of the rest.
fn failure_of(room: &Room<'_, '_>, kept: &Kept) -> Result<Option<Failure>> {
    let (cli, model) = (kept.text("cli"), kept.text("model"));
    let (Some(cli), Some(model)) = (cli, model) else {
        return Ok(None);
    };
    let at = kept.text("updated_at").and_then(|at| parse_date(&at));
    let quotas = Allowance {
        sql: room.sql,
        now: room.now,
    };
    let pool = || {
        at.map_or(Ok(None), |at| {
            quotas.stopped_at(&cli, &model, at, TOLD_LATE_MS)
        })
    };
    if cli == "codex_cli" && kept.is("error_cause", "quota_exhausted") {
        return Ok(Some(Failure {
            evidence: Evidence::Protocol,
            pool: pool()?,
        }));
    }
    let failed = cli == "claude_code"
        && kept.is("error_code", "fleet_turn_failed")
        && !kept.is("error_cause", "login_required");
    if !failed {
        return Ok(None);
    }
    Ok(pool()?.map(|pool| Failure {
        evidence: Evidence::Observed,
        pool: Some(pool),
    }))
}

fn is_usable(state: State) -> bool {
    matches!(state, State::Available | State::Low)
}

/// What is written down of each attempt.
struct Attempt {
    named: Recovery,
    session: Option<String>,
    detail: Value,
}

impl Attempt {
    /// `false` when that process already had this one.
    fn claim(&self, room: &Room<'_, '_>, cause: &str) -> Result<bool> {
        let named = &self.named;
        let claimed = room.sql.query(
            "INSERT INTO process_incidents(id,subject_kind,subject_id,generation,team_id,\
             member_id,session_id,cause,action,observed_at,detail) VALUES($1,'fleet_member',$2,\
             $3,$4,$2,$5,$6,'none',$7,$8) ON CONFLICT DO NOTHING RETURNING id",
            &[
                new_id().into(),
                named.member.as_str().into(),
                named.generation.as_str().into(),
                named.team.as_str().into(),
                self.session.clone().into(),
                cause.into(),
                iso(room.now).into(),
                self.detail.to_string().into(),
            ],
        )?;
        Ok(!claimed.is_empty())
    }

    /// Always later than what it had, so that whoever looks for what is new finds it.
    fn settle(
        &self,
        room: &Room<'_, '_>,
        action: &str,
        reason: Option<&str>,
        instead: Option<&str>,
    ) -> Result<()> {
        let mut detail = self.detail.clone();
        if let Some(reason) = reason {
            detail["reason"] = reason.into();
        }
        if let Some(instead) = instead {
            detail["fallback"] = instead.into();
        }
        room.sql.query(
            "UPDATE process_incidents SET action=$3,observed_at=CASE WHEN observed_at >= $4 THEN \
             strftime('%Y-%m-%dT%H:%M:%fZ',julianday(observed_at)+1.0/86400000.0) ELSE $4 END,\
             detail=json_patch(detail,$5) WHERE subject_kind='fleet_member' AND subject_id=$1 AND \
             generation=$2 AND cause='quota_resume'",
            &[
                self.named.member.as_str().into(),
                self.named.generation.as_str().into(),
                action.into(),
                iso(room.now).into(),
                detail.to_string().into(),
            ],
        )?;
        Ok(())
    }
}

/// Before anything is tried.
enum Seen {
    Skip(Recovery),
    Worth(Attempt),
}

fn look(room: &Room<'_, '_>, member: &Row, kept: &Kept, named: Recovery) -> Result<Seen> {
    let skip = |named: Recovery, why| Ok(Seen::Skip(named.to(Recovered::Skipped, why)));
    let Some(failure) = failure_of(room, kept)? else {
        return skip(named, "generic_failure");
    };
    let Some(pool) = failure.pool else {
        return skip(named, "pool_not_identified");
    };
    let detail = json!({
        "evidence": failure.evidence.as_str(), "pool_key": pool, "cli": named.cli,
        "model": named.model,
    });
    let attempt = Attempt {
        session: crate::sql::one(
            room.sql,
            "SELECT session_id FROM chat_team_members WHERE id=$1",
            &[member.text("id").into()],
        )?
        .and_then(|row| super::plans::some(&row, "session_id")),
        named,
        detail,
    };
    attempt.claim(room, "quota_exhausted")?;
    let quotas = Allowance {
        sql: room.sql,
        now: room.now,
    };
    let now = quotas.of_program(&attempt.named.cli, Some(&attempt.named.model))?;
    let is_back = is_usable(now.status)
        && now
            .pools
            .iter()
            .any(|it| it.id == pool && is_usable(it.status));
    if !is_back {
        return skip(attempt.named, "quota_not_recovered");
    }
    Ok(Seen::Worth(attempt))
}

/// The same for the same members in the same state, so that a notice is left once.
fn episode(mut pairs: Vec<[&str; 2]>) -> String {
    pairs.sort_unstable();
    let pairs = pairs
        .into_iter()
        .map(|pair| js(pair.map(str::to_owned).to_vec()));
    let text = stringify(&JsValue::Array(pairs.collect()));
    let mut hash = sha256(text.as_bytes());
    hash.truncate(16);
    hash
}

impl Teams {
    /// Of the programs whose quota came back.
    pub async fn quota_changed(&self, changes: &[Transition]) -> Result<Vec<Recovery>> {
        let back: Vec<_> = changes.iter().filter(|it| it.restores()).collect();
        let clis: Vec<_> = back.iter().flat_map(|it| it.clis.clone()).collect();
        if clis.is_empty() {
            return Ok(Vec::new());
        }
        let mut ids: Vec<_> = back.iter().map(|it| it.id.as_str()).collect();
        ids.sort_unstable();
        self.recover(Some(clis), &ids.join(","), false).await
    }

    /// Also of the quota that came back while the hub was not there. Only then a member whose
    /// conversation cannot go on begins another one.
    pub async fn recover_all(&self) -> Result<Vec<Recovery>> {
        self.recover(None, "sweep", true).await
    }

    async fn recover(
        &self,
        clis: Option<Vec<String>>,
        trigger: &str,
        may_start_over: bool,
    ) -> Result<Vec<Recovery>> {
        let read = self.read(|_, room| {
            let query = "SELECT m.id,m.team_id,m.worktree_name,m.runtime FROM chat_team_members m \
                         JOIN chat_team_plans t ON t.id=m.team_id WHERE m.state='joined' AND \
                         m.runtime IS NOT NULL AND t.state NOT IN \
                         ('paused','cancelled','completed','prepared') ORDER BY \
                         m.team_id,m.ordinal";
            Ok(room.sql.query(query, &[])?)
        });
        let mut told = Vec::new();
        for member in read.await? {
            let Some(kept) = Kept::of(&member).filter(|kept| kept.is("state", "failed")) else {
                continue;
            };
            let cli = kept.text("cli").unwrap_or_default();
            if clis.as_ref().is_some_and(|clis| !clis.contains(&cli)) {
                continue;
            }
            let named = Recovery {
                member: id_of(&member),
                team: text(&member, "team_id"),
                worktree: text(&member, "worktree_name"),
                model: kept.text("model").unwrap_or_default(),
                generation: kept.generation(),
                cli,
                result: Recovered::Skipped,
                reason: "",
            };
            let write = self.write(move |_, room| look(room, &member, &kept, named));
            told.push(match write.await? {
                Seen::Skip(named) => named,
                Seen::Worth(attempt) => self.attempt(attempt, may_start_over).await?,
            });
        }
        self.tell_leaders(&told, trigger).await?;
        Ok(told)
    }

    async fn attempt(&self, attempt: Attempt, may_start_over: bool) -> Result<Recovery> {
        let runtime = &self.0.runtime;
        let named = attempt.named.clone();
        // The only attempt is not spent on what may change in a minute.
        let verdict = runtime.verdict(&named.member).await?;
        let (ready, reason) = (matches!(verdict, Verdict::Ready(_)), verdict.reason());
        if !ready && !matches!(verdict, Verdict::Unsupported(_)) {
            return Ok(named.to(Recovered::Skipped, verdict.kind()));
        }
        drop(verdict);
        let write = self.write(move |_, room| {
            let first = attempt.claim(room, "quota_resume")?;
            Ok((attempt, first))
        });
        let (attempt, first) = write.await?;
        if !first {
            return Ok(named.to(Recovered::Skipped, "already_attempted"));
        }
        if !ready {
            return self.instead(attempt, reason, may_start_over).await;
        }
        let failure = match runtime.resume(&named.member, GO_ON).await {
            Ok(_) => {
                let write = self.write(move |_, room| attempt.settle(room, "resumed", None, None));
                write.await?;
                return Ok(named.to(Recovered::Resumed, "exclusive_resume"));
            }
            Err(failure) => failure.reason,
        };
        let same = [Reason::Exclusive, Reason::KiroSession];
        if failure.is_some_and(|reason| !same.contains(&reason)) {
            return self.instead(attempt, failure, may_start_over).await;
        }
        let reason = failure.map(Reason::as_str);
        let write = self.write(move |_, room| attempt.settle(room, "resume_failed", reason, None));
        write.await?;
        Ok(named.to(Recovered::Failed, reason.unwrap_or("resume_failed")))
    }

    /// Its program cannot go on with the conversation.
    async fn instead(
        &self,
        attempt: Attempt,
        reason: Option<Reason>,
        may_start_over: bool,
    ) -> Result<Recovery> {
        let named = attempt.named.clone();
        let again = match may_start_over {
            true => Some(self.start_over(&named.member, &named.generation).await),
            false => None,
        };
        let reason = reason.map(Reason::as_str);
        let (told, outcome) = match again {
            Some(Continued::Restarted) => (
                Some("restarted"),
                (Recovered::Restarted, "new_conversation"),
            ),
            Some(Continued::Refused) => (
                Some("refused"),
                (Recovered::Unsupported, "fallback_refused"),
            ),
            Some(Continued::Failed) => {
                (Some("failed"), (Recovered::Unsupported, "fallback_failed"))
            }
            None => (
                None,
                (
                    Recovered::Unsupported,
                    reason.unwrap_or("resume_unsupported"),
                ),
            ),
        };
        let write =
            self.write(move |_, room| attempt.settle(room, "resume_unsupported", reason, told));
        write.await?;
        Ok(named.to(outcome.0, outcome.1))
    }

    /// One notice for each team, of what the hub tried or of who leads being gone.
    async fn tell_leaders(&self, told: &[Recovery], trigger: &str) -> Result<()> {
        let mut tried: BTreeMap<&str, Vec<&Recovery>> = BTreeMap::new();
        let mut waiting = tried.clone();
        for one in told {
            let of = match (one.result, one.reason) {
                (Recovered::Skipped, "leader_closed") => &mut waiting,
                (Recovered::Skipped, _) => continue,
                _ => &mut tried,
            };
            of.entry(&one.team).or_default().push(one);
        }
        let mut notices = Vec::new();
        for (team, members) in waiting {
            let pairs = members.iter().map(|it| [&*it.member, &*it.generation]);
            let key = format!("leader_closed:{team}:{}", episode(pairs.collect()));
            let names: Vec<_> = members.iter().map(|it| it.worktree.clone()).collect();
            notices.push((team.to_owned(), key, Err(names)));
        }
        for (team, members) in tried {
            let pairs = members.iter().map(|it| [&*it.member, it.result.as_str()]);
            let episode = episode(pairs.collect());
            let key = format!("fleet_resumption:{team}:{trigger}:{episode}");
            let members: Vec<_> = members.iter().map(|it| it.told()).collect();
            notices.push((team.to_owned(), key, Ok(members)));
        }
        let mut changed = false;
        for (team, key, what) in notices {
            let write = self.write(move |_, room| {
                let notice = TeamNotice {
                    key,
                    team,
                    observed_at: iso(room.now),
                };
                match what {
                    Ok(members) => room.tell_resumption(&notice, members),
                    Err(names) => room.tell_leader_gone(&notice, &names),
                }
            });
            // A notice that is not left does not undo what was done.
            changed |= write.await.unwrap_or(false);
        }
        if changed {
            self.0.chat.changed();
        }
        Ok(())
    }
}
