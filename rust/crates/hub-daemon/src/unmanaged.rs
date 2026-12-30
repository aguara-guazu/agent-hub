//! Inventory of what each client loads from outside the hub (`unmanaged.ts`). Read only, and only
//! names and paths: never commands, addresses, headers or variables.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use hub_contracts::catalog::{UNMANAGED_MAX_ITEMS, UNMANAGED_MAX_NAME, UNMANAGED_MAX_PATH};
use hub_js::{JsString, JsValue};

use crate::adapters::{
    Manifest, Region, RegionKind, Unreadable, config_paths, read_region, skills_roots, store_root,
};
use crate::config::System;
use crate::js::{object, text};
use crate::naming::SERVER_ALIAS;

/// The container of MCP servers of each client.
fn container(cli_kind: &str) -> Region {
    match cli_kind {
        "codex_cli" => Region::new(RegionKind::TomlTable, &["mcp_servers"], ""),
        "opencode" => Region::new(RegionKind::JsonValue, &["mcp"], ""),
        _ => Region::new(RegionKind::JsonValue, &["mcpServers"], ""),
    }
}

fn clip(value: &str, max: usize) -> JsValue {
    JsValue::String(JsString::from_units(
        value.encode_utf16().take(max).collect(),
    ))
}

/// A reason without free text, which may quote values of the file.
fn failure_reason(Unreadable(message): &Unreadable) -> String {
    for format in ["toml", "json"] {
        let marker = format!("({format}_parse_error");
        if let Some((_, rest)) = message.split_once(&marker) {
            let position = rest.split_once(')').map_or("", |(position, _)| position);
            return match position.strip_prefix(", ") {
                Some(position) => format!("{format}_parse_error: {position}"),
                None => format!("{format}_parse_error"),
            };
        }
    }
    // 1.0.x reports a failed read of a configuration as this too, whatever its cause.
    "parse_error".into()
}

fn links_into(link: &Path, root: &Path) -> bool {
    let Ok(target) = fs::read_link(link) else {
        return false;
    };
    let base = link.parent().unwrap_or(Path::new("."));
    hub_js::path::resolve(&base.join(target)).is_ok_and(|target| target.starts_with(root))
}

fn sorted_by_units(mut names: Vec<String>) -> Vec<String> {
    names.sort_by_key(|name| JsString::from(name.as_str()));
    names
}

#[derive(Default)]
struct Inventory {
    servers: Vec<JsValue>,
    skills: Vec<JsValue>,
    errors: Vec<JsValue>,
    truncated: bool,
}

impl Inventory {
    fn room(&mut self) -> bool {
        let room = self.servers.len() + self.skills.len() < UNMANAGED_MAX_ITEMS;
        self.truncated |= !room;
        room
    }

    fn fail(&mut self, path: &Path, reason: &str) {
        self.errors.push(object([
            ("path", clip(&path.to_string_lossy(), UNMANAGED_MAX_PATH)),
            ("reason", text(reason)),
        ]));
    }

    fn servers_of(&mut self, path: &Path, region: &Region) {
        let value = match read_region(path, region) {
            Ok(value) => value,
            Err(error) => return self.fail(path, &failure_reason(&error)),
        };
        let Some(JsValue::Object(entries)) = value else {
            return;
        };
        let names = entries.iter().map(|(name, _)| name.to_string_lossy());
        for name in sorted_by_units(names.collect()) {
            if name == SERVER_ALIAS {
                continue;
            }
            if !self.room() {
                break;
            }
            self.servers.push(object([
                ("name", clip(&name, UNMANAGED_MAX_NAME)),
                ("path", clip(&path.to_string_lossy(), UNMANAGED_MAX_PATH)),
            ]));
        }
    }

    fn skills_of(&mut self, root: &Path, own: &[String], store: &Path) {
        let listed = fs::read_dir(root).and_then(|entries| {
            entries
                .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
                .collect::<Result<Vec<_>, std::io::Error>>()
        });
        let names = match listed {
            Ok(names) => sorted_by_units(names),
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            Err(error) => {
                let reason = match error.kind() {
                    ErrorKind::PermissionDenied => "read_error: EACCES",
                    ErrorKind::NotADirectory => "read_error: ENOTDIR",
                    _ => "read_error",
                };
                return self.fail(root, reason);
            }
        };
        for name in names {
            if name.starts_with('.') || own.contains(&name) {
                continue;
            }
            let path: PathBuf = root.join(&name);
            let Ok(info) = fs::symlink_metadata(&path) else {
                continue;
            };
            let linked = info.file_type().is_symlink();
            // A link into the store of the daemon is of the hub even without a record.
            if (!linked && !info.is_dir()) || (linked && links_into(&path, store)) {
                continue;
            }
            if !self.room() {
                break;
            }
            self.skills.push(object([
                ("slug", clip(&name, UNMANAGED_MAX_NAME)),
                ("path", clip(&path.to_string_lossy(), UNMANAGED_MAX_PATH)),
                ("linked", JsValue::Bool(linked)),
            ]));
        }
    }
}

/// `now` is the time of the check, as ISO 8601.
pub fn read_unmanaged(system: &System<'_>, cli_kind: &str, home: &Path, now: &str) -> JsValue {
    let manifest = Manifest::load(home);
    let store = store_root(home);
    let mut inventory = Inventory::default();
    let region = container(cli_kind);
    for path in config_paths(system, cli_kind, home) {
        inventory.servers_of(&path, &region);
    }
    for root in skills_roots(system, cli_kind, home) {
        inventory.skills_of(&root, &manifest.skills_for(&root), &store);
    }
    object([
        ("checked_at", text(now)),
        ("servers", JsValue::Array(inventory.servers)),
        ("skills", JsValue::Array(inventory.skills)),
        ("errors", JsValue::Array(inventory.errors)),
        ("truncated", JsValue::Bool(inventory.truncated)),
    ])
}
