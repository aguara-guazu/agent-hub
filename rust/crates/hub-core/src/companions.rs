//! The agents of this computer that talk among them: who may, and how to reach their programs.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use hub_contracts::ContractError;
use hub_gateway::native_process::{Inspection, inspect_native_process};
use hub_gateway::platform::codex_native_launch;
use hub_memory::agents::operations::Clients;
use hub_memory::agents::runtime::{Process, Programs, Undelivered};
use hub_memory::clis::{self, Cli};
use hub_memory::error::Result;
use hub_memory::{Reply, Request};
use tokio::process::Command;

use crate::input::refuse;
use crate::policy::has_memory_tools;
use crate::session;
use crate::store::{Agent, Sql, Store};

const QUEUE_LIMIT: Duration = Duration::from_secs(15);

/// The catalog, for the agents of the person.
#[derive(Clone)]
pub struct Book {
    pub store: Store,
    pub owner: String,
}

impl Book {
    /// Whether `agent` is there and has every one of these tools of the memory.
    pub fn offers(&self, agent: &str, tools: &[&str]) -> bool {
        let offered = self.store.work(|sql| match sql.agent(agent)? {
            Some(agent) => has_memory_tools(sql, agent, tools),
            None => Ok(false),
        });
        offered.unwrap_or(false)
    }

    /// The agent that a request comes from.
    fn known(
        &self,
        sql: &Sql<'_>,
        request: &Request,
        id: &str,
        stranger: &'static str,
    ) -> Result<Agent> {
        let daemon = session::daemon(sql, request)?;
        let own = |agent: &Agent| {
            daemon.user.id == self.owner
                && agent.machine_id == daemon.machine.id
                && daemon.agent_id.as_deref().is_none_or(|only| only == id)
        };
        match sql.agent(id)?.filter(own) {
            Some(agent) => Ok(agent),
            None => refuse(403, stranger),
        }
    }

    /// The program of the agent that a request comes from, if it has this tool of the memory.
    fn program(
        &self,
        request: &Request,
        id: &str,
        tool: &str,
        stranger: &'static str,
        off: &'static str,
    ) -> Result<String, ContractError> {
        let program = self.store.work(|sql| {
            let agent = self.known(sql, request, id, stranger)?;
            let cli = agent.cli_kind.clone();
            match has_memory_tools(sql, agent, &[tool])? {
                true => Ok(cli),
                false => refuse(403, off),
            }
        });
        program.map_err(ContractError::from)
    }
}

impl Clients for Book {
    fn enter<'a>(&'a self, request: &'a Request, agent: &'a str) -> Reply<'a, String> {
        let stranger = "La sesión no pertenece a este daemon local";
        let off = "La colaboración local está deshabilitada para este agente";
        Box::pin(async move { self.program(request, agent, "chat_join", stranger, off) })
    }

    fn report<'a>(&'a self, request: &'a Request, agent: &'a str) -> Reply<'a, String> {
        let stranger = "El cliente no pertenece a este daemon local";
        let off = "La consulta de cuotas está deshabilitada para este cliente";
        Box::pin(async move { self.program(request, agent, "usage_status", stranger, off) })
    }
}

/// The programs that are open on this computer.
pub struct Nearby {
    installed: clis::Programs,
}

impl Nearby {
    pub fn here(home: &Path) -> Self {
        Self {
            installed: clis::Programs::here(home),
        }
    }

    /// Without a shell. What npm installs on Windows opens a console, except for the program that
    /// it would start.
    fn codex(&self) -> Option<Command> {
        let codex: PathBuf = self.installed.cli(Cli::Codex)?;
        let env: Vec<(String, String)> = std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        let arch = match cfg!(target_arch = "aarch64") {
            true => "arm64",
            false => "x64",
        };
        if let Some(native) = codex_native_launch(&codex, &env, arch, cfg!(windows)) {
            let mut command = Command::new(native.command);
            command.envs(native.env);
            return Some(command);
        }
        if codex.extension().is_some_and(|extension| extension == "js") {
            let mut command = Command::new("node");
            command.arg(codex);
            return Some(command);
        }
        Some(Command::new(codex))
    }
}

impl Programs for Nearby {
    fn queue<'a>(&'a self, conversation: &'a str, text: &'a str) -> Reply<'a, (), Undelivered> {
        Box::pin(async move {
            let mut command = self.codex().ok_or(Undelivered::Failed)?;
            command
                .args(["queue", "--thread", conversation, "--message", text])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            command.creation_flags(0x0800_0000);
            // Without a receipt of its refusal, it may have taken the text even when it fails.
            let ended = tokio::time::timeout(QUEUE_LIMIT, command.status()).await;
            match ended {
                Ok(Ok(status)) if status.success() => Ok(()),
                _ => Err(Undelivered::Uncertain),
            }
        })
    }

    fn process(&self, id: u32) -> Reply<'_, Process> {
        Box::pin(async move {
            Ok(match inspect_native_process(id).await {
                Inspection::Running(process) => Process::Born(process.started),
                Inspection::Exited => Process::Gone,
                Inspection::Unavailable => Process::Unknown,
            })
        })
    }
}
