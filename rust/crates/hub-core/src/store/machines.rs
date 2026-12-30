use std::sync::LazyLock;

use hub_contracts::run_profiles::RunProfileKind;
use hub_js::JsValue;
use rusqlite::Row;

use super::{Fields, Result, Sql, User, flag, json, maybe, text};

#[derive(Clone, Debug)]
pub struct Machine {
    pub id: String,
    pub user_id: String,
    pub hostname: String,
    pub os: String,
    pub daemon_version: String,
    pub last_seen_at: Option<String>,
    pub last_snapshot_hash: Option<String>,
}

/// A client of a machine. The run profiles of the scheduler are kept here too, but no list shows
/// them.
#[derive(Clone, Debug)]
pub struct Agent {
    pub id: String,
    pub machine_id: String,
    pub cli_kind: String,
    pub cli_version: String,
    pub config_path: String,
    pub enabled: bool,
    pub last_connected_at: Option<String>,
    pub last_listed_hash: Option<String>,
    pub drift_detected: bool,
    pub drift_detail: String,
    /// What the daemon read of the skills of the account; `None` until it reports.
    pub account_skills: Option<JsValue>,
    /// What the client loads outside the hub; `None` until the daemon reports it.
    pub unmanaged: Option<JsValue>,
}

pub struct NewAgent<'a> {
    pub machine_id: &'a str,
    pub cli_kind: &'a str,
    pub cli_version: &'a str,
    pub config_path: &'a str,
}

/// Credential of a daemon. Only its hash is stored.
#[derive(Clone, Debug)]
pub struct Token {
    pub id: String,
    pub user_id: String,
    pub machine_id: Option<String>,
    pub agent_instance_id: Option<String>,
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
}

fn machine(row: &Row<'_>) -> rusqlite::Result<Machine> {
    Ok(Machine {
        id: text(row, "id")?,
        user_id: text(row, "user_id")?,
        hostname: text(row, "hostname")?,
        os: text(row, "os")?,
        daemon_version: text(row, "daemon_version")?,
        last_seen_at: maybe(row, "last_seen_at")?,
        last_snapshot_hash: maybe(row, "last_snapshot_hash")?,
    })
}

fn agent(row: &Row<'_>) -> rusqlite::Result<Agent> {
    Ok(Agent {
        id: text(row, "id")?,
        machine_id: text(row, "machine_id")?,
        cli_kind: text(row, "cli_kind")?,
        cli_version: text(row, "cli_version")?,
        config_path: text(row, "config_path")?,
        enabled: flag(row, "enabled")?,
        last_connected_at: maybe(row, "last_connected_at")?,
        last_listed_hash: maybe(row, "last_listed_hash")?,
        drift_detected: flag(row, "drift_detected")?,
        drift_detail: text(row, "drift_detail")?,
        account_skills: json(row, "account_skills")?,
        unmanaged: json(row, "unmanaged")?,
    })
}

fn token(row: &Row<'_>) -> rusqlite::Result<Token> {
    Ok(Token {
        id: text(row, "id")?,
        user_id: text(row, "user_id")?,
        machine_id: maybe(row, "machine_id")?,
        agent_instance_id: maybe(row, "agent_instance_id")?,
        expires_at: maybe(row, "expires_at")?,
        revoked_at: maybe(row, "revoked_at")?,
    })
}

static NOT_A_PROFILE: LazyLock<String> = LazyLock::new(|| {
    let kinds = RunProfileKind::ALL.iter();
    let kinds: Vec<String> = kinds.map(|kind| format!("'{}'", kind.as_str())).collect();
    format!("cli_kind NOT IN ({})", kinds.join(", "))
});

