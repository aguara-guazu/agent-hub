//! What a stop does next, looked at again after every answer, when a copy ends and when its time
//! comes.

use std::sync::Arc;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_store::Param;
use serde_json::{Value, json};

use super::record::{self, AUTHORITY, Cause, Stop};
use super::{
    AGAIN, Copy, DEADLINE_MS, Held, LEAST_WAIT_MS, LOOK_AT_CANCEL_MS, LOOK_AT_DRAIN_MS, READY_MS,
    RENEW_MS, Stops, conflict, withdraw,
};
use crate::agents::access::iso;
use crate::agents::teams::stopping::{Member, Outcome, Receipt, Snapshot};
use crate::cancel::{Cancel, CancelHandle};
use crate::data::{js, new_id};
use crate::error::{Error, Result};

/// The copy of who leaves is optional: it does not make the person wait for more than this.
const COPY_WAIT: Duration = Duration::from_secs(30);
/// Between two attempts to end what does not end.
const BACKOFF_MS: [i64; 3] = [5_000, 15_000, 30_000];
/// With this many attempts the hub leaves anyway.
const ATTEMPTS: f64 = 4.0;

/// The id of a copy, or why there is none.
pub(super) type Copied = Result<String, Failure>;

#[derive(Clone)]
pub(super) struct Failure {
    message: String,
    code: Option<String>,
}

impl Failure {
    fn new(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            code: None,
        }
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self {
            message: error.to_string(),
            code: error.code(),
        }
    }
}

enum Next {
    Again,
    Rest,
}

fn millis(wait: i64) -> Duration {
    Duration::from_millis(wait.unsigned_abs())
}

impl Stops {
    /// When to look again if nobody asks before.
    fn next_look(&self, held: &Held, stop: &Stop) -> Option<i64> {
        if stop.is_over() || stop.is(&["applied"]) {
            return None;
        }
        let now = self.now();
        let (deadline, drains) = (stop.at("deadline_at"), stop.is_draining());
        let ready = || stop.at("ready_at").map(|ready| ready + READY_MS);
        let own = match stop.at("force_next_at") {
            Some(retry) => Some(retry),
            None if stop.is(&["ready"]) => match (drains, stop.is_update()) {
                (true, _) => None,
                (false, true) => deadline,
                (false, false) => ready(),
            },
            None if stop.text("grace_started_at").is_some() && !stop.is_update() => {
                stop.at("force_at").or(deadline)
            }
            None => deadline,
        };
        let renews = stop.owner() == Some("coordinator");
        let cancels = held.cancelling.contains_key(stop.id());
        let looks = [
            own,
            renews.then_some(now + RENEW_MS),
            drains.then_some(now + LOOK_AT_DRAIN_MS),
            // The desktop may have stopped asking before the copy opened the door.
            cancels.then_some(now + LOOK_AT_CANCEL_MS),
        ];
        let next = looks.into_iter().flatten().min()?;
        Some((next - now).max(LEAST_WAIT_MS))
    }

    pub(super) fn arm(&self, held: &mut Held, stop: &Stop) {
        if let Some(timer) = held.timer.take() {
            timer.abort();
        }
        let next = self.next_look(held, stop).filter(|_| !held.ended);
        let (Some(wait), Some(own)) = (next, self.own.get()) else {
            return;
        };
        let (own, stop) = (own.clone(), stop.clone());
        let timer = tokio::spawn(async move {
            tokio::time::sleep(millis(wait)).await;
            // Apart: whoever changes the time does not cut what already began.
            if let Some(own) = own.upgrade() {
                tokio::spawn(async move { own.look(stop).await });
            }
        });
        held.timer = Some(timer.abort_handle());
    }

    fn blocked(&self, stop: &str, code: &str, error: &Error) {
        let fields = [("error_code", js(code)), ("error", js(error.to_string()))];
        self.log(stop, "blocked", &fields);
    }

