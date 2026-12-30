//! Starts the process of a member, for a new conversation or to go on with the one it had.

use std::path::{Path, PathBuf};

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_fleet::fleet::Start;
use hub_fleet::status::{Cause, Cli, State, Status};
use hub_js::utf16_len;

use super::super::room::refused;
use super::commands::LIMIT;
use super::runtime::{Kept, Runtime, authorized};
use super::workspaces::{Workspace, is_safe};
use crate::data::new_id;
use crate::error::Result;
use crate::service::admission::Work;
use crate::sql::one;

pub const LOGIN_REQUIRED: &str = "La sesión de Claude Code venció. Iniciá sesión desde Inicio y \
                                  volvé a iniciar el agente.";
const LONGEST_PROMPT: usize = 24_000;
pub(super) const KIRO_LOGIN: [&str; 2] =
    ["fleet_kiro_auth_required", "fleet_kiro_auth_required_load"];
/// Written by earlier versions.
pub(super) const UNREAD_INSTRUCTION: [&str; 4] =
    ["pending", "in_progress", "rejected", "uncertain"];
/// What Kiro left when it lost its session.
pub(super) const LOST_SESSION: [&str; 5] = [
    "auth_required_mid_turn",
    "auth_required_load",
    "load_failed",
    "resume_unsupported",
    "recovery_instruction_failed",
];

/// What `\s` and the control characters are for JavaScript.
fn is_blank(letter: char) -> bool {
    letter.is_ascii_control()
        || letter == '\u{feff}'
        || (letter.is_whitespace() && letter != '\u{85}')
}

pub fn is_model(name: &str) -> bool {
    (1..=200).contains(&utf16_len(name)) && !name.starts_with('-') && !name.contains(is_blank)
}

fn is_effort(name: &str) -> bool {
    let mut letters = name.bytes();
    letters
        .next()
        .is_some_and(|first| first.is_ascii_lowercase())
        && name.len() <= 40
        && letters.all(|it| matches!(it, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

/// Of a member that is about to work.
#[derive(Clone, Debug)]
pub struct Assignment {
    pub member: String,
    pub cli: String,
    pub model: String,
    pub effort: Option<String>,
    pub prompt: String,
    /// Its folder is one that it already worked in.
    pub returns: bool,
}

/// Whether the conversation of a member that failed can go on, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Exclusive,
    /// Kiro tells it when it loads the conversation.
    KiroSession,
    NoId,
    OtherFolder,
    /// This version of the program does not offer it, or nobody saw the process leave.
    NotOffered,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exclusive => "adapter_exclusive_resume",
            Self::KiroSession => "kiro_auth_recovery",
            Self::NoId => "no_authentic_id",
            Self::OtherFolder => "cwd_incompatible",
            Self::NotOffered => "no_fork_or_exclusive_resume",
        }
    }
}

#[derive(Debug)]
pub enum Verdict {
    NotFailed,
    LeaderClosed,
    Unauthorized,
    Unavailable,
    /// Its process may still be there.
    ExitUnconfirmed(Option<Reason>),
    /// It will not change until the program does.
    Unsupported(Reason),
    Ready(Box<Ready>),
}

#[derive(Debug)]
pub struct Ready {
    pub kept: Kept,
    workspace: Workspace,
    conversation: String,
    pub reason: Reason,
}

impl Verdict {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NotFailed => "not_failed",
            Self::LeaderClosed => "leader_closed",
            Self::Unauthorized => "unauthorized",
            Self::Unavailable => "unavailable",
            Self::ExitUnconfirmed(_) => "exit_unconfirmed",
            Self::Unsupported(_) => "unsupported",
            Self::Ready(_) => "ready",
        }
    }

    pub fn reason(&self) -> Option<Reason> {
        match self {
            Self::ExitUnconfirmed(reason) => *reason,
            Self::Unsupported(reason) => Some(*reason),
            Self::Ready(ready) => Some(ready.reason),
            _ => None,
        }
    }
}

/// What may be left of going on with a conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Unsupported,
    InstructionFailed,
    Uncertain,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "resume_unsupported",
            Self::InstructionFailed => "recovery_instruction_failed",
            Self::Uncertain => "launch_uncertain",
        }
    }
}

