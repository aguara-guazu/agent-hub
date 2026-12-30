//! Translation of a snapshot into the native files of each client (`adapters/` of 1.0.x). The
//! files are of the person: only the region of the hub is touched, and what cannot be kept safe is
//! left as it is and reported.

mod account_skills;
mod apply;
mod base;
mod cleanup;
mod clients;
mod document;
mod files;
mod hooks;
mod manifest;
mod plan;
mod region;
mod skills;
mod toml;

pub(crate) use clients::same_path;

pub use account_skills::{account_cache_stamp, read_account_skills};
pub use apply::{Applied, apply_changes, detect_drift, sweep_stale_temporaries};
pub use base::{CLI_KINDS, Detection, Endpoint, denied_tool_names};
pub use cleanup::{belongs_to, cleanup};
pub use clients::{
    config_path, config_paths, desktop_data_dirs, detect, plan, read_drift, server_entry,
    skills_roots,
};
pub use document::Document;
pub use files::hub_dir;
pub use hooks::{hook_command, plan_memory_hooks, plan_usage_statusline};
pub use manifest::{Manifest, manifest_path};
pub use plan::{Action, DriftItem, Edit, FileChange, Plan, Planner};
pub use region::{Region, RegionKind, Unreadable, digest, read_region, region_digest};
pub use skills::{plan_skills, skills_root, store_file, store_root};
