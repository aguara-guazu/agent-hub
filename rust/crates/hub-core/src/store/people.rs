use hub_contracts::core::{OrgRole, SquadRole};
use rusqlite::{Row, params_from_iter};

use super::{Fields, Result, Sql, flag, marks, maybe, text};

#[derive(Clone, Debug)]
pub struct Organization {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct User {
    pub id: String,
    pub organization_id: String,
    pub email: String,
    pub full_name: String,
    pub password_hash: String,
    pub org_role: OrgRole,
    pub is_active: bool,
}

impl User {
    pub fn is_admin(&self) -> bool {
        self.org_role != OrgRole::Member
    }
}

pub struct NewUser<'a> {
    pub organization_id: &'a str,
    pub email: &'a str,
    pub full_name: &'a str,
    pub password_hash: &'a str,
    pub org_role: OrgRole,
}

#[derive(Clone, Debug)]
pub struct Squad {
    pub id: String,
    pub organization_id: String,
    pub slug: String,
    pub name: String,
    pub client_account_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ClientAccount {
    pub id: String,
    pub organization_id: String,
    pub slug: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Membership {
    pub squad_id: String,
    pub user_id: String,
    pub role: SquadRole,
    pub valid_from: Option<String>,
    pub valid_to: Option<String>,
}

fn organization(row: &Row<'_>) -> rusqlite::Result<Organization> {
    Ok(Organization {
        id: text(row, "id")?,
        name: text(row, "name")?,
    })
}

fn user(row: &Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: text(row, "id")?,
        organization_id: text(row, "organization_id")?,
        email: text(row, "email")?,
        full_name: text(row, "full_name")?,
        password_hash: text(row, "password_hash")?,
        org_role: OrgRole::parse(&text(row, "org_role")?).unwrap_or(OrgRole::Member),
        is_active: flag(row, "is_active")?,
    })
}

fn squad(row: &Row<'_>) -> rusqlite::Result<Squad> {
    Ok(Squad {
        id: text(row, "id")?,
        organization_id: text(row, "organization_id")?,
        slug: text(row, "slug")?,
        name: text(row, "name")?,
        client_account_id: maybe(row, "client_account_id")?,
    })
}

fn client_account(row: &Row<'_>) -> rusqlite::Result<ClientAccount> {
    Ok(ClientAccount {
        id: text(row, "id")?,
        organization_id: text(row, "organization_id")?,
        slug: text(row, "slug")?,
        name: text(row, "name")?,
    })
}

fn membership(row: &Row<'_>) -> rusqlite::Result<Membership> {
    Ok(Membership {
        squad_id: text(row, "squad_id")?,
        user_id: text(row, "user_id")?,
        role: SquadRole::parse(&text(row, "role")?).unwrap_or(SquadRole::Member),
        valid_from: maybe(row, "valid_from")?,
        valid_to: maybe(row, "valid_to")?,
    })
}