    async fn look(self: Arc<Self>, last: Stop) {
        let id = last.id();
        loop {
            {
                let mut held = self.held.lock().await;
                if held.ended {
                    return;
                }
                if let Err(error) = self.advance(&mut held, id).await {
                    self.blocked(id, "advance_failed", &error);
                }
                match self.find(id).await {
                    Ok(stop) => return self.arm(&mut held, &stop),
                    Err(error) => self.blocked(id, "rearm_failed", &error),
                }
            }
            tokio::time::sleep(AGAIN).await;
        }
    }

    pub(super) async fn advance(&self, held: &mut Held, id: &str) -> Result<()> {
        while let Next::Again = self.step(held, id).await? {}
        Ok(())
    }

    /// An error that the desktop shows, with its event.
    async fn block(&self, id: &str, code: &'static str, detail: &'static str) -> Result<()> {
        let of = id.to_owned();
        self.write(move |sql| {
            record::fail(sql, &of, code, detail)?;
            record::event(sql, &of, "blocked", json!({ "error_code": code }))
        })
        .await?;
        self.log(id, "blocked", &[("error_code", js(code))]);
        Ok(())
    }

    async fn step(&self, held: &mut Held, id: &str) -> Result<Next> {
        let mut stop = self.find(id).await?;
        if stop.is_over() || stop.is(&["applied"]) {
            return Ok(Next::Rest);
        }
        let now = self.now();
        let deadline = stop.at("deadline_at").unwrap_or(i64::MAX);
        let force = stop.at("force_at").filter(|_| !stop.is_update());
        let force = force.unwrap_or(i64::MAX);
        // Its time came for who leaves: nothing of what follows holds it.
        if now >= force {
            held.cancelling.remove(id);
            if !stop.is(&["ready"]) {
                let snapshot = self.fleet.snapshot(None).await?;
                self.force(held, &stop, snapshot).await?;
                return Ok(Next::Rest);
            }
        }
        if let Some(why) = held.cancelling.get(id).cloned() {
            self.end(held, &stop, "cancelled", &why).await?;
            return Ok(Next::Rest);
        }
        let is_committed = self.is_committed(held, &stop);
        let drains = stop.is_draining()
            && (is_committed || self.holds_lease(held, &stop) || self.drain_waits(held));
        let waited = stop.at("ready_at").map(|ready| ready + READY_MS);
        let forgotten = !stop.is_update() && stop.is(&["ready"]);
        let forgotten = forgotten && waited.is_some_and(|waited| now >= waited);
        let late = stop.is_update() && now >= deadline;
        if (forgotten || late) && !drains {
            if stop.is_draining() {
                self.release_drain(held, &stop).await?;
                stop = self.find(id).await?;
            }
            let (state, why) = match late {
                true => ("postponed", "deadline_elapsed"),
                false => ("cancelled", "quit_ready_timeout"),
            };
            self.end(held, &stop, state, why).await?;
            return Ok(Next::Rest);
        }
        if stop.is_draining() && is_committed {
            let detail = "El drain quedó comprometido; reintentá el mismo commit para persistir \
                          applied y detener core.";
            self.block(id, "commit_persistence_pending", detail).await?;
            return Ok(Next::Rest);
        }
        if self.is_drain_lost(held, &stop) {
            let code = match stop.text("drain_lease") {
                Some(_) => "drain_lease_lost",
                None => "drain_owner_lost",
            };
            let detail = "El drain dejó de poseer la compuerta; usá retry para reconstruirla o \
                          cancel para salir.";
            self.block(id, code, detail).await?;
            return Ok(Next::Rest);
        }
        // Who did not confirm in time does not take back a stop that was forced, but its door would open
        // by itself while the application is waited for.
        if now >= force {
            self.ensure_gate(held, &stop).await?;
            return Ok(Next::Rest);
        }
        let in_grace = stop.text("grace_started_at").is_some() || stop.is(&["ready"]);
        if !stop.is_update() && now >= deadline && !in_grace {
            self.begin_grace(&stop).await?;
        }
        stop = self.find(id).await?;
        if stop.is(&["requested", "notifying"]) {
            self.prepare(held, &stop).await?;
            stop = self.find(id).await?;
            if self.now() >= force {
                return Ok(Next::Again);
            }
            if stop.text("last_error_code").is_some() || stop.is_over() {
                return Ok(Next::Rest);
            }
            if self.now() >= deadline && now < deadline {
                return Ok(Next::Again);
            }
        }
        // The door stays open for the coordinators while the copy is made.
        if let Some(copy) = held.copies.get(id) {
            let Some(made) = copy.made.clone() else {
                return Ok(Next::Rest);
            };
            // One that cannot be written is not made again: it is written the next time.
            self.note_copy(&stop, made).await?;
            held.copies.remove(id);
            stop = self.find(id).await?;
        }
        if stop.is_update() && stop.text("backup_id").is_none() {
            self.end(held, &stop, "postponed", "backup_failed").await?;
            return Ok(Next::Rest);
        }
        let snapshot = self.fleet.snapshot(None).await?;
        self.reconcile(id, snapshot).await?;
        stop = self.find(id).await?;
        if self.now() >= force && !stop.is(&["ready"]) {
            return Ok(Next::Again);
        }
        if stop.has_failed(AUTHORITY) {
            return Ok(Next::Rest);
        }
        if stop.owner() == Some("coordinator") && !self.ensure_gate(held, &stop).await? {
            return Ok(Next::Rest);
        }
        if !self.is_confirmed(&stop).await? {
            return Ok(Next::Rest);
        }
        stop = self.find(id).await?;
        let closes = ["waiting_members", "stopping_fleet", "ready"];
        if stop.is(&closes) && !self.ensure_gate(held, &stop).await? {
            return Ok(Next::Rest);
        }
        self.stop_members(id).await?;
        Ok(Next::Rest)
    }