/// Why a member did not begin, and whether a process of it may be there.
#[derive(Debug)]
pub struct Unstarted {
    pub error: Box<crate::Error>,
    pub tried: bool,
    pub needs_login: bool,
    pub reason: Option<Reason>,
    pub outcome: Option<Outcome>,
    /// What the process itself told, for whoever writes it down.
    pub code: Option<&'static str>,
    pub recovery: Option<&'static str>,
}

impl<E: Into<crate::Error>> From<E> for Unstarted {
    fn from(error: E) -> Self {
        Self {
            error: Box::new(error.into()),
            tried: false,
            needs_login: false,
            reason: None,
            outcome: None,
            code: None,
            recovery: None,
        }
    }
}

/// A launch from here to its end, whichever that is.
struct Launching<'a>(&'a Runtime, String);

impl Drop for Launching<'_> {
    fn drop(&mut self) {
        let mut course = self.0.course();
        course.launching.remove(&self.1);
        course.next.remove(&self.1);
    }
}

/// Whether the help of a program names an option, and not a longer one.
fn offers(help: &str, option: &str) -> bool {
    help.match_indices(option).any(|(at, _)| {
        let before = help.get(..at).and_then(|text| text.chars().next_back());
        let after = help.get(at + option.len()..);
        let after = after.and_then(|text| text.chars().next());
        before.is_none_or(|it| it.is_whitespace() || matches!(it, ',' | '|' | '['))
            && after.is_none_or(|it| !it.is_ascii_alphanumeric() && it != '_' && it != '-')
    })
}

