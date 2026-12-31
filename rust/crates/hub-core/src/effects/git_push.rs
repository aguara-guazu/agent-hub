//! The push of an approved commit to one branch. Nothing is forced, every guard runs again just
//! before sending, and a refusal is only told with proof that nothing was sent.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use hub_contracts::memory::trimmed;
use hub_gateway::platform::child_env;
use hub_memory::Reply;
use regress::Regex;
use tokio::process::Command;
use url::Url;

const TIME_LIMIT: Duration = Duration::from_secs(60);
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const PROTECTED: [&str; 2] = ["main", "master"];
/// Settings of the repository that name a program git would run during a push.
const EXECUTABLE_CONFIG: &str = r"^(core\.(sshcommand|gitproxy|askpass)|credential\..*|include(if\..*)?\.path|remote\..*\.(receivepack|uploadpack|vcs|proxy))$";
/// Any `http.*` key of the repository can send the credentials of the push somewhere else.
const HTTP_CONFIG: &str = r"^http\..*";
/// A rewrite in any scope changes the destination after it was checked.
const REWRITE_CONFIG: &str = r"^url\..*\.(insteadof|pushinsteadof)$";
/// Run by git with the ids it is about to announce, so the remote tip is compared at push time.
const PRE_PUSH: &str = r#"#!/bin/sh
n=0
reject() { printf '%s' "$AGENTHUB_PUSH_NONCE" > "$AGENTHUB_PUSH_SENTINEL"; exit 1; }
[ "$2" = "$AGENTHUB_PUSH_URL" ] || reject
while read -r lref lsha rref rsha; do
  n=$((n+1))
  if [ "$lsha" != "$AGENTHUB_PUSH_LOCAL_SHA" ] || [ "$rref" != "refs/heads/$AGENTHUB_PUSH_BRANCH" ] || [ "$rsha" != "$AGENTHUB_PUSH_REMOTE_SHA" ]; then
    reject
  fi
done
[ "$n" = 1 ] || reject
"#;

static SHA: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new("^(?:[0-9a-f]{40}|[0-9a-f]{64})$").ok());
static REMOTE_NAME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new("^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$").ok());
static BRANCH: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new("^[A-Za-z0-9._][A-Za-z0-9._/-]{0,199}$").ok());
static UNPRINTABLE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"[\s\x00-\x1f\x7f]").ok());
static SCP: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]+@[A-Za-z0-9.-]+:(?!//)\S+$").ok());
static SYMREF: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^ref: refs/heads/(\S+)\tHEAD$").ok());
static HEAD_LINE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^([0-9a-f]{40,64})\trefs/heads/(\S+)$").ok());
static SCOPED: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(local|worktree|command)\t").ok());
static SENT: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^[ *]\t").ok());
static REFUSED: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^!\t.*\[rejected\]").ok());

fn fits(pattern: &LazyLock<Option<Regex>>, value: &str) -> bool {
    pattern
        .as_ref()
        .is_some_and(|pattern| pattern.find(value).is_some())
}

pub fn is_sha(value: &str) -> bool {
    fits(&SHA, value)
}

#[derive(Clone, Debug, Default)]
pub struct GitResult {
    /// `None` when git did not end with a code of its own.
    pub code: Option<i32>,
    pub completed: bool,
    pub stdout: String,
}

pub type Environment = BTreeMap<OsString, OsString>;

pub trait GitRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        arguments: Vec<String>,
        directory: &'a Path,
        environment: Environment,
        limit: Duration,
    ) -> Reply<'a, GitResult, String>;
}

/// The git of this computer.
pub struct InstalledGit;

