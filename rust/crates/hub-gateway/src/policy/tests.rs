//! Cases of `policy.test.ts`.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

const AGENT: &str = "agent-1";

fn snapshot(hash: &str, tool_on: bool, tool_denied: bool) -> Value {
    let tools = if tool_on && !tool_denied {
        json!([{
            "id": "t1", "name": "restart_service", "exposed_name": "ops_restart_service",
            "title": "Restart", "description": "destructiva",
            "input_schema": {"type": "object", "properties": {}}, "definition_hash": "h",
        }])
    } else {
        json!([])
    };
    let denied = if tool_denied {
        json!([{
            "resource_type": "mcp_tool", "resource_id": "t1", "slug": "ops",
            "exposed": "ops_restart_service", "source": "client", "detail": "herramienta peligrosa",
        }])
    } else {
        json!([])
    };
    json!({
        "agent_instance_id": AGENT, "cli_kind": "claude_code", "snapshot_hash": hash,
        "generated_at": "2026-01-01T00:00:00Z", "user_email": "dev@craftech.io",
        "servers": [{
            "id": "s1", "slug": "ops", "display_name": "Ops", "transport": "stdio",
            "command": "node", "args": ["ops.js"], "env": {}, "cwd": "", "url": "",
            "headers": {}, "secret_refs": {}, "tools": tools,
        }],
        "skills": [], "denied": denied,
    })
}

fn view(payload: &Value) -> SnapshotView {
    SnapshotView::from_snapshot(payload).unwrap()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("hub-gateway-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn replace(&self, payload: &str) -> PathBuf {
        let path = self.0.join("snapshot.json");
        let staged = self.0.join("snapshot.json.tmp");
        std::fs::write(&staged, payload).unwrap();
        std::fs::rename(staged, &path).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn indexes_tools_by_exposed_name() {
    let view = view(&snapshot("h1", true, false));
    assert_eq!(view.tools.len(), 1);
    assert_eq!(
        view.tool("ops_restart_service").unwrap().tool_name,
        "restart_service"
    );
    assert_eq!(view.spec_for("ops").unwrap().command, "node");
}

#[test]
fn an_empty_view_exposes_nothing() {
    assert!(SnapshotView::empty(AGENT).tools.is_empty());
}

#[test]
fn explains_a_denied_tool() {
    let message = view(&snapshot("h1", true, true)).explain("ops_restart_service", "");
    assert!(message.contains("turned off"));
    assert!(message.contains("herramienta peligrosa"));
}

#[test]
fn notifies_only_when_the_hash_changes() {
    let store = PolicyStore::new(AGENT);
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    store.subscribe(Box::new(move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
    }));
    let apply = |hash| store.replace(view(&snapshot(hash, true, false))).unwrap();
    assert!(apply("h1"));
    assert!(!apply("h1"));
    assert!(apply("h2"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn follows_atomic_replacements_of_a_later_file() {
    let scratch = Scratch::new("watch");
    let store = PolicyStore::on_disk(AGENT, scratch.0.join("snapshot.json"));
    assert_eq!(store.current().snapshot_hash, "");
    for (index, on) in [true, false, true, false].into_iter().enumerate() {
        let hash = format!("atomic-{index}");
        scratch.replace(&snapshot(&hash, on, false).to_string());
        assert!(store.reload());
        assert_eq!(store.current().snapshot_hash, hash);
        assert_eq!(store.current().tool("ops_restart_service").is_some(), on);
    }
}

#[test]
fn a_corrupt_file_keeps_the_last_valid_snapshot() {
    let scratch = Scratch::new("degraded");
    let path = scratch.replace(&snapshot("h1", true, false).to_string());
    let store = PolicyStore::on_disk(AGENT, path);
    assert!(store.current().tool("ops_restart_service").is_some());
    scratch.replace(&snapshot("h2", false, false).to_string());
    assert!(store.reload());
    assert!(store.current().tool("ops_restart_service").is_none());
    scratch.replace("no-es-json");
    assert!(!store.reload());
    assert_eq!(store.current().snapshot_hash, "h2");
}

#[test]
fn ignores_the_snapshot_of_another_agent() {
    let scratch = Scratch::new("foreign");
    let mut payload = snapshot("h1", true, false);
    payload["agent_instance_id"] = json!("otro-agente");
    let path = scratch.replace(&payload.to_string());
    assert_eq!(
        PolicyStore::on_disk(AGENT, path).current().snapshot_hash,
        ""
    );
}
