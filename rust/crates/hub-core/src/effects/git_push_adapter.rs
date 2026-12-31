//! `git_push` on the executor. The approved item names a repository, a ref and a commit; the
//! branches and the remote come from the delegation in force, so revoking it stops the push.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use hub_js::JsValue;
use hub_memory::Reply;
use hub_memory::data::{js, string};
use hub_memory::schedules::push_policy::DelegatedPushPolicy;
use sha2::{Digest, Sha256};

use super::executor::{ActionContext, Adapter, Outcome};
use super::git_push::{PreparedPush, PushOutcome, PushPolicy, PushRequest, Pusher, is_sha};

pub const GIT_PUSH_SERVER: &str = "local:git";
const KEYS: [&str; 6] = [
    "repo_id",
    "repo_path",
    "canonical_remote_url",
    "ref",
    "local_sha",
    "expected_remote_sha",
];

/// The delegation in force for a repository; `None` when none permits pushing it.
pub trait Policies: Send + Sync {
    fn policy<'a>(&'a self, repo_id: &'a str) -> Reply<'a, Option<DelegatedPushPolicy>, String>;
}

type Ready = (PreparedPush, PushRequest, PushPolicy);

pub struct GitPushAdapter {
    policies: Arc<dyn Policies>,
    pusher: Pusher,
    /// Admits a repository of this computer as the remote.
    allow_local_remote: bool,
    /// What `prepare` checked, for the `execute` of the same intent.
    ready: Mutex<HashMap<String, Ready>>,
}

fn field(effect: &JsValue, name: &str) -> String {
    string(effect.get(name)).unwrap_or_default()
}

fn digest(branch: &str, sha: &str) -> String {
    let hash = Sha256::digest(format!("{branch}\0{sha}"));
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn pushed(remote_ref: String, branch: &str, sha: &str) -> Outcome {
    Outcome {
        result_digest: Some(digest(branch, sha)),
        ..Outcome::succeeded(remote_ref)
    }
}

impl GitPushAdapter {
    pub fn new(policies: Arc<dyn Policies>, pusher: Pusher, allow_local_remote: bool) -> Self {
        Self {
            policies,
            pusher,
            allow_local_remote,
            ready: Mutex::default(),
        }
    }

    async fn request(&self, effect: &JsValue) -> Result<(PushRequest, PushPolicy), String> {
        let delegated = self.policies.policy(&field(effect, "repo_id")).await;
        let delegated = delegated
            .map_err(|_| "prepare_failed")?
            .ok_or("repo_not_delegated")?;
        if delegated.repo_path != field(effect, "repo_path")
            || delegated.canonical_remote_url != field(effect, "canonical_remote_url")
        {
            return Err("repo_mismatch".to_owned());
        }
        let request = PushRequest {
            repo_path: field(effect, "repo_path"),
            canonical_remote_url: field(effect, "canonical_remote_url"),
            branch_ref: field(effect, "ref"),
            local_sha: field(effect, "local_sha"),
            expected_remote_sha: string(effect.get("expected_remote_sha")),
        };
        let policy = PushPolicy {
            canonical_remote_url: delegated.canonical_remote_url,
            default_branch: delegated.default_branch,
            allowed_branches: delegated.allowed_branches,
            remote_name: delegated.remote_name,
            allow_local_remote: self.allow_local_remote,
        };
        Ok((request, policy))
    }

    fn ready(&self) -> std::sync::MutexGuard<'_, HashMap<String, Ready>> {
        self.ready.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Adapter for GitPushAdapter {
    fn kind(&self) -> &'static str {
        "git_push"
    }

    fn tools(&self) -> &'static [&'static str] {
        &[]
    }

    fn server(&self, _: &JsValue) -> Option<String> {
        Some(GIT_PUSH_SERVER.to_owned())
    }

    fn accepts(&self, effect: &JsValue) -> bool {
        let JsValue::Object(entries) = effect else {
            return false;
        };
        let known = entries
            .iter()
            .all(|(key, _)| KEYS.iter().any(|known| key.to_string_lossy() == *known));
        let complete = KEYS.iter().all(|key| effect.get(key).is_some());
        let text = |name: &str| match effect.get(name) {
            Some(JsValue::String(value)) => (1..=4000).contains(&value.units().len()),
            _ => false,
        };
        let sha = |name: &str| string(effect.get(name)).is_some_and(|value| is_sha(&value));
        known
            && complete
            && ["repo_id", "repo_path", "canonical_remote_url", "ref"]
                .into_iter()
                .all(text)
            && hub_js::path::is_absolute(field(effect, "repo_path"))
            && field(effect, "ref").starts_with("refs/heads/")
            && sha("local_sha")
            && (effect.get("expected_remote_sha") == Some(&JsValue::Null)
                || sha("expected_remote_sha"))
    }

    fn prepare<'a>(
        &'a self,
        context: &'a ActionContext,
        effect: &'a JsValue,
    ) -> Reply<'a, JsValue, String> {
        Box::pin(async move {
            let (request, policy) = self.request(effect).await?;
            let prepared = self.pusher.prepare(&request, &policy).await?;
            let ready = (prepared, request, policy);
            self.ready().insert(context.intent_id.clone(), ready);
            Ok(js(context.intent_id.as_str()))
        })
    }

    fn execute<'a>(
        &'a self,
        context: &'a ActionContext,
        _: &'a JsValue,
    ) -> Reply<'a, Outcome, String> {
        Box::pin(async move {
            let ready = self.ready().remove(&context.intent_id);
            let Some((prepared, request, policy)) = ready else {
                return Ok(Outcome::rejected("invalid_item"));
            };
            Ok(
                match self.pusher.execute(&prepared, &request, &policy).await {
                    PushOutcome::Pushed { remote_sha } => {
                        let branch = &prepared.branch;
                        pushed(format!("refs/heads/{branch}"), branch, &remote_sha)
                    }
                    PushOutcome::Rejected(code) => Outcome::rejected(code),
                    PushOutcome::Uncertain => Outcome::uncertain("push_uncertain"),
                },
            )
        })
    }

    /// Only a remote already at the approved commit is evidence; a tip that still matches the
    /// expected one proves nothing about an earlier attempt.
    fn reconcile<'a>(
        &'a self,
        _: &'a ActionContext,
        effect: &'a JsValue,
    ) -> Reply<'a, Option<Outcome>, String> {
        Box::pin(async move {
            let Ok((request, policy)) = self.request(effect).await else {
                return Ok(None);
            };
            let applied = self.pusher.applied(&request, &policy).await;
            Ok(matches!(applied, Ok(true)).then(|| {
                let remote_ref = field(effect, "ref");
                let branch = remote_ref
                    .strip_prefix("refs/heads/")
                    .unwrap_or_default()
                    .to_owned();
                pushed(remote_ref, &branch, &request.local_sha)
            }))
        })
    }
}
