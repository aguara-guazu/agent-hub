//! Writes the TypeScript declarations React reads and fails when the committed files are stale.
//! `HUB_CONTRACTS_WRITE=1 cargo test -p hub-contracts --features ts --test typescript` rewrites them.

#![cfg(feature = "ts")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use hub_contracts::{assistants, catalog, interhub, modules, usage};
use std::path::Path;
use ts_rs::{Config, TS};

const HEADER: &str = "// Generated from the Rust crate hub-contracts. Do not edit.\n";

/// Declaration and name of each exported type, with the `@agenthub/shared` entry point it mirrors.
macro_rules! declarations {
    ($config:expr, $($module:literal: [$($rust:ty),+ $(,)?]),+ $(,)?) => {
        vec![$($((<$rust as TS>::ident($config), <$rust as TS>::decl($config), $module)),+),+]
    };
}

fn types(config: &Config) -> Vec<(String, String, &'static str)> {
    let mut all = declarations!(config,
        "": [
            catalog::LocalUnmanaged, catalog::LocalUnmanagedServer, catalog::LocalUnmanagedSkill,
            catalog::UnmanagedInventoryError, catalog::EntitySummary, catalog::ProjectSummary,
            catalog::FactSummary, catalog::EntityRef, catalog::TitledRef,
            catalog::ScheduleRestoreInfo, catalog::RestorePreviousState,
            interhub::InterhubAgentRole, interhub::InterhubMessageOrigin,
            interhub::InterhubOrphanChannel, interhub::InterhubOrphanHub,
            interhub::InterhubProjectUnlinkReason, interhub::InterhubRoster,
            interhub::InterhubRosterAgent, interhub::InterhubRosterHub,
            usage::UsageQuotaAvailability, usage::UsageQuotaSnapshot, usage::UsageQuotaState,
            usage::UsageQuotaWindow, usage::UsageQuotaWindowEvidence, usage::UsageQuotaStatusEvidence,
            usage::UsageQuotaObservation, usage::UsageQuotaSource, usage::UsageQuotaUnit,
            usage::UsageQuotaPoolScope, usage::UsageQuotaIdentityConfidence,
            usage::UsageQuotaModelScope,
        ],
        "assistants": [
            assistants::CaseRow, assistants::CaseState, assistants::Evidence,
            assistants::JiraAssigneeScope, assistants::NoticeEntry, assistants::NoticeKind,
            assistants::NoticeSettings, assistants::NotionContractSettings,
            assistants::PortfolioPolicy, assistants::Profile, assistants::Role,
            assistants::SignalKind, assistants::Watch,
        ],
    );
    all.sort_by(|left, right| left.0.cmp(&right.0));
    all
}

/// Names React imports, checked for equal shape against `@agenthub/shared`.
const COMPARED: [(&str, &str); 21] = [
    ("", "EntitySummary"),
    ("", "InterhubAgentRole"),
    ("", "InterhubMessageOrigin"),
    ("", "InterhubOrphanChannel"),
    ("", "InterhubProjectUnlinkReason"),
    ("", "InterhubRoster"),
    ("", "InterhubRosterAgent"),
    ("", "InterhubRosterHub"),
    ("", "LocalUnmanaged"),
    ("", "ScheduleRestoreInfo"),
    ("", "UsageQuotaAvailability"),
    ("", "UsageQuotaSnapshot"),
    ("", "UsageQuotaState"),
    ("", "UsageQuotaWindow"),
    ("assistants", "CaseRow"),
    ("assistants", "Evidence"),
    ("assistants", "NoticeEntry"),
    ("assistants", "PortfolioPolicy"),
    ("assistants", "Profile"),
    ("assistants", "Role"),
    ("assistants", "Watch"),
];

fn types_file(config: &Config) -> String {
    let body: Vec<String> = types(config)
        .into_iter()
        .map(|(_, declaration, _)| format!("export {declaration}\n"))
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

fn check_file() -> String {
    let imports = |module: &str| {
        let names: Vec<&str> = COMPARED
            .iter()
            .filter(|(from, _)| *from == module)
            .map(|(_, name)| *name)
            .collect();
        names.join(", ")
    };
    let mut rows: Vec<String> = COMPARED
        .iter()
        .map(|(_, name)| format!("  Expect<Same<generated.{name}, {name}>>,"))
        .collect();
    rows.push("  Expect<Same<modules.ModuleId, ModuleId>>,".to_owned());
    rows.push("  Expect<Same<modules.ModuleStates, ModuleStates>>,".to_owned());
    format!(
        r#"{HEADER}// `tsc` fails here when a generated type and its `@agenthub/shared` original differ in either direction.
import type {{ {root} }} from "@agenthub/shared"
import type {{ {assistant} }} from "@agenthub/shared/assistants"
import type {{ ModuleId, ModuleStates }} from "@agenthub/shared/modules"
import type * as modules from "./modules"
import type * as generated from "./types"

// Spells out every property and whether it may be absent, which plain assignability ignores.
type Shape<T> = T extends readonly (infer Item)[]
  ? Shape<Item>[]
  : T extends object
    ? {{ [Key in keyof T]-?: [Shape<T[Key]>, Record<never, never> extends Pick<T, Key> ? "optional" : "required"] }}
    : T
type Same<Left, Right> = [Shape<Left>] extends [Shape<Right>] ? ([Shape<Right>] extends [Shape<Left>] ? true : false) : false
type Expect<Result extends true> = Result

export type SharedContracts = [
{rows}
]
"#,
        root = imports(""),
        assistant = imports("assistants"),
        rows = rows.join("\n"),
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
        ("check.ts", check_file()),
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