impl GitRunner for InstalledGit {
    fn run<'a>(
        &'a self,
        arguments: Vec<String>,
        directory: &'a Path,
        environment: Environment,
        limit: Duration,
    ) -> Reply<'a, GitResult, String> {
        Box::pin(async move {
            let mut command = Command::new("git");
            command
                .args(&arguments)
                .current_dir(directory)
                .env_clear()
                .envs(environment)
                .stdin(Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            command.creation_flags(0x0800_0000);
            let output = tokio::time::timeout(limit, command.output()).await;
            let Ok(Ok(output)) = output else {
                return Ok(GitResult::default());
            };
            let code = output.status.code();
            let whole = output.stdout.len() <= OUTPUT_LIMIT && output.stderr.len() <= OUTPUT_LIMIT;
            Ok(GitResult {
                code: code.filter(|_| whole),
                completed: code.is_some() && whole,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            })
        })
    }
}

/// The environment of a push: no inherited `GIT_*` variable, which could change where or how git
/// sends.
fn environment(allow_local: bool, extra: &[(&str, String)]) -> Environment {
    let inherited = std::env::vars_os()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .filter(|name| name.to_ascii_uppercase().starts_with("GIT_"))
        .map(|name| (name, None));
    let protocols = if allow_local {
        "https:ssh:file"
    } else {
        "https:ssh"
    };
    let fixed = [
        ("GIT_TERMINAL_PROMPT", "0".to_owned()),
        ("GIT_ALLOW_PROTOCOL", protocols.to_owned()),
    ];
    let added = fixed
        .iter()
        .chain(extra)
        .map(|(name, value)| ((*name).to_owned(), Some(value.clone())));
    child_env(inherited.chain(added).collect::<Vec<_>>())
}

/// What the approved item asks for.
#[derive(Clone, Debug)]
pub struct PushRequest {
    pub repo_path: String,
    pub canonical_remote_url: String,
    pub branch_ref: String,
    pub local_sha: String,
    /// The remote tip seen when the item was built; `None` when the branch did not exist.
    pub expected_remote_sha: Option<String>,
}

/// The limits, from the delegation in force and never from the item.
#[derive(Clone, Debug)]
pub struct PushPolicy {
    pub canonical_remote_url: String,
    pub default_branch: String,
    pub allowed_branches: Vec<String>,
    pub remote_name: String,
    pub allow_local_remote: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedPush {
    pub repo: PathBuf,
    pub url: String,
    pub branch: String,
    pub local_sha: String,
    pub remote_sha: Option<String>,
    pub local_remote: bool,
}

#[derive(Clone, Debug)]
pub enum PushOutcome {
    Pushed {
        remote_sha: String,
    },
    /// Proven: nothing was sent.
    Rejected(&'static str),
    /// No proof either way: it is reconciled and never sent again.
    Uncertain,
}

/// Why nothing may be sent.
pub type Refusal = &'static str;

fn allowed(branch: &str, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|pattern| match pattern.strip_suffix('*') {
            Some(prefix) if prefix.ends_with('/') => {
                branch.starts_with(prefix) && branch.len() >= pattern.len()
            }
            _ => pattern == branch,
        })
}

/// `network`, or `local` when the policy allows it: no credentials in the URL and no transport
/// driven by a helper.
fn remote_kind(url: &str, allow_local: bool) -> Option<bool> {
    if url.is_empty() || url.starts_with('-') || fits(&UNPRINTABLE, url) {
        return None;
    }
    if fits(&SCP, url) {
        return Some(false);
    }
    if allow_local && (hub_js::path::is_absolute(url) || url.starts_with("file:///")) {
        return Some(true);
    }
    let parsed = Url::parse(url).ok()?;
    parsed.host_str().filter(|host| !host.is_empty())?;
    if parsed
        .password()
        .is_some_and(|password| !password.is_empty())
    {
        return None;
    }
    let network =
        parsed.scheme() == "ssh" || (parsed.scheme() == "https" && parsed.username().is_empty());
    network.then_some(false)
}

/// The branch of an approved `refs/heads/<branch>`.
fn validate(item: &PushRequest, policy: &PushPolicy) -> Result<String, Refusal> {
    let invalid = "invalid_item";
    if !hub_js::path::is_absolute(&item.repo_path) || item.repo_path.contains('\0') {
        return Err(invalid);
    }
    let branch = item
        .branch_ref
        .strip_prefix("refs/heads/")
        .unwrap_or_default();
    if !fits(&BRANCH, branch)
        || branch.contains("..")
        || branch.ends_with('/')
        || branch.ends_with(".lock")
        || branch == "HEAD"
    {
        return Err(invalid);
    }
    if item.canonical_remote_url.is_empty() || !is_sha(&item.local_sha) {
        return Err(invalid);
    }
    if let Some(expected) = &item.expected_remote_sha
        && (!is_sha(expected) || expected.len() != item.local_sha.len())
    {
        return Err(invalid);
    }
    if item.expected_remote_sha.as_ref() == Some(&item.local_sha) {
        return Err(invalid);
    }
    if policy.allowed_branches.is_empty() {
        return Err("branch_not_allowed");
    }
    if policy.canonical_remote_url.is_empty()
        || !fits(&BRANCH, &policy.default_branch)
        || !fits(&REMOTE_NAME, &policy.remote_name)
    {
        return Err(invalid);
    }
    Ok(branch.to_owned())
}

struct Target {
    url: String,
    local: bool,
}

struct Tip {
    tip: Option<String>,
    default_branch: Option<String>,
}

/// The repositories being pushed now, one at a time each.
static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Mutex::default);

