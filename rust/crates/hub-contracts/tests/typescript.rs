//! Writes the TypeScript declarations React reads and fails when the committed files are stale.
//! `HUB_CONTRACTS_WRITE=1 cargo test -p hub-contracts --features ts --test typescript` rewrites them.

#![cfg(feature = "ts")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use hub_contracts::{assistants, catalog, interhub, modules, usage};
use std::path::Path;
use ts_rs::{Config, TS};

const HEADER: &str = "// Generated from the Rust crate hub-contracts. Do not edit.\n";

/// Name and declaration of each exported type.
macro_rules! declarations {
    ($config:expr, [$($rust:ty),+ $(,)?]) => {
        vec![$((<$rust as TS>::ident($config), <$rust as TS>::decl($config))),+]
    };
}

fn types(config: &Config) -> Vec<(String, String)> {
    let mut all = declarations!(
        config,
        [
            catalog::LocalUnmanaged,
            catalog::LocalUnmanagedServer,
            catalog::LocalUnmanagedSkill,
            catalog::UnmanagedInventoryError,
            catalog::EntitySummary,
            catalog::ProjectSummary,
            catalog::FactSummary,
            catalog::EntityRef,
            catalog::TitledRef,
            catalog::ScheduleRestoreInfo,
            catalog::RestorePreviousState,
            interhub::InterhubAgentRole,
            interhub::InterhubMessageOrigin,
            interhub::InterhubOrphanChannel,
            interhub::InterhubOrphanHub,
            interhub::InterhubProjectUnlinkReason,
            interhub::InterhubRoster,
            interhub::InterhubRosterAgent,
            interhub::InterhubRosterHub,
            usage::UsageQuotaAvailability,
            usage::UsageQuotaSnapshot,
            usage::UsageQuotaState,
            usage::UsageQuotaWindow,
            usage::UsageQuotaWindowEvidence,
            usage::UsageQuotaStatusEvidence,
            usage::UsageQuotaObservation,
            usage::UsageQuotaSource,
            usage::UsageQuotaUnit,
            usage::UsageQuotaPoolScope,
            usage::UsageQuotaIdentityConfidence,
            usage::UsageQuotaModelScope,
            assistants::CaseRow,
            assistants::CaseState,
            assistants::Evidence,
            assistants::JiraAssigneeScope,
            assistants::NoticeEntry,
            assistants::NoticeKind,
            assistants::NoticeSettings,
            assistants::NotionContractSettings,
            assistants::PortfolioPolicy,
            assistants::Profile,
            assistants::Role,
            assistants::SignalKind,
            assistants::Watch,
        ]
    );
    all.sort_by(|left, right| left.0.cmp(&right.0));
    all
}

fn types_file(config: &Config) -> String {
    let body: Vec<String> = types(config)
        .into_iter()
        .map(|(_, declaration)| format!("export {declaration}\n"))
        .collect();
    format!("{HEADER}\n{}", body.join("\n"))
}

fn modules_file() -> String {
    let ids: Vec<String> = modules::MODULES
        .iter()
        .map(|module| serde_json::to_string(&module.id).unwrap())
        .collect();
    let definitions = serde_json::to_string_pretty(&modules::MODULES[..]).unwrap();
    let tracking = serde_json::to_string(&modules::CONTRACT_TRACKING_MODULES).unwrap();
    format!(
        "{HEADER}\nexport type ModuleId = {}\n\nexport type ModuleStates = Record<ModuleId, boolean>\n\n\
         export const appModules = {definitions} as const\n\n\
         export const contractTrackingModules = {tracking} as const\n",
        ids.join(" | "),
    )
}

#[test]
fn generated_files_are_current() {
    let config = Config::new().with_large_int("number");
    let directory =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../frontend/src/generated/contracts");
    let write = std::env::var_os("HUB_CONTRACTS_WRITE").is_some();
    if write {
        std::fs::create_dir_all(&directory).unwrap();
    }
    let mut stale = Vec::new();
    for (name, content) in [
        ("types.ts", types_file(&config)),
        ("modules.ts", modules_file()),
    ] {
        let path = directory.join(name);
        if write {
            std::fs::write(&path, &content).unwrap();
        } else if std::fs::read_to_string(&path).ok().as_deref() != Some(content.as_str()) {
            stale.push(name);
        }
    }
    assert!(
        stale.is_empty(),
        "stale generated files {stale:?}; rewrite them with HUB_CONTRACTS_WRITE=1"
    );
}