    async fn begin_grace(&self, stop: &Stop) -> Result<()> {
        let id = stop.id().to_owned();
        let force = stop.text("force_at").map(str::to_owned);
        let (stop, until) = (stop.clone(), force.clone());
        self.write(move |sql| {
            let id = stop.id();
            let query = "UPDATE hub_stops SET grace_started_at=now(),updated_at=now() WHERE \
                         id=$1 AND grace_started_at IS NULL";
            sql.query(query, &[id.into()])?;
            let of = "target.stop_id=$1 AND target.required=1 AND target.invalidated_at IS NULL";
            for target in &record::targets(sql, of, id)? {
                record::notice(sql, &stop, target, Cause::Grace, stop.state(), None)?;
            }
            record::event(sql, id, "grace_started", json!({ "force_at": until }))
        })
        .await?;
        self.chat.changed();
        self.log(&id, "grace_started", &[("force_at", js(force))]);
        Ok(())
    }

    /// Tells everybody and begins the copy.
    async fn prepare(&self, held: &mut Held, stop: &Stop) -> Result<()> {
        let snapshot = self.fleet.snapshot(None).await?;
        let plans = record::live_plans(&snapshot).len();
        let of = stop.clone();
        self.write(move |sql| record::announce(sql, &of, &snapshot))
            .await?;
        self.chat.changed();
        self.log(stop.id(), "notified", &[("plans", js(plans))]);
        if stop.text("backup_id").is_none() {
            self.begin_copy(held, stop);
        }
        Ok(())
    }

    fn begin_copy(&self, held: &mut Held, stop: &Stop) {
        let (id, is_update) = (stop.id().to_owned(), stop.is_update());
        let Some(own) = self.own.get().filter(|_| !held.copies.contains_key(&id)) else {
            return;
        };
        let (cancel, cancelled) = Cancel::pair();
        let (cancel, copy) = (Arc::new(cancel), new_id());
        let begun = Copy {
            id: copy.clone(),
            cancel: cancel.clone(),
            made: None,
        };
        held.copies.insert(id.clone(), begun);
        let own = own.clone();
        tokio::spawn(async move {
            let Some(own) = own.upgrade() else {
                return;
            };
            // Whoever asked for the stop has its answer first.
            drop(own.held.lock().await);
            let made = own.make_copy(is_update, &cancel, cancelled).await;
            own.copied(&id, &copy, made).await;
        });
    }

