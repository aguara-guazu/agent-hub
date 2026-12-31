//! `update-report.ts`: what is shown of an update and the pure rules of the main process.

use std::path::MAIN_SEPARATOR;

use serde::Serialize;

/// A stable reason for an update to wait.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UpdateReason {
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Waiting {
    pub coordinators: u64,
    pub leaders_in_turn: u64,
    pub members: u64,
}

/// The advance of the coordinated stop that comes before applying an update.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStopReport {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grace_started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<Waiting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdatePhase {
    #[default]
    Idle,
    Checking,
    Available,
    Downloading,
    Ready,
    Postponed,
    Applying,
    Failed,
    Disabled,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct UpdateReport {
    pub phase: UpdatePhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasons: Option<Vec<UpdateReason>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<UpdateStopReport>,
}

/// A stable line for the log: same reasons, same text, whatever the order.
pub fn postponed_line(reasons: &[UpdateReason]) -> String {
    let mut sorted: Vec<&UpdateReason> = reasons.iter().collect();
    sorted.sort_by(|a, b| a.code.encode_utf16().cmp(b.code.encode_utf16()));
    let words = sorted.iter().map(|reason| match reason.count {
        Some(count) => format!("{}={count}", reason.code),
        None => reason.code.clone(),
    });
    words.collect::<Vec<_>>().join(",")
}

/// The folders of a launch, and the real ones of the person.
#[derive(Clone, Debug)]
pub struct OverrideCheck {
    pub install: String,
    pub state: String,
    pub home: String,
    pub real_install: String,
    pub real_state: String,
    pub real_home: String,
}

/// Two paths overlap when they are the same or one holds the other.
fn overlaps(a: &str, b: &str) -> bool {
    let closed = |path: &str| {
        if path.ends_with(MAIN_SEPARATOR) {
            path.to_owned()
        } else {
            format!("{path}{MAIN_SEPARATOR}")
        }
    };
    a == b || closed(a).starts_with(&closed(b)) || closed(b).starts_with(&closed(a))
}

/// With a test server on loopback, neither the installation, the state nor the home may be the
/// real ones, nor be inside or above them. The paths come already resolved, so a link towards the
/// real ones is refused too.
pub fn override_is_safe(check: &OverrideCheck) -> bool {
    !overlaps(&check.install, &check.real_install)
        && !overlaps(&check.state, &check.real_state)
        && !overlaps(&check.home, &check.real_home)
}