#[derive(Clone)]
pub struct Pusher {
    pub git: Arc<dyn GitRunner>,
}

impl Pusher {
    async fn git(
        &self,
        arguments: &[&str],
        directory: &Path,
        environment: Environment,
        limit: Duration,
    ) -> GitResult {
        let arguments = arguments.iter().map(|one| (*one).to_owned()).collect();
        let ran = self.git.run(arguments, directory, environment, limit);
        ran.await.unwrap_or_default()
    }

    async fn local(&self, arguments: &[&str], repo: &Path) -> GitResult {
        self.git(arguments, repo, environment(false, &[]), TIME_LIMIT)
            .await
    }

    /// Refuses a configuration that could run a program, rewrite the destination or reroute the
    /// credentials during a push.
    async fn safe_config(&self, repo: &Path) -> Result<(), Refusal> {
        let patterns = [
            (EXECUTABLE_CONFIG, true),
            (HTTP_CONFIG, true),
            (REWRITE_CONFIG, false),
        ];
        for (pattern, only_scoped) in patterns {
            let arguments = ["config", "--show-scope", "--get-regexp", pattern];
            let result = self.local(&arguments, repo).await;
            // Exit 1 is "no match"; anything else means the configuration was not inspected.
            if !result.completed || !matches!(result.code, Some(0 | 1)) {
                return Err("unsafe_repo_config");
            }
            let found = result.code == Some(0)
                && result
                    .stdout
                    .split('\n')
                    .any(|line| !line.is_empty() && (!only_scoped || fits(&SCOPED, line)));
            if found {
                return Err("unsafe_repo_config");
            }
        }
        Ok(())
    }

    async fn target(
        &self,
        item: &PushRequest,
        policy: &PushPolicy,
        repo: &Path,
    ) -> Result<Target, Refusal> {
        let mut urls = Vec::new();
        for push in [false, true] {
            let mut arguments = vec!["remote", "get-url"];
            if push {
                arguments.push("--push");
            }
            arguments.extend(["--all", policy.remote_name.as_str()]);
            let environment = environment(policy.allow_local_remote, &[]);
            let result = self.git(&arguments, repo, environment, TIME_LIMIT).await;
            let lines = result.stdout.split('\n').map(trimmed);
            let found: Vec<String> = lines
                .filter(|line| result.code == Some(0) && !line.is_empty())
                .map(str::to_owned)
                .collect();
            urls.push(found);
        }
        // A second push destination would send the objects somewhere nobody approved.
        let url = match urls.as_slice() {
            [fetch, push] if fetch.len() == 1 && push == fetch => fetch[0].clone(),
            _ => return Err("remote_ambiguous"),
        };
        let local = remote_kind(&url, policy.allow_local_remote).ok_or("remote_not_allowed")?;
        if item.canonical_remote_url != url || policy.canonical_remote_url != url {
            return Err("remote_mismatch");
        }
        Ok(Target { url, local })
    }