    async fn copied(&self, id: &str, copy: &str, made: Copied) {
        let mut held = self.held.lock().await;
        let own = held.copies.get_mut(id).filter(|own| own.id == copy);
        let Some(own) = own else {
            return;
        };
        own.made = Some(made);
        let advanced = self.advance(&mut held, id).await;
        let armed = self.find(id).await.map(|stop| self.arm(&mut held, &stop));
        if let Err(error) = advanced.and(armed) {
            let fields = [
                ("error_code", js("backup_completion_failed")),
                ("message", js(error.to_string())),
            ];
            self.log(id, "blocked", &fields);
        }
    }

    async fn make_copy(&self, is_update: bool, cancel: &CancelHandle, cancelled: Cancel) -> Copied {
        if is_update {
            let made = self.backups.for_stop(Some("update"), cancelled).await;
            return made.map_err(Failure::from);
        }
        match tokio::time::timeout(COPY_WAIT, self.backups.for_stop(None, cancelled)).await {
            Ok(made) => made.map_err(Failure::from),
            Err(_) => {
                cancel.cancel();
                Err(Failure::new("quit_backup_timeout"))
            }
        }
    }

    fn abandon_copy(held: &mut Held, id: &str) {
        if let Some(copy) = held.copies.remove(id) {
            copy.cancel.cancel();
        }
    }

    async fn note_copy(&self, stop: &Stop, made: Copied) -> Result<()> {
        let (id, is_update) = (stop.id(), stop.is_update());
        let of = id.to_owned();
        let failure = match made {
            Ok(backup) => {
                let fields = [("backup_id", js(backup.as_str()))];
                self.write(move |sql| {
                    let query = "UPDATE hub_stops SET backup_id=$2,updated_at=now() WHERE id=$1";
                    sql.query(query, &[of.as_str().into(), backup.as_str().into()])?;
                    let payload = json!({ "backup_id": backup });
                    record::event(sql, &of, "backup_completed", payload)
                })
                .await?;
                self.log(id, "backup_completed", &fields);
                return Ok(());
            }
            Err(failure) => failure,
        };
        let code = "backup_failed";
        let mut fields = vec![
            ("error_code", js(code)),
            ("message", js(failure.message.as_str())),
        ];
        let mut payload = json!({ "error_code": code, "message": failure.message });
        if let Some(cause) = failure.code {
            fields.push(("cause_code", js(cause.as_str())));
            payload["cause_code"] = Value::String(cause);
        }
        self.log(id, code, &fields);
        self.write(move |sql| {
            if is_update {
                record::fail(sql, &of, code, &failure.message)?;
            }
            let kind = if is_update { "blocked" } else { code };
            record::event(sql, &of, kind, payload)
        })
        .await
    }

    async fn reconcile(&self, id: &str, snapshot: Snapshot) -> Result<()> {
        let of = id.to_owned();
        let changes = self.write(move |sql| record::reconcile(sql, &of, &snapshot));
        for change in changes.await? {
            let mut fields = vec![("plan_id", js(change.plan))];
            fields.extend(change.session.map(|session| ("session_id", js(session))));
            match change.event {
                "blocked" => fields.push(("error_code", js(change.why))),
                "target_invalidated" => fields.push(("reason", js(change.why))),
                _ => {}
            }
            self.log(id, change.event, &fields);
        }
        Ok(())
    }