impl Sql<'_> {
    pub fn machine(&self, id: &str) -> Result<Option<Machine>> {
        self.one("SELECT * FROM machines WHERE id = ?", [id], machine)
    }

    pub fn machine_by_hostname(&self, user: &str, hostname: &str) -> Result<Option<Machine>> {
        let query = "SELECT * FROM machines WHERE user_id = ? AND hostname = ?";
        self.one(query, [user, hostname], machine)
    }

    pub fn machines_of_user(&self, user: &str) -> Result<Vec<Machine>> {
        let query = "SELECT * FROM machines WHERE user_id = ? ORDER BY hostname";
        self.all(query, [user], machine)
    }

    pub fn machines_of_org(&self, organization: &str) -> Result<Vec<(Machine, User)>> {
        let query = "SELECT m.* FROM machines m JOIN users u ON u.id = m.user_id \
                     WHERE u.organization_id = ? ORDER BY u.email, m.hostname";
        let mut found = Vec::new();
        for machine in self.all(query, [organization], machine)? {
            if let Some(owner) = self.user(&machine.user_id)? {
                found.push((machine, owner));
            }
        }
        Ok(found)
    }

    pub fn insert_machine(
        &self,
        user: &str,
        hostname: &str,
        os: &str,
        daemon_version: &str,
    ) -> Result<String> {
        let fields = vec![
            ("user_id", user.to_owned().into()),
            ("hostname", hostname.to_owned().into()),
            ("os", os.to_owned().into()),
            ("daemon_version", daemon_version.to_owned().into()),
        ];
        self.insert("machines", fields)
    }

    pub fn update_machine(&self, id: &str, fields: Fields) -> Result<()> {
        self.update("machines", id, fields)
    }

    pub fn delete_machine(&self, id: &str) -> Result<()> {
        self.run("DELETE FROM machines WHERE id = ?", [id])?;
        Ok(())
    }

    pub fn agent(&self, id: &str) -> Result<Option<Agent>> {
        self.one("SELECT * FROM agent_instances WHERE id = ?", [id], agent)
    }

    pub fn agents_of_machine(&self, machine: &str) -> Result<Vec<Agent>> {
        let query = format!(
            "SELECT * FROM agent_instances WHERE machine_id = ? AND {} ORDER BY cli_kind",
            *NOT_A_PROFILE
        );
        self.all(&query, [machine], agent)
    }

    pub fn agents_of_user(&self, user: &str) -> Result<Vec<(Agent, Machine)>> {
        let query = format!(
            "SELECT a.* FROM agent_instances a JOIN machines m ON m.id = a.machine_id \
             WHERE m.user_id = ? AND a.{}",
            *NOT_A_PROFILE
        );
        let mut found = Vec::new();
        for agent in self.all(&query, [user], agent)? {
            if let Some(machine) = self.machine(&agent.machine_id)? {
                found.push((agent, machine));
            }
        }
        Ok(found)
    }

    pub fn agent_ids_of_user(&self, user: &str) -> Result<Vec<String>> {
        let agents = self.agents_of_user(user)?.into_iter();
        Ok(agents.map(|(agent, _)| agent.id).collect())
    }

    /// The identity of a run profile, once it was registered.
    pub fn run_profile_agent(&self, user: &str, kind: RunProfileKind) -> Result<Option<Agent>> {
        let query = "SELECT a.* FROM agent_instances a JOIN machines m ON m.id = a.machine_id \
                     WHERE m.user_id = ? AND a.cli_kind = ? ORDER BY a.created_at LIMIT 1";
        self.one(query, [user, kind.as_str()], agent)
    }

    pub fn insert_agent(&self, new: NewAgent<'_>) -> Result<String> {
        let fields = vec![
            ("machine_id", new.machine_id.to_owned().into()),
            ("cli_kind", new.cli_kind.to_owned().into()),
            ("cli_version", new.cli_version.to_owned().into()),
            ("config_path", new.config_path.to_owned().into()),
        ];
        self.insert("agent_instances", fields)
    }

    pub fn update_agent(&self, id: &str, fields: Fields) -> Result<()> {
        self.update("agent_instances", id, fields)
    }

    pub fn token_by_hash(&self, hash: &str) -> Result<Option<Token>> {
        let query = "SELECT * FROM api_tokens WHERE token_hash = ?";
        self.one(query, [hash], token)
    }

    pub fn insert_token(&self, machine: &Machine, name: &str, hash: &str) -> Result<()> {
        let fields = vec![
            ("user_id", machine.user_id.clone().into()),
            ("machine_id", machine.id.clone().into()),
            ("name", name.to_owned().into()),
            ("token_hash", hash.to_owned().into()),
        ];
        self.insert("api_tokens", fields).map(drop)
    }

    pub fn touch_token(&self, id: &str, at: &str) -> Result<()> {
        self.update(
            "api_tokens",
            id,
            vec![("last_used_at", at.to_owned().into())],
        )
    }

    pub fn revoke_tokens_of_machine(&self, machine: &str, at: &str) -> Result<usize> {
        let query = "UPDATE api_tokens SET revoked_at = ?, updated_at = ? \
                     WHERE machine_id = ? AND revoked_at IS NULL";
        self.run(query, [at, at, machine])
    }
}