    async fn tip(
        &self,
        target: &Target,
        branch: &str,
        repo: &Path,
        allow_local: bool,
    ) -> Result<Tip, Refusal> {
        let wanted = format!("refs/heads/{branch}");
        let arguments = ["ls-remote", "--symref", &target.url, "HEAD", &wanted];
        let environment = environment(allow_local, &[]);
        let result = self.git(&arguments, repo, environment, TIME_LIMIT).await;
        if result.code != Some(0) || !result.completed {
            return Err("remote_unreachable");
        }
        let mut found = Tip {
            tip: None,
            default_branch: None,
        };
        for line in result.stdout.split('\n') {
            if let Some(symref) = SYMREF.as_ref().and_then(|pattern| pattern.find(line))
                && let Some(name) = symref.group(1)
            {
                found.default_branch = Some(line[name].to_owned());
            }
            if let Some(head) = HEAD_LINE.as_ref().and_then(|pattern| pattern.find(line))
                && let (Some(sha), Some(name)) = (head.group(1), head.group(2))
                && &line[name] == branch
            {
                found.tip = Some(line[sha].to_owned());
            }
        }
        Ok(found)
    }

    fn root(path: &str) -> Option<PathBuf> {
        hub_js::path::realpath_promises(Path::new(path)).ok()
    }

    /// Reads only: every refusal here happens before an object leaves the computer.
    pub async fn prepare(
        &self,
        item: &PushRequest,
        policy: &PushPolicy,
    ) -> Result<PreparedPush, Refusal> {
        let branch = validate(item, policy)?;
        let repo = Self::root(&item.repo_path).ok_or("repo_not_canonical")?;
        let top = self.local(&["rev-parse", "--show-toplevel"], &repo).await;
        let root = (top.code == Some(0))
            .then(|| Self::root(trimmed(&top.stdout)))
            .flatten();
        if root.as_ref() != Some(&repo)
            || Path::new(&item.repo_path).as_os_str() != repo.as_os_str()
        {
            return Err("repo_not_canonical");
        }
        self.safe_config(&repo).await?;
        for name in ["HEAD".to_owned(), format!("refs/heads/{branch}")] {
            let commit = format!("{name}^{{commit}}");
            let arguments = ["rev-parse", "--verify", "--quiet", &commit];
            let result = self.local(&arguments, &repo).await;
            if result.code != Some(0) || trimmed(&result.stdout) != item.local_sha {
                return Err("head_mismatch");
            }
        }
        if !allowed(&branch, &policy.allowed_branches) {
            return Err("branch_not_allowed");
        }
        let target = self.target(item, policy, &repo).await?;
        let found = self
            .tip(&target, &branch, &repo, policy.allow_local_remote)
            .await?;
        let default_branch = found.default_branch.ok_or("default_branch_unknown")?;
        if branch == default_branch
            || branch == policy.default_branch
            || PROTECTED.contains(&branch.as_str())
        {
            return Err("branch_protected");
        }
        if found.tip != item.expected_remote_sha {
            return Err("remote_mismatch");
        }
        if let Some(tip) = &found.tip {
            let arguments = ["merge-base", "--is-ancestor", tip, &item.local_sha];
            if self.local(&arguments, &repo).await.code != Some(0) {
                return Err("not_fast_forward");
            }
        }
        Ok(PreparedPush {
            repo,
            url: target.url,
            branch,
            local_sha: item.local_sha.clone(),
            remote_sha: found.tip,
            local_remote: target.local,
        })
    }

    /// Sends `<sha>:refs/heads/<branch>` without force, under a lock of the repository, with the
    /// hooks of the repository replaced by the guard of the single ref.
    pub async fn execute(
        &self,
        prepared: &PreparedPush,
        item: &PushRequest,
        policy: &PushPolicy,
    ) -> PushOutcome {
        if cfg!(windows) {
            return PushOutcome::Rejected("platform_unverified");
        }
        let lock = LOCKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(prepared.repo.clone())
            .or_default()
            .clone();
        let _held = lock.lock().await;
        let fresh = match self.prepare(item, policy).await {
            Ok(fresh) => fresh,
            Err(code) => return PushOutcome::Rejected(code),
        };
        if &fresh != prepared {
            return PushOutcome::Rejected("remote_mismatch");
        }
        let Ok(hooks) = Hooks::create() else {
            return PushOutcome::Uncertain;
        };
        self.send(&fresh, &hooks).await
    }