    /// Whether every coordinator that has to say so said that its agents can stop.
    async fn is_confirmed(&self, stop: &Stop) -> Result<bool> {
        let id = stop.id();
        let of = id.to_owned();
        let pending = self.store.read(move |sql| record::pending(sql, &of));
        let pending = pending.await?;
        let waits = stop.is(&["waiting_confirmations"]);
        let (next, payload, fields) = match pending > 0.0 {
            true if waits => return Ok(false),
            true => {
                let fields = vec![("pending", js(pending))];
                let payload = json!({ "pending": pending });
                ("waiting_confirmations", payload, fields)
            }
            false if waits => ("waiting_members", json!({}), Vec::new()),
            false => return Ok(true),
        };
        let of = id.to_owned();
        self.write(move |sql| {
            let query = "UPDATE hub_stops SET state=$2,updated_at=now() WHERE id=$1";
            sql.query(query, &[of.as_str().into(), next.into()])?;
            record::event(sql, &of, next, payload)
        })
        .await?;
        self.log(id, next, &fields);
        Ok(pending == 0.0)
    }

    /// Once nobody works, ends the processes of the fleet. No launch begins from here on.
    async fn stop_members(&self, id: &str) -> Result<()> {
        self.fleet.begin_stop(id)?;
        let snapshot = self.fleet.snapshot(None).await?;
        let (of, seen) = (self.find(id).await?, snapshot.clone());
        let late = self.write(move |sql| record::find_late(sql, &of, &seen));
        let late = late.await?;
        if late > 0 {
            self.chat.changed();
            self.log(id, "late_targets_discovered", &[("required", js(late))]);
            self.fleet.end_stop(id);
            return Ok(());
        }
        let stop = self.find(id).await?;
        if stop.has_failed(AUTHORITY) {
            self.fleet.end_stop(id);
            return Ok(());
        }
        let of = id.to_owned();
        let in_turn = self.store.read(move |sql| record::in_turn(sql, &of));
        let in_turn = in_turn.await?;
        let holds =
            |member: &Member| record::works(member) || (!member.proof_complete && member.live);
        let works = snapshot.members.iter().any(holds);
        if !in_turn.is_empty() || works || !snapshot.proof_complete {
            let (code, detail) = match snapshot.proof_complete {
                true => (Param::Null, Param::Null),
                false => {
                    let detail = "No se pudo probar la propiedad o salida de todos los procesos \
                                  de la flota.";
                    ("fleet_ownership_unknown".into(), detail.into())
                }
            };
            let query = "UPDATE hub_stops SET \
                         state='waiting_members',last_error_code=$2,last_error_detail=$3,\
                         updated_at=now() WHERE id=$1";
            return self.update(query, vec![id.into(), code, detail]).await;
        }
        if stop.is(&["ready"]) {
            return Ok(());
        }
        self.stop_fleet(&stop, snapshot.members, false).await
    }