impl Sql<'_> {
    pub fn organization(&self, id: &str) -> Result<Option<Organization>> {
        let query = "SELECT * FROM organizations WHERE id = ?";
        self.one(query, [id], organization)
    }

    pub fn organization_by_slug(&self, slug: &str) -> Result<Option<Organization>> {
        let query = "SELECT * FROM organizations WHERE slug = ?";
        self.one(query, [slug], organization)
    }

    pub fn insert_organization(&self, slug: &str, name: &str) -> Result<String> {
        let fields = vec![
            ("slug", slug.to_owned().into()),
            ("name", name.to_owned().into()),
        ];
        self.insert("organizations", fields)
    }

    pub fn user(&self, id: &str) -> Result<Option<User>> {
        self.one("SELECT * FROM users WHERE id = ?", [id], user)
    }

    pub fn users_by_email(&self, email: &str) -> Result<Vec<User>> {
        let query = "SELECT * FROM users WHERE email = ? ORDER BY created_at, id";
        self.all(query, [email], user)
    }

    pub fn users_of_org(&self, organization: &str) -> Result<Vec<User>> {
        let query = "SELECT * FROM users WHERE organization_id = ? ORDER BY email";
        self.all(query, [organization], user)
    }

    pub fn first_user_of_org(&self, organization: &str) -> Result<Option<User>> {
        let query = "SELECT * FROM users WHERE organization_id = ? ORDER BY created_at, id LIMIT 1";
        self.one(query, [organization], user)
    }

    pub fn has_other_owner(&self, owner: &User) -> Result<bool> {
        let query = "SELECT * FROM users WHERE organization_id = ? AND org_role = 'owner' \
                     AND is_active = 1 AND id != ? LIMIT 1";
        let other = self.one(query, [&owner.organization_id, &owner.id], user)?;
        Ok(other.is_some())
    }

    pub fn insert_user(&self, new: NewUser<'_>) -> Result<String> {
        let fields = vec![
            ("organization_id", new.organization_id.to_owned().into()),
            ("email", new.email.to_owned().into()),
            ("full_name", new.full_name.to_owned().into()),
            ("password_hash", new.password_hash.to_owned().into()),
            ("org_role", new.org_role.as_str().to_owned().into()),
            ("is_active", 1.into()),
        ];
        self.insert("users", fields)
    }

    pub fn update_user(&self, id: &str, fields: Fields) -> Result<()> {
        self.update("users", id, fields)
    }

    pub fn squad(&self, id: &str) -> Result<Option<Squad>> {
        self.one("SELECT * FROM squads WHERE id = ?", [id], squad)
    }

    pub fn squads_of_org(&self, organization: &str) -> Result<Vec<Squad>> {
        let query = "SELECT * FROM squads WHERE organization_id = ? ORDER BY slug";
        self.all(query, [organization], squad)
    }

    pub fn squad_by_slug(&self, organization: &str, slug: &str) -> Result<Option<Squad>> {
        let query = "SELECT * FROM squads WHERE organization_id = ? AND slug = ?";
        self.one(query, [organization, slug], squad)
    }

    pub fn insert_squad(
        &self,
        organization: &str,
        slug: &str,
        name: &str,
        client_account: Option<&str>,
    ) -> Result<String> {
        let fields = vec![
            ("organization_id", organization.to_owned().into()),
            ("slug", slug.to_owned().into()),
            ("name", name.to_owned().into()),
            (
                "client_account_id",
                client_account.map(str::to_owned).into(),
            ),
        ];
        self.insert("squads", fields)
    }

    pub fn memberships_of_squad(&self, squad: &str) -> Result<Vec<Membership>> {
        let query = "SELECT * FROM squad_memberships WHERE squad_id = ?";
        self.all(query, [squad], membership)
    }

    pub fn memberships_of_users(&self, users: &[&str]) -> Result<Vec<Membership>> {
        let query = format!(
            "SELECT * FROM squad_memberships WHERE user_id IN ({})",
            marks(users.len())
        );
        self.all(&query, params_from_iter(users), membership)
    }

    pub fn save_membership(&self, new: &Membership) -> Result<()> {
        let query = "SELECT id FROM squad_memberships WHERE squad_id = ? AND user_id = ?";
        let id = self.one(query, [&new.squad_id, &new.user_id], |row| text(row, "id"))?;
        let mut fields: Fields = vec![
            ("role", new.role.as_str().to_owned().into()),
            ("valid_from", new.valid_from.clone().into()),
            ("valid_to", new.valid_to.clone().into()),
        ];
        if let Some(id) = id {
            return self.update("squad_memberships", &id, fields);
        }
        fields.extend([
            ("squad_id", new.squad_id.clone().into()),
            ("user_id", new.user_id.clone().into()),
        ]);
        self.insert("squad_memberships", fields).map(drop)
    }

    pub fn delete_membership(&self, squad: &str, user: &str) -> Result<bool> {
        let query = "DELETE FROM squad_memberships WHERE squad_id = ? AND user_id = ?";
        Ok(self.run(query, [squad, user])? > 0)
    }

    pub fn client_account(&self, id: &str) -> Result<Option<ClientAccount>> {
        let query = "SELECT * FROM client_accounts WHERE id = ?";
        self.one(query, [id], client_account)
    }

    pub fn client_accounts_of_org(&self, organization: &str) -> Result<Vec<ClientAccount>> {
        let query = "SELECT * FROM client_accounts WHERE organization_id = ? ORDER BY slug";
        self.all(query, [organization], client_account)
    }

    pub fn client_account_by_slug(
        &self,
        organization: &str,
        slug: &str,
    ) -> Result<Option<ClientAccount>> {
        let query = "SELECT * FROM client_accounts WHERE organization_id = ? AND slug = ?";
        self.one(query, [organization, slug], client_account)
    }

    pub fn insert_client_account(
        &self,
        organization: &str,
        slug: &str,
        name: &str,
    ) -> Result<String> {
        let fields = vec![
            ("organization_id", organization.to_owned().into()),
            ("slug", slug.to_owned().into()),
            ("name", name.to_owned().into()),
        ];
        self.insert("client_accounts", fields)
    }
}
