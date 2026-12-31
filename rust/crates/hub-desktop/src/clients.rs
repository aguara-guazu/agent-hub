//! `clients.ts`: starts Claude Desktop again so that it reads its list of tools, which it reads once.
//! It is asked to close and never forced.
//!
//! On Windows its processes are told by their folder, not only by their name: the installer of
//! Claude Code leaves a `claude.exe` too, and closing it could close the console where it runs.

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::command::{Failed, Runner, Spawner};
use crate::i18n::Texts;

pub const CLAUDE_DESKTOP: &str = "claude_desktop";
const BUNDLE_ID: &str = "com.anthropic.claudefordesktop";
const PROCESS: &str = "Claude";
const WINDOWS_PROCESSES: &str = "Get-Process -Name Claude -ErrorAction SilentlyContinue | \
    Where-Object { $_.Path -like ($env:LOCALAPPDATA + '\\AnthropicClaude\\*') -or $_.Path -like \
    ($env:ProgramFiles + '\\WindowsApps\\*') }";
const TOOL_LIMIT: Duration = Duration::from_secs(10);
const CLOSE_LIMIT: Duration = Duration::from_secs(15);
const LOOK_EVERY: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Windows,
    Linux,
}

impl Platform {
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Linux
        }
    }

    /// As the texts and the configuration of 1.0.x name it.
    pub fn name(self) -> &'static str {
        match self {
            Self::MacOs => "darwin",
            Self::Windows => "win32",
            Self::Linux => "linux",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub ok: bool,
    pub detail: String,
}

pub struct Clients {
    pub platform: Platform,
    /// `LOCALAPPDATA`.
    pub local_data: Option<String>,
    pub runner: Arc<dyn Runner>,
    pub spawner: Arc<dyn Spawner>,
    pub exists: fn(&str) -> bool,
}

impl Clients {
    pub fn can_restart(&self, kind: &str) -> bool {
        kind == CLAUDE_DESKTOP && self.platform != Platform::Linux
    }

    async fn run(&self, command: &str, args: &[&str]) -> bool {
        let args = args.iter().map(OsString::from).collect();
        let ran = tokio::time::timeout(TOOL_LIMIT, self.runner.run(command, args)).await;
        ran.unwrap_or_else(|_| Err(Failed::default())).is_ok()
    }

    async fn powershell(&self, script: &str) -> bool {
        let args = ["-NoProfile", "-NonInteractive", "-Command", script];
        self.run("powershell", &args).await
    }

    pub async fn is_running(&self, kind: &str) -> bool {
        match self.platform {
            _ if kind != CLAUDE_DESKTOP => false,
            Platform::MacOs => self.run("pgrep", &["-x", PROCESS]).await,
            Platform::Windows => {
                let script =
                    format!("if (@({WINDOWS_PROCESSES}).Count) {{ exit 0 }} else {{ exit 1 }}");
                self.powershell(&script).await
            }
            Platform::Linux => false,
        }
    }

    async fn closes(&self, kind: &str) -> bool {
        let limit = tokio::time::Instant::now() + CLOSE_LIMIT;
        while tokio::time::Instant::now() < limit {
            if !self.is_running(kind).await {
                return true;
            }
            tokio::time::sleep(LOOK_EVERY).await;
        }
        !self.is_running(kind).await
    }

    /// Where it may be on Windows: the classic installation and the alias of the one of the store.
    fn programs(&self) -> Vec<String> {
        let places = [
            "AnthropicClaude\\claude.exe",
            "Microsoft\\WindowsApps\\Claude.exe",
        ];
        let local = self.local_data.iter().filter(|local| !local.is_empty());
        local
            .flat_map(|local| {
                let local = local.trim_end_matches(['\\', '/']);
                places.map(|place| format!("{local}\\{place}"))
            })
            .collect()
    }

    /// Closes it with courtesy and opens it again; when it is closed, it is only opened.
    pub async fn restart(&self, kind: &str, texts: &Texts) -> Outcome {
        let end = |ok: bool, key: &str| Outcome {
            ok,
            detail: texts.text(&format!("clientRestart.{key}"), &[]),
        };
        if !self.can_restart(kind) {
            let values = [("client", kind), ("platform", self.platform.name())];
            return Outcome {
                ok: false,
                detail: texts.text("clientRestart.unsupported", &values),
            };
        }
        let running = self.is_running(kind).await;
        if running {
            if self.platform == Platform::MacOs {
                let quit = format!("tell application id \"{BUNDLE_ID}\" to quit");
                // Without the permission to automate it, the signal closes it with courtesy too.
                if !self.run("osascript", &["-e", &quit]).await {
                    self.run("pkill", &["-TERM", "-x", PROCESS]).await;
                }
            } else {
                let close = format!(
                    "{WINDOWS_PROCESSES} | ForEach-Object {{ $null = $_.CloseMainWindow() }}"
                );
                self.powershell(&close).await;
            }
            if !self.closes(kind).await {
                return end(false, "didNotClose");
            }
        }
        if self.platform == Platform::MacOs {
            if !self.run("open", &["-b", BUNDLE_ID]).await {
                return end(false, "reopenFailed");
            }
        } else {
            let program = self.programs().into_iter().find(|path| (self.exists)(path));
            // As in 1.0.x, a program that does not start is not told.
            let _ = match &program {
                Some(program) => self.spawner.spawn(Path::new(program), &[]),
                None => self
                    .spawner
                    .spawn(Path::new("cmd"), &["/c", "start", "", "claude://"]),
            };
        }
        end(true, if running { "reopened" } else { "opened" })
    }
}