    async fn stop_fleet(&self, stop: &Stop, members: Vec<Member>, force: bool) -> Result<()> {
        let id = stop.id();
        let before = stop.number("force_attempts");
        let (attempt, attempts) = match force {
            true => (before + 1.0, before + 1.0),
            false => (1.0, before),
        };
        let kind = if force {
            "quit_forced"
        } else {
            "fleet_stop_started"
        };
        let fields = [("members", js(members.len())), ("attempt", js(attempt))];
        let payload = json!({ "members": members.len(), "attempt": attempt });
        let of = id.to_owned();
        self.write(move |sql| {
            let query = "UPDATE hub_stops SET \
                         state='stopping_fleet',force_attempts=$2,force_next_at=NULL,\
                         updated_at=now() WHERE id=$1";
            sql.query(query, &[of.as_str().into(), attempts.into()])?;
            record::event(sql, &of, kind, payload)
        })
        .await?;
        self.log(id, kind, &fields);
        let receipts = self.fleet.stop_in_order(id, members, force).await?;
        let (count, doubtful) = (receipts.len(), |receipt: &Receipt| {
            receipt.outcome == Outcome::Uncertain
        });
        let doubt = receipts.iter().any(doubtful);
        self.note_receipts(id, receipts, attempt).await?;
        let after = self.fleet.snapshot(None).await?;
        let uncertain = doubt || !after.proof_complete || after.fleet_live > 0;
        let code = "fleet_stop_unconfirmed";
        let live = ("fleet_live", js(after.fleet_live));
        if uncertain && force && attempt < ATTEMPTS {
            let wait = self.backoff(attempt);
            let query = "UPDATE hub_stops SET last_error_code=$2,last_error_detail='La parada \
                         forzada conserva procesos sin salida confirmada.',force_next_at=$3,\
                         updated_at=now() WHERE id=$1";
            let next = iso(self.now() + wait);
            self.update(query, vec![id.into(), code.into(), next.into()])
                .await?;
            let fields = [("attempt", js(attempt)), ("backoff_ms", js(wait)), live];
            self.log(id, "force_retry_scheduled", &fields);
            return Ok(());
        }
        if uncertain && !force {
            let detail = "La parada de uno o más procesos no quedó confirmada.";
            let of = id.to_owned();
            self.write(move |sql| record::fail(sql, &of, code, detail))
                .await?;
            self.log(id, "blocked", &[("error_code", js(code)), live]);
            return Ok(());
        }
        let error: [Param; 2] = match uncertain {
            true => {
                let detail = "El cierre continúa después de tres reintentos sin confirmar todos \
                              los procesos.";
                ["forced_with_uncertain_members".into(), detail.into()]
            }
            false => [Param::Null, Param::Null],
        };
        let fields = [
            live,
            ("receipts", js(count)),
            ("forced", js(force)),
            ("uncertain", js(uncertain)),
            ("attempt", js(attempt)),
        ];
        let payload = json!({
            "fleet_live": after.fleet_live,
            "receipts": count,
            "forced": force,
            "uncertain": uncertain,
            "attempt": attempt,
        });
        let of = id.to_owned();
        self.write(move |sql| {
            let [code, detail] = error;
            let query = "UPDATE hub_stops SET \
                         state='ready',ready_at=COALESCE(ready_at,now()),force_next_at=NULL,\
                         force_gate_failures=0,last_error_code=$2,last_error_detail=$3,\
                         updated_at=now() WHERE id=$1";
            sql.query(query, &[of.as_str().into(), code, detail])?;
            record::event(sql, &of, "ready", payload)
        })
        .await?;
        self.log(id, "ready", &fields);
        Ok(())
    }