    async fn send(&self, fresh: &PreparedPush, hooks: &Hooks) -> PushOutcome {
        let sentinel = hooks.directory.join("rejected");
        let remote_sha = fresh.remote_sha.clone();
        let extra = [
            ("AGENTHUB_PUSH_LOCAL_SHA", fresh.local_sha.clone()),
            ("AGENTHUB_PUSH_BRANCH", fresh.branch.clone()),
            (
                "AGENTHUB_PUSH_SENTINEL",
                sentinel.to_string_lossy().into_owned(),
            ),
            ("AGENTHUB_PUSH_NONCE", hooks.nonce.clone()),
            ("AGENTHUB_PUSH_URL", fresh.url.clone()),
            (
                "AGENTHUB_PUSH_REMOTE_SHA",
                remote_sha.unwrap_or_else(|| "0".repeat(fresh.local_sha.len())),
            ),
        ];
        let path = format!("core.hooksPath={}", hooks.directory.display());
        let update = format!("{}:refs/heads/{}", fresh.local_sha, fresh.branch);
        let arguments = [
            "-c",
            &path,
            "-c",
            "push.followTags=false",
            "-c",
            "push.recurseSubmodules=no",
            "push",
            "--porcelain",
            "--no-follow-tags",
            "--no-recurse-submodules",
            &fresh.url,
            &update,
        ];
        let environment = environment(fresh.local_remote, &extra);
        let result = self
            .git(&arguments, &fresh.repo, environment, TIME_LIMIT)
            .await;
        if !result.completed {
            return PushOutcome::Uncertain;
        }
        let mut lines = result.stdout.split('\n');
        if result.code == Some(0) && lines.clone().any(|line| fits(&SENT, line)) {
            return PushOutcome::Pushed {
                remote_sha: fresh.local_sha.clone(),
            };
        }
        if std::fs::read_to_string(&sentinel).is_ok_and(|text| text == hooks.nonce) {
            return PushOutcome::Rejected("remote_mismatch");
        }
        if lines.any(|line| fits(&REFUSED, line)) {
            return PushOutcome::Rejected("not_fast_forward");
        }
        PushOutcome::Uncertain
    }

    /// Whether the remote already holds the approved commit, after an uncertain result. It never
    /// pushes.
    pub async fn applied(&self, item: &PushRequest, policy: &PushPolicy) -> Result<bool, Refusal> {
        let branch = validate(item, policy)?;
        let repo = Self::root(&item.repo_path)
            .filter(|repo| repo.as_os_str() == Path::new(&item.repo_path).as_os_str())
            .ok_or("repo_not_canonical")?;
        self.safe_config(&repo).await?;
        let target = self.target(item, policy, &repo).await?;
        let found = self
            .tip(&target, &branch, &repo, policy.allow_local_remote)
            .await?;
        Ok(found.tip.as_ref() == Some(&item.local_sha))
    }
}

/// The folder of the guard, removed with it.
struct Hooks {
    directory: PathBuf,
    nonce: String,
}

impl Hooks {
    fn create() -> std::io::Result<Self> {
        let mut random = [0_u8; 24];
        getrandom::fill(&mut random).map_err(std::io::Error::other)?;
        let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let name: String = hex(&random[..8]);
        let directory = std::env::temp_dir().join(format!("agenthub-push-{name}"));
        #[allow(unused_mut)]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&directory)?;
        let hooks = Self {
            directory,
            nonce: hex(&random[8..]),
        };
        let script = hooks.directory.join("pre-push");
        std::fs::write(&script, PRE_PUSH)?;
        #[cfg(unix)]
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        Ok(hooks)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        // The folder is temporary and holds nothing to keep.
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}
