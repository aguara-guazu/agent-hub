//! What the assistants are offered from the catalog, and what keeps them from reading Notion.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;

use hub_contracts::core::OrgRole;
use hub_contracts::modules::ModuleId;
use hub_core::assistant_reads::AssistantReadTools;
use hub_core::store::{NewAgent, NewServer, NewUser, Store};
use hub_core::upstream::Upstream;
use hub_gateway::secrets::SecretResolver;
use hub_mcp::oauth::OAuthStore;
use hub_memory::assistants::notion_reader::{NotionRead, Tool};
use hub_memory::assistants::sessions::ReadTools;
use hub_memory::{Cancel, Switches};
use serde_json::json;

const HUB: &str = "http://127.0.0.1:8765";

async fn refusal(upstream: &Upstream, tool: Tool) -> (u16, String) {
    let cancel = Cancel::never();
    let read = upstream.read(tool, &json!({ "id": "x" }), &cancel).await;
    match read {
        Err(hub_memory::Error::Refused(error)) => (error.status, error.message),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn reads_follow_the_catalog() {
    let folder = std::env::temp_dir().join(format!("hub-reads-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let store = Store::open(&folder.join("hub.db")).unwrap();
    let owner = store
        .work(|sql| {
            let organization = sql.insert_organization("o", "O")?;
            let owner = sql.insert_user(NewUser {
                organization_id: &organization,
                email: "a@localhost",
                full_name: "A",
                password_hash: "",
                org_role: OrgRole::Owner,
            })?;
            let machine = sql.insert_machine(&owner, "here", "os", "1")?;
            sql.insert_agent(NewAgent {
                machine_id: &machine,
                cli_kind: "claude_code",
                cli_version: "1",
                config_path: "",
            })?;
            let server = |slug, url: &str| {
                sql.insert_server(NewServer {
                    user_id: &owner,
                    slug,
                    fields: vec![
                        ("display_name", "S".to_owned().into()),
                        ("transport", "http".to_owned().into()),
                        ("url", url.to_owned().into()),
                    ],
                })
            };
            let atlassian = server("atlassian", "https://mcp.atlassian.com/v1/mcp")?;
            let elsewhere = server("other", "https://example.com/v1/mcp")?;
            for (id, name, exposed) in [
                (&atlassian, "getJiraIssue", "atlassian_getJiraIssue"),
                (&atlassian, "editJiraIssue", "atlassian_editJiraIssue"),
                (&elsewhere, "getJiraIssue", "other_getJiraIssue"),
            ] {
                let fields = vec![("exposed_name", exposed.to_owned().into())];
                sql.insert_tool(id, name, fields)?;
            }
            Ok::<_, hub_memory::Error>(owner)
        })
        .unwrap();

    let reads = AssistantReadTools {
        store: store.clone(),
        owner: owner.clone(),
        hostname: "here".to_owned(),
        base_url: HUB.to_owned(),
    };
    assert_eq!(reads.of("claude_code"), ["atlassian_getJiraIssue"]);
    assert!(reads.of("codex_cli").is_empty());
    let away = AssistantReadTools {
        hostname: "there".to_owned(),
        ..reads
    };
    assert!(away.of("claude_code").is_empty());

    let accounts = OAuthStore::new(folder.join("oauth"));
    let secrets = Arc::new(SecretResolver::default());
    let upstream = Upstream::new(&store, &owner, &accounts, &secrets);
    let (status, message) = refusal(&upstream, Tool::Fetch).await;
    assert_eq!(status, 409);
    assert!(
        message.starts_with("Conectá la cuenta de Notion"),
        "{message}"
    );

    let notion = {
        let owner = owner.clone();
        store.work(move |sql| {
            let notion = sql.insert_server(NewServer {
                user_id: &owner,
                slug: "notion",
                fields: vec![
                    ("display_name", "S".to_owned().into()),
                    ("transport", "http".to_owned().into()),
                    ("url", "https://example.com/mcp".to_owned().into()),
                ],
            })?;
            let fields = vec![("exposed_name", "notion_fetch".to_owned().into())];
            sql.insert_tool(&notion, "notion_fetch", fields)?;
            Ok::<_, hub_memory::Error>(notion)
        })
    };
    notion.unwrap();
    let (status, message) = refusal(&upstream, Tool::Query).await;
    assert_eq!(status, 403);
    assert_eq!(
        message,
        "Habilitá la lectura notion-query-data-sources del servidor Notion"
    );

    store
        .work(|sql| sql.set_switch(ModuleId::Mcp.definition().setting, false))
        .unwrap();
    assert!(!Switches::enabled(&store, ModuleId::Mcp));
    let (status, message) = refusal(&upstream, Tool::Fetch).await;
    assert_eq!(
        (status, message.as_str()),
        (409, "La lectura de contratos de Notion está pausada")
    );
    let reads = AssistantReadTools {
        store,
        owner,
        hostname: "here".to_owned(),
        base_url: HUB.to_owned(),
    };
    assert!(reads.of("claude_code").is_empty());
    upstream.close().await;
    // Windows keeps the files of a database that is still closing.
    let _ = std::fs::remove_dir_all(&folder);
}