    /// After the attempt or failure number `count`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn backoff(&self, count: f64) -> i64 {
        let last = BACKOFF_MS.len() - 1;
        BACKOFF_MS[(count as usize).saturating_sub(1).min(last)]
    }

    async fn note_receipts(&self, id: &str, receipts: Vec<Receipt>, attempt: f64) -> Result<()> {
        let told = |receipt: &Receipt| {
            let outcome = serde_json::to_value(receipt.outcome).unwrap_or_default();
            json!({
                "member_id": receipt.member_id,
                "generation": receipt.generation,
                "attempt": attempt,
                "outcome": outcome,
            })
        };
        let payloads: Vec<Value> = receipts.iter().map(told).collect();
        let (of, kept) = (id.to_owned(), payloads.clone());
        self.write(move |sql| {
            for (receipt, payload) in receipts.into_iter().zip(kept) {
                let outcome = payload["outcome"].as_str().unwrap_or_default();
                let detail = receipt.detail.unwrap_or_else(|| json!({}));
                sql.query(
                    "INSERT INTO \
                     hub_stop_member_receipts(stop_id,member_id,generation,attempt,before_state,\
                     outcome,detail) VALUES($1,$2,$3,$4,$5,$6,$7) ON \
                     CONFLICT(stop_id,member_id,generation,attempt) DO UPDATE SET \
                     outcome=excluded.outcome,observed_at=now(),detail=excluded.detail",
                    &[
                        of.as_str().into(),
                        receipt.member_id.into(),
                        receipt.generation.into(),
                        attempt.into(),
                        receipt.before_state.into(),
                        outcome.into(),
                        Param::Json(js(detail)),
                    ],
                )?;
                record::event(sql, &of, "member_stop_receipt", payload)?;
            }
            Ok(())
        })
        .await?;
        for payload in &payloads {
            let names = ["member_id", "generation", "attempt", "outcome"];
            let fields = names.map(|name| (name, js(payload[name].clone())));
            self.log(id, "member_stop_receipt", &fields);
        }
        Ok(())
    }

    /// Without waiting for anybody.
    async fn force(&self, held: &mut Held, stop: &Stop, snapshot: Snapshot) -> Result<()> {
        let id = stop.id();
        Self::abandon_copy(held, id);
        let next = stop.at("force_next_at");
        if next.is_some_and(|next| self.now() < next) {
            return Ok(());
        }
        if !self.ensure_gate(held, stop).await? {
            let failures = stop.number("force_gate_failures") + 1.0;
            let wait = self.backoff(failures);
            let code = stop.text("last_error_code");
            let payload = json!({
                "failures": failures,
                "backoff_ms": wait,
                "error_code": code.unwrap_or("admission_close_failed"),
            });
            let (of, next) = (id.to_owned(), iso(self.now() + wait));
            let kind = "force_gate_retry_scheduled";
            self.write(move |sql| {
                let query = "UPDATE hub_stops SET \
                             force_gate_failures=$2,force_next_at=$3,updated_at=now() WHERE id=$1";
                let params = [of.as_str().into(), failures.into(), next.into()];
                sql.query(query, &params)?;
                record::event(sql, &of, kind, payload)
            })
            .await?;
            let fields = [("failures", js(failures)), ("backoff_ms", js(wait))];
            self.log(id, kind, &fields);
            return Ok(());
        }
        let left = |member: &&Member| member.live || !member.proof_complete;
        let members = snapshot.members.iter().filter(left).cloned();
        let members: Vec<Member> = members.collect();
        let of = id.to_owned();
        let told = members.iter().map(|member| {
            json!({
                "id": member.member_id,
                "state": member.state,
                "generation": member.generation,
                "pid": member.pid,
            })
        });
        let told: Vec<Value> = told.collect();
        let leaders = self.write(move |sql| {
            let query = "SELECT session_id FROM hub_stop_targets WHERE stop_id=$1 AND required=1 \
                         AND confirmed_at IS NULL AND invalidated_at IS NULL";
            let leaders = sql.query(query, &[of.as_str().into()])?;
            let leaders = crate::sql::texts(&leaders, "session_id");
            let payload = json!({ "leaders": leaders, "members": told });
            record::event(sql, &of, "quit_forced_pending", payload)?;
            Ok(leaders)
        });
        for leader in leaders.await? {
            let fields = [("session_id", js(leader))];
            self.log(id, "quit_forced_pending_leader", &fields);
        }
        for member in members {
            let fields = [
                ("member_id", js(member.member_id)),
                ("state", js(member.state)),
                ("generation", js(member.generation)),
                ("pid", js(member.pid)),
            ];
            self.log(id, "quit_forced_pending_member", &fields);
        }
        self.stop_fleet(stop, snapshot.members, true).await
    }

    /// Whether the door is closed for what is not a call of the tools.
    pub(super) async fn ensure_gate(&self, held: &mut Held, stop: &Stop) -> Result<bool> {
        if stop.is_draining() {
            return Ok(true);
        }
        let (id, admission) = (stop.id(), self.admission());
        let gate = held.gate.as_ref().filter(|_| admission.is_closed());
        if let Some(gate) = gate {
            if matches!(admission.renew(gate).await, Ok(true)) {
                return Ok(true);
            }
            let detail = "El worker no confirmó la renovación del cierre.";
            self.shut_out(id, "admission_publish_failed", detail)
                .await?;
            return Ok(false);
        }
        match admission.close().await {
            Ok(gate) => held.gate = Some(gate),
            Err(error) => {
                let detail = error.to_string();
                self.shut_out(id, "admission_close_failed", &detail).await?;
                return Ok(false);
            }
        }
        let query = "UPDATE hub_stops SET \
                     admission_closed_at=COALESCE(admission_closed_at,now()),\
                     gate_owner='coordinator',last_error_code=NULL,last_error_detail=NULL,\
                     updated_at=now() WHERE id=$1";
        self.update(query, vec![id.into()]).await?;
        self.log(id, "admission_closed", &[("state", js(stop.state()))]);
        Ok(true)
    }

    async fn shut_out(&self, id: &str, code: &'static str, detail: &str) -> Result<()> {
        let (of, detail) = (id.to_owned(), detail.to_owned());
        self.write(move |sql| record::fail(sql, &of, code, &detail))
            .await?;
        self.log(id, "blocked", &[("error_code", js(code))]);
        Ok(())
    }

    async fn reopen_gate(&self, held: &mut Held, id: &str) -> Result<bool> {
        let Some(gate) = held.gate.take() else {
            return Ok(self.admission().confirm_open().await);
        };
        let reopened = matches!(self.admission().reopen(&gate).await, Ok(true));
        if !reopened {
            let detail = "El worker no confirmó la reapertura.";
            self.shut_out(id, "admission_reopen_unconfirmed", detail)
                .await?;
        }
        Ok(reopened)
    }

    pub(super) async fn release_drain(&self, held: &mut Held, stop: &Stop) -> Result<()> {
        let is_open = || !self.admission().is_closed();
        let reopened = match (self.drain(held), stop.lease()) {
            (Some(drain), Some(lease)) => {
                let cancelled = drain.cancel(&lease.id, lease.generation).await;
                let lost = || drain.confirm(&lease).is_none() && is_open();
                cancelled.unwrap_or(false) || lost()
            }
            (Some(drain), None) if drain.is_pending() => {
                drain.cancel_pending().await.unwrap_or(false)
            }
            _ => is_open(),
        };
        let message = "No se pudo confirmar la reapertura del drenaje; el bloqueo se conserva.";
        conflict(reopened, message)?;
        held.drains = false;
        let query = "UPDATE hub_stops SET \
                     gate_owner=NULL,drain_lease=NULL,drain_generation=NULL,drain_boot_id=NULL,\
                     updated_at=now() WHERE id=$1";
        self.update(query, vec![stop.id().into()]).await?;
        self.log(stop.id(), "drain_cancelled", &[("reopened", js(true))]);
        Ok(())
    }

    /// Ends the stop without stopping, once everything is open again.
    async fn end(
        &self,
        held: &mut Held,
        stop: &Stop,
        state: &'static str,
        why: &str,
    ) -> Result<()> {
        if stop.is_draining() {
            self.arm(held, stop);
            let message = "El drenaje ya tomó la compuerta; esperá su resolución.";
            return Err(ContractError::new(409, message).into());
        }
        let id = stop.id();
        let of = id.to_owned();
        if !self.reopen_gate(held, id).await? {
            let payload = json!({
                "error_code": "admission_reopen_unconfirmed",
                "requested_terminal": state,
            });
            self.write(move |sql| record::event(sql, &of, "blocked", payload))
                .await?;
            self.arm(held, &self.find(id).await?);
            return Ok(());
        }
        if let Some(timer) = held.timer.take() {
            timer.abort();
        }
        self.fleet.end_stop(id);
        let retry = (state == "postponed").then(|| iso(self.now() + DEADLINE_MS));
        let fields = [("reason", js(why)), ("reopened", js(true))];
        let why = why.to_owned();
        self.write(move |sql| {
            sql.query(
                "UPDATE hub_stops SET \
                 state=$2,terminal_reason=$3,gate_owner=NULL,retry_not_before=$4,updated_at=now() \
                 WHERE id=$1",
                &[
                    of.as_str().into(),
                    state.into(),
                    why.as_str().into(),
                    retry.into(),
                ],
            )?;
            withdraw(sql, &of, state)?;
            record::event(sql, &of, state, json!({ "reason": why, "reopened": true }))
        })
        .await?;
        held.cancelling.remove(id);
        Self::abandon_copy(held, id);
        self.chat.changed();
        self.log(id, state, &fields);
        Ok(())
    }
}