fn names_in(folder: &Path, name: &str) -> std::io::Result<bool> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            if names_in(&path, name)? {
                return Ok(true);
            }
        } else if path.extension().is_some_and(|it| it == "json") {
            let text = std::fs::read(&path).unwrap_or_default();
            if String::from_utf8_lossy(&text).contains(name) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Only separators and a last slash are left aside.
fn is_same_folder(a: &str, b: &str) -> bool {
    let clean = |path: &str| {
        let path = path.replace('\\', "/");
        path.trim_end_matches('/').to_owned()
    };
    clean(a) == clean(b)
}

/// Never one of a terminal, nor what a program takes for the last one.
fn is_conversation(id: &str) -> bool {
    let last = ["last", "latest", "recent"];
    (1..=300).contains(&utf16_len(id))
        && !id.starts_with("tui:")
        && !last.iter().any(|name| id.eq_ignore_ascii_case(name))
        && !id.contains(is_blank)
}

/// What is known of a member that failed, before asking its folder and its program.
struct Failure {
    kept: Kept,
    session: String,
    conversation: String,
    /// The one of its session, that Kiro has to load.
    stored: Option<String>,
    leader_closed: bool,
    is_authorized: bool,
    /// Another hub, or this one before it began again, saw it leave.
    seen_leaving: bool,
}

impl Runtime {
    pub async fn preflight<'a>(
        &self,
        members: impl IntoIterator<Item = (&'a str, &'a str, Option<&'a str>)>,
    ) -> Result<(), ContractError> {
        self.require_enabled()?;
        let mut asked: Vec<(Cli, String)> = Vec::new();
        for (cli, model, effort) in members {
            let message = "La flota del Hub admite Claude Code, Codex CLI y Kiro.";
            let cli = Cli::named(cli).ok_or_else(|| ContractError::new(409, message))?;
            check(is_model(model), "Elegí un nombre de modelo válido.", 400)?;
            check(effort.is_none_or(is_effort), "Esfuerzo inválido.", 400)?;
            if !asked.iter().any(|(known, _)| *known == cli) {
                let arguments: &[&str] = match cli {
                    Cli::Claude => &["--help"],
                    Cli::Kiro => &["acp", "--help"],
                    Cli::Codex => &["app-server", "--help"],
                };
                asked.push((cli, self.commands.ask(cli.program(), arguments).await?));
            }
            let help = asked.iter().find(|(known, _)| *known == cli);
            let help = help.map_or("", |(_, help)| help);
            let needed: &[&str] = match cli {
                Cli::Claude => &[
                    "--print",
                    "--input-format",
                    "--output-format",
                    "--verbose",
                    "--dangerously-skip-permissions",
                    "--model",
                    "--session-id",
                    "--resume",
                ],
                Cli::Kiro => &["--agent-engine", "--model", "--trust-all-tools"],
                Cli::Codex => &["--listen", "stdio"],
            };
            let effort = effort.filter(|_| cli != Cli::Codex).map(|_| "--effort");
            let mut needed = needed.iter().copied().chain(effort);
            let message = "La CLI instalada no confirma el protocolo nativo requerido por la \
                           flota del Hub. Actualizá la CLI antes de lanzar.";
            check(needed.all(|option| help.contains(option)), message, 409)?;
            self.require_enabled()?;
        }
        Ok(())
    }

    fn begin(&self, member: &str) -> Result<Launching<'_>, ContractError> {
        let is_known = is_safe(member) && member.len() <= 200;
        check(is_known, "Identificador de miembro inválido.", 400)?;
        // From here on a stop of the hub sees it.
        let is_first = self.course().launching.insert(member.to_owned());
        check(
            is_first,
            "El miembro ya tiene un lanzamiento en curso.",
            409,
        )?;
        Ok(Launching(self, member.to_owned()))
    }

    /// The process that began before the agents were turned off does not stay.
    async fn still_enabled(&self, member: &str) -> Result<(), ContractError> {
        if self.is_enabled() {
            return Ok(());
        }
        let _ = self.stop(member).await;
        let message = "La flota de agentes del Hub se desactivó durante el lanzamiento. El \
                       proceso fue detenido.";
        Err(ContractError::new(409, message))
    }

    async fn start(&self, how: Start) -> Result<Status, ContractError> {
        let member = how.id.clone();
        let next = new_id();
        self.course().next.insert(member.clone(), next);
        let status = self.fleet.start(how).await.map_err(|_| {
            let message = "El Hub no confirmó el proceso del agente. Inspeccioná su estado antes \
                           de reintentar.";
            ContractError::new(503, message)
        })?;
        self.still_enabled(&member).await?;
        Ok(status)
    }

    /// Starts a member in its folder. `authorize` is asked last, with everything else looked at.
    pub async fn launch(
        &self,
        workspace: &Workspace,
        how: Assignment,
        authorize: impl AsyncFnOnce() -> Result<()>,
    ) -> Result<Kept, Unstarted> {
        self.require_enabled()?;
        self.require_not_stopping()?;
        let _permit = self.admission.enter(Work::Fleet)?;
        let length = utf16_len(&how.prompt);
        let fits = (1..=LONGEST_PROMPT).contains(&length) && !how.prompt.contains('\0');
        let launching = self.begin(&how.member)?;
        check(fits, "Instrucción inicial inválida.", 400)?;
        if how.cli == Cli::Claude.name() {
            self.login.refresh().await;
        }
        let one = (&*how.cli, &*how.model, how.effort.as_deref());
        self.preflight([one]).await?;
        let workspace = self.workspaces.unchanged(workspace, how.returns).await?;
        authorize().await?;
        self.require_enabled()?;
        let message = "CLI no soportada por la flota del Hub.";
        let cli = Cli::named(&how.cli).ok_or_else(|| ContractError::new(409, message))?;
        let begun = self
            .confirmed(Start {
                id: how.member.clone(),
                cli,
                folder: PathBuf::from(workspace.path),
                model: how.model,
                effort: how.effort,
                prompt: how.prompt,
                resumes: None,
                silent: false,
                environment: self.commands.environment.clone(),
            })
            .await;
        drop(launching);
        begun
    }

    async fn confirmed(&self, how: Start) -> Result<Kept, Unstarted> {
        let member = how.id.clone();
        let tried = |error: crate::Error, needs_login: bool| {
            let error = match error {
                crate::Error::Refused(error) => error,
                crate::Error::Store(_) => ContractError::new(
                    503,
                    "El Hub no confirmó el proceso del agente. Inspeccioná su estado antes de \
                     reintentar.",
                ),
            };
            Unstarted {
                tried: true,
                needs_login,
                ..error.into()
            }
        };
        let refuse = |status: u16, message: &str| {
            let error = ContractError::new(status, message);
            tried(error.into(), false)
        };
        let status = self.start(how).await;
        let status = status.map_err(|error| tried(error.into(), false))?;
        if !matches!(
            status.state,
            State::Busy | State::Idle | State::WaitingInput
        ) {
            if status.known.error_cause == Some(Cause::LoginRequired) {
                let error = ContractError::new(409, LOGIN_REQUIRED);
                return Err(tried(error.into(), true));
            }
            return Err(match status.known.error_code {
                Some("fleet_kiro_auth_required") => refuse(
                    409,
                    "Iniciá sesión en Kiro CLI antes de volver a lanzar el agente.",
                ),
                Some("fleet_kiro_model_catalog_timeout") => {
                    let message = "Kiro CLI no informó los modelos de la sesión a tiempo. Volvé a \
                                   intentar el lanzamiento.";
                    let mut error = ContractError::new(503, message);
                    error.transient = true;
                    tried(error.into(), false)
                }
                _ => refuse(
                    503,
                    "El agente del Hub no confirmó la entrega inicial. Inspeccioná su estado \
                     antes de volver a lanzar.",
                ),
            });
        }
        let kept = self.status(&member).await;
        let kept = kept.map_err(|error| tried(error, false))?;
        let message = "El Hub no confirmó los metadatos del agente.";
        let kept = kept.ok_or_else(|| refuse(503, message))?;
        let enabled = self.still_enabled(&member).await;
        enabled.map_err(|error| tried(error.into(), false))?;
        Ok(kept)
    }

    async fn failure_of(&self, member: &str) -> Result<Option<Failure>> {
        let member = member.to_owned();
        let residents = self.residents.clone();
        let read = self.chat.read(move |room| {
            let query = "SELECT m.id,m.session_id,m.runtime,leader.id AS leader,leader.closed_at \
                         AS leader_closed,leader.removed_at AS leader_removed,s.native_id AS \
                         stored FROM chat_team_members m JOIN chat_team_plans t ON t.id=m.team_id \
                         LEFT JOIN chat_sessions leader ON leader.id=t.created_by LEFT JOIN \
                         chat_sessions s ON s.id=m.session_id WHERE m.id=$1";
            let Some(row) = one(room.sql, query, &[member.as_str().into()])? else {
                return Ok(None);
            };
            let kept = Kept::of(&row).filter(|kept| kept.is("state", "failed"));
            let conversation = kept.as_ref().and_then(|kept| kept.text("native_id"));
            let session = row.text("session_id").map(str::to_owned);
            let (Some(kept), Some(conversation), Some(session)) = (kept, conversation, session)
            else {
                return Ok(None);
            };
            let seen = "SELECT id FROM process_incidents WHERE subject_kind='fleet_member' AND \
                        subject_id=$1 AND generation=$2 AND action IN \
                        ('terminated','already_exited') LIMIT 1";
            let seen = room.has(seen, &[member.as_str().into(), kept.generation().into()])?;
            let is_authorized =
                authorized(room, &member, &session, true, residents.as_deref()).is_ok();
            let has = |name: &str| row.text(name).is_some();
            Ok(Some(Failure {
                leader_closed: !has("leader") || has("leader_closed") || has("leader_removed"),
                stored: row.text("stored").map(str::to_owned),
                seen_leaving: seen,
                kept,
                session,
                conversation,
                is_authorized,
            }))
        });
        let failure = read.await?;
        Ok(failure.filter(|it| !it.conversation.is_empty() && !it.session.is_empty()))
    }

    /// Whether this version of the program goes on with a conversation by its id.
    async fn offers_going_on(&self, cli: Cli) -> bool {
        match cli {
            Cli::Claude => {
                let help = self.commands.ask(cli.program(), &["--help"]).await;
                help.is_ok_and(|help| offers(&help, "--print") && offers(&help, "--resume"))
            }
            Cli::Codex => {
                let folder = std::env::temp_dir().join(format!("hub-codex-schema-{}", new_id()));
                if tokio::fs::create_dir(&folder).await.is_err() {
                    return false;
                }
                let arguments = [
                    "app-server".as_ref(),
                    "generate-json-schema".as_ref(),
                    "--out".as_ref(),
                    folder.as_os_str(),
                ];
                let made = self.commands.run(cli.program(), &arguments, LIMIT).await;
                let made = made.is_ok_and(|made| made.code == Some(0));
                let found = tokio::task::spawn_blocking(move || {
                    let found = made && names_in(&folder, "\"thread/resume\"").unwrap_or(false);
                    let _ = std::fs::remove_dir_all(&folder);
                    found
                });
                found.await.unwrap_or(false)
            }
            Cli::Kiro => false,
        }
    }

    /// Looks at everything that decides it, and changes nothing.
    pub async fn verdict(&self, member: &str) -> Result<Verdict> {
        let Some(failure) = self.failure_of(member).await? else {
            return Ok(Verdict::NotFailed);
        };
        if failure.leader_closed {
            return Ok(Verdict::LeaderClosed);
        }
        if !failure.is_authorized {
            return Ok(Verdict::Unauthorized);
        }
        let kept = failure.kept;
        let is_gone = match self.fleet.status(member) {
            Some(_) => self.owned(member, &kept).is_some() && self.fleet.is_gone(member),
            None => failure.seen_leaving,
        };
        let cwd = kept.text("cwd").unwrap_or_default();
        let Ok(workspace) = self.workspaces.find(&cwd).await else {
            return Ok(Verdict::Unavailable);
        };
        let cli = kept.text("cli").and_then(|cli| Cli::named(&cli));
        let is_any = |key: &str, values: &[&str]| {
            let value = kept.text(key).unwrap_or_default();
            values.contains(&&*value)
        };
        let lost = is_any("error_code", &KIRO_LOGIN)
            || is_any("recovery_state", &LOST_SESSION)
            || is_any("recovery_instruction_state", &UNREAD_INSTRUCTION);
        let conversation = failure.conversation;
        if cli == Some(Cli::Kiro) && lost {
            // What it has pending stays in the hub: it is not told again.
            if failure.stored.as_ref() != Some(&conversation) {
                return Ok(Verdict::Unavailable);
            }
            if !is_gone {
                return Ok(Verdict::ExitUnconfirmed(None));
            }
            let reason = Reason::KiroSession;
            return Ok(Verdict::Ready(Box::new(Ready {
                kept,
                workspace,
                conversation,
                reason,
            })));
        }
        let offered = match cli {
            Some(cli) => self.offers_going_on(cli).await,
            None => false,
        };
        if !is_conversation(&conversation) {
            return Ok(Verdict::Unsupported(Reason::NoId));
        }
        if !is_same_folder(&cwd, &workspace.path) {
            return Ok(Verdict::Unsupported(Reason::OtherFolder));
        }
        if !offered {
            return Ok(Verdict::Unsupported(Reason::NotOffered));
        }
        if !is_gone {
            return Ok(Verdict::ExitUnconfirmed(Some(Reason::NotOffered)));
        }
        let reason = Reason::Exclusive;
        Ok(Verdict::Ready(Box::new(Ready {
            kept,
            workspace,
            conversation,
            reason,
        })))
    }

    /// Starts again, in the same conversation, a member that failed. It never opens another one.
    pub async fn resume(&self, member: &str, prompt: &str) -> Result<Kept, Unstarted> {
        self.require_enabled()?;
        self.require_not_stopping()?;
        let _permit = self.admission.enter(Work::Fleet)?;
        let fits = utf16_len(prompt) <= LONGEST_PROMPT && !prompt.contains('\0');
        let launching = self.begin(member)?;
        check(fits, "Instrucción de reanudación inválida.", 400)?;
        self.settled(member).await;
        let verdict = self.verdict(member).await?;
        let refusal = match &verdict {
            Verdict::NotFailed => {
                let message = "El miembro no tiene una conversación fallida que reanudar.";
                Some((409, message))
            }
            Verdict::LeaderClosed => {
                let message = "El líder del equipo está cerrado; los miembros esperan a que se \
                               reabra.";
                Some((409, message))
            }
            Verdict::Unauthorized => {
                let message = "El equipo o sus sesiones ya no están autorizados para recibir el \
                               aviso.";
                Some((403, message))
            }
            Verdict::Unavailable => {
                let message = "El Hub no pudo verificar el espacio de trabajo ni la CLI instalada.";
                Some((503, message))
            }
            _ => None,
        };
        if let Some((status, message)) = refusal {
            return Err(ContractError::new(status, message).into());
        }
        self.require_enabled()?;
        let reason = verdict.reason();
        let Verdict::Ready(ready) = verdict else {
            let message = "El Hub no puede reanudar la misma conversación con evidencia \
                           suficiente; no se lanzó nada.";
            return Err(Unstarted {
                reason,
                ..ContractError::new(409, message).into()
            });
        };
        let silent = ready.reason == Reason::KiroSession;
        let text = |key: &str| ready.kept.text(key).unwrap_or_default();
        let (cli, model) = (text("cli"), text("model"));
        let effort = ready.kept.text("effort").filter(|it| !it.is_empty());
        if cli == Cli::Claude.name() {
            self.login.refresh().await;
        }
        let message = "La instrucción de reanudación no puede estar vacía.";
        check(silent || !prompt.is_empty(), message, 400)?;
        let query = "SELECT 1 FROM chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id \
                     WHERE m.id=$1 AND p.delegation_project_id IS NOT NULL";
        let id = member.to_owned();
        let derived = self.chat.read(move |room| room.has(query, &[id.into()]));
        if derived.await? {
            let message = "action_profile_unavailable: un miembro de plan derivado no puede \
                           reanudarse sin el aislamiento de conectores.";
            return Err(refused(409, message).into());
        }
        self.preflight([(&*cli, &*model, effort.as_deref())])
            .await?;
        let cli = Cli::named(&cli).ok_or_else(ContractError::internal)?;
        let status = self.start(Start {
            id: member.to_owned(),
            cli,
            folder: PathBuf::from(ready.workspace.path),
            model,
            effort,
            prompt: prompt.to_owned(),
            resumes: Some(ready.conversation),
            silent,
            environment: self.commands.environment.clone(),
        });
        let status = status.await;
        let went_on = self.went_on(member, status, reason).await;
        drop(launching);
        went_on
    }

    async fn went_on(
        &self,
        member: &str,
        status: Result<Status, ContractError>,
        reason: Option<Reason>,
    ) -> Result<Kept, Unstarted> {
        let tried = |error: ContractError, outcome: Outcome| Unstarted {
            tried: true,
            reason,
            outcome: Some(outcome),
            ..error.into()
        };
        let uncertain = |error: ContractError| tried(error, Outcome::Uncertain);
        let status = status.map_err(uncertain)?;
        if !matches!(
            status.state,
            State::Busy | State::Idle | State::WaitingInput
        ) {
            let message = match status.known.error_code {
                Some("fleet_resume_unsupported") => {
                    "Kiro no anunció loadSession; no se abrió una conversación nueva. Usá clear \
                     para iniciar una recuperación explícita."
                }
                Some("fleet_kiro_auth_required_load") => {
                    "Kiro volvió a pedir autenticación al cargar la sesión. Verificá la \
                     autenticación de Kiro y reintentá start; no se abrió una conversación nueva."
                }
                _ => "El agente del Hub no confirmó la reanudación.",
            };
            let outcome = match status.known.recovery_state {
                Some("resume_unsupported") => Outcome::Unsupported,
                Some("recovery_instruction_failed") => Outcome::InstructionFailed,
                _ => Outcome::Uncertain,
            };
            return Err(Unstarted {
                code: status.known.error_code,
                recovery: status.known.recovery_state,
                ..tried(ContractError::new(503, message), outcome)
            });
        }
        let kept = self.status(member).await.map_err(|error| match error {
            crate::Error::Refused(error) => uncertain(error),
            crate::Error::Store(_) => uncertain(ContractError::new(
                503,
                "El Hub no confirmó la reanudación del agente. Inspecciona su estado antes de \
                 reintentar.",
            )),
        })?;
        let message = "El Hub no confirmó los metadatos del agente reanudado.";
        kept.ok_or_else(|| uncertain(ContractError::new(503, message)))
    }
}
