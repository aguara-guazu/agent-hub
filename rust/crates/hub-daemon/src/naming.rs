//! Names exposed to the clients (`naming.ts`). The limit of 64 characters counts the prefix each
//! client adds, and the alias has no underscore because Gemini splits on the first one.

/// The single alias under which the hub is registered in every client.
pub const SERVER_ALIAS: &str = "hub";

/// The prefix a client adds to the name of a tool.
pub fn client_prefix(cli_kind: &str) -> &'static str {
    match cli_kind {
        "claude_code" => "mcp__hub__",
        "antigravity" => "mcp_hub_",
        "kiro" => "hub___",
        "opencode" => "hub_",
        _ => "hub__",
    }
}

pub fn final_name_for(cli_kind: &str, exposed_name: &str) -> String {
    format!("{}{exposed_name}", client_prefix(cli_kind))
}
