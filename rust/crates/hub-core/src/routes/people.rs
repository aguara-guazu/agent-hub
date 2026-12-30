//! Session, people, squads and client accounts.

use hub_contracts::core::{OrgRole, SquadRole};
use hub_contracts::memory::trimmed;
use hub_js::JsValue;
use hub_memory::data::{js, object, to_text};
use hub_memory::error::Result;
use hub_memory::{Request, Response};

use super::{Endpoint, as_admin, as_user, done, id, ok, quick};
use crate::events::Scope;
use crate::hub::Hub;
use crate::input::{body, email, flag, invalid, maybe, only, optional, refuse, required, slug};
use crate::store::{Membership, NewUser, Sql, User};
use crate::{password, session, views};

pub const ENDPOINTS: &[Endpoint] = &[
    quick("POST", "/api/auth/login", login),
    quick("POST", "/api/auth/desktop-session", desktop_session),
    quick("GET", "/api/auth/me", me),
    quick("GET", "/api/auth/providers", providers),
    quick("GET", "/api/identity/users", users),
    quick("POST", "/api/identity/users", add_user),
    quick("PATCH", "/api/identity/users/:id", change_user),
    quick("GET", "/api/identity/squads", squads),
    quick("POST", "/api/identity/squads", add_squad),
    quick("POST", "/api/identity/squads/:id/members", add_member),
    quick(
        "DELETE",
        "/api/identity/squads/:id/members/:userId",
        remove_member,
    ),
    quick("GET", "/api/identity/client-accounts", client_accounts),
    quick("POST", "/api/identity/client-accounts", add_client_account),
];

pub(super) fn opened(hub: &Hub, sql: &Sql<'_>, user: &User) -> Result<Response> {
    ok(object([
        ("access_token", js(hub.signer.sign(&user.id)?)),
        ("token_type", js("bearer")),
        ("user", views::user(sql, user)?),
    ]))
}

fn login(hub: &Hub, request: &Request) -> Result<Response> {
    let body = body(request)?;
    let email = hub_js::lower(trimmed(&optional(&body, "email")?)).into_owned();
    let password = optional(&body, "password")?;
    // Checked without holding the database: it takes long on purpose.
    let candidates = hub.store.work(|sql| sql.users_by_email(&email))?;
    let matched = candidates
        .into_iter()
        .find(|user| password::matches(&password, &user.password_hash) && user.is_active);
    match matched {
        Some(user) => hub.store.work(|sql| opened(hub, sql, &user)),
        None => refuse(401, "email o contrasena invalidos"),
    }
}

/// The app that started this hub enters without asking the person for anything.
fn desktop_session(hub: &Hub, request: &Request) -> Result<Response> {
    let Some(expected) = &hub.config.bootstrap_token else {
        return refuse(404, "ruta inexistente");
    };
    if !session::same_secret(session::bearer(request)?, expected.expose()) {
        return refuse(401, "bootstrap de escritorio invalido");
    }
    hub.store.work(|sql| match sql.user(&hub.owner)? {
        Some(owner) => opened(hub, sql, &owner),
        None => refuse(401, "usuario inexistente o inactivo"),
    })
}

fn me(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| ok(views::user(sql, &user)?))
}

/// The hub of a single person: the account of the system is the frontier, not a password.
fn providers(_: &Hub, _: &Request) -> Result<Response> {
    ok(object([
        ("password_enabled", js(false)),
        ("oidc_enabled", js(false)),
        ("oidc_label", js("")),
        ("oidc_login_url", js("")),
    ]))
}

fn users(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let users = sql.users_of_org(&user.organization_id)?;
        ok(views::list(views::users(sql, &users)?))
    })
}

fn needs_owner(admin: &User, roles: &[OrgRole]) -> Result<()> {
    if roles.contains(&OrgRole::Owner) && admin.org_role != OrgRole::Owner {
        return refuse(403, "hace falta rol owner");
    }
    Ok(())
}

fn role(name: &str) -> Result<OrgRole> {
    match OrgRole::parse(name) {
        Some(role) => Ok(role),
        None => invalid("org_role invalido"),
    }
}

fn add_user(hub: &Hub, request: &Request) -> Result<Response> {
    as_admin(hub, request, |sql, admin| {
        let body = body(request)?;
        only(&body, &["email", "full_name", "password", "org_role"])?;
        let email = email(&required(&body, "email")?)?;
        let password = required(&body, "password")?;
        let full_name = optional(&body, "full_name")?;
        let role = role(&maybe(&body, "org_role")?.unwrap_or_else(|| "member".to_owned()))?;
        needs_owner(&admin, &[role])?;
        let others = sql.users_of_org(&admin.organization_id)?;
        if others.iter().any(|user| user.email == email) {
            return refuse(409, "ya existe un usuario con ese email");
        }
        let id = sql.insert_user(NewUser {
            organization_id: &admin.organization_id,
            email: &email,
            full_name: &full_name,
            password_hash: &password::hash(&password)?,
            org_role: role,
        })?;
        shown(sql, &id)
    })
}

fn shown(sql: &Sql<'_>, id: &str) -> Result<Response> {
    match sql.user(id)? {
        Some(user) => ok(views::user(sql, &user)?),
        None => refuse(404, "el usuario no existe"),
    }
}

fn change_user(hub: &Hub, request: &Request) -> Result<Response> {
    as_admin(hub, request, |sql, admin| {
        let body = body(request)?;
        only(&body, &["full_name", "org_role", "is_active"])?;
        let target = sql.user(id(request))?;
        let target = target.filter(|user| user.organization_id == admin.organization_id);
        let Some(target) = target else {
            return refuse(404, "el usuario no existe");
        };
        let next = body.string("org_role");
        let active = flag(&body, "is_active");
        if body.get("org_role").is_some() || body.get("is_active").is_some() {
            let next = next.as_deref().and_then(OrgRole::parse);
            needs_owner(&admin, &[target.org_role, next.unwrap_or(target.org_role)])?;
        }
        let stops = body.get("org_role").is_some() && next.as_deref() != Some("owner");
        let is_owner = target.org_role == OrgRole::Owner && target.is_active;
        if (stops || active == Some(false)) && is_owner && !sql.has_other_owner(&target)? {
            return refuse(409, "la organizacion quedaria sin ningun owner activo");
        }
        let mut fields = Vec::new();
        if let Some(name) = body.string("full_name") {
            fields.push(("full_name", name.into()));
        }
        if let Some(next) = next {
            fields.push(("org_role", role(&next)?.as_str().to_owned().into()));
        }
        if let Some(active) = active {
            fields.push(("is_active", active.into()));
        }
        sql.update_user(&target.id, fields)?;
        shown(sql, &target.id)
    })
}

fn squads(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let squads = sql.squads_of_org(&user.organization_id)?;
        let shown = squads.iter().map(|squad| views::squad(sql, squad));
        ok(JsValue::Array(shown.collect::<Result<_>>()?))
    })
}

fn add_squad(hub: &Hub, request: &Request) -> Result<Response> {
    as_admin(hub, request, |sql, admin| {
        let body = body(request)?;
        only(&body, &["slug", "name", "client_account_id"])?;
        let slug = slug(&required(&body, "slug")?)?;
        let name = required(&body, "name")?;
        let account = body.some("client_account_id").map(to_text);
        let organization = &admin.organization_id;
        if sql.squad_by_slug(organization, &slug)?.is_some() {
            return refuse(409, "ya existe un squad con ese slug");
        }
        if let Some(account) = &account {
            let found = sql.client_account(account)?;
            if found.is_none_or(|account| account.organization_id != *organization) {
                return refuse(404, "la cuenta de cliente no existe");
            }
        }
        let id = sql.insert_squad(organization, &slug, &name, account.as_deref())?;
        match sql.squad(&id)? {
            Some(squad) => ok(views::squad(sql, &squad)?),
            None => refuse(404, "el squad no existe"),
        }
    })
}

fn add_member(hub: &Hub, request: &Request) -> Result<Response> {
    as_admin(hub, request, |sql, admin| {
        let body = body(request)?;
        only(&body, &["user_id", "role", "valid_from", "valid_to"])?;
        let ours = |organization: &str| organization == admin.organization_id;
        let squad = sql.squad(id(request))?;
        let Some(squad) = squad.filter(|squad| ours(&squad.organization_id)) else {
            return refuse(404, "el squad no existe");
        };
        let member = sql.user(&required(&body, "user_id")?)?;
        let Some(member) = member.filter(|user| ours(&user.organization_id)) else {
            return refuse(404, "el usuario no existe");
        };
        let role = maybe(&body, "role")?.unwrap_or_else(|| "member".to_owned());
        let Some(role) = SquadRole::parse(&role) else {
            return invalid("role invalido");
        };
        let valid_from = body.some("valid_from").map(to_text);
        let valid_to = body.some("valid_to").map(to_text);
        let at = |text: &Option<String>| text.as_deref().and_then(hub_js::parse_date);
        if let (Some(from), Some(to)) = (at(&valid_from), at(&valid_to))
            && to < from
        {
            return invalid("valid_to no puede ser anterior a valid_from");
        }
        sql.save_membership(&Membership {
            squad_id: squad.id,
            user_id: member.id.clone(),
            role,
            valid_from,
            valid_to,
        })?;
        sql.policy_changed(Scope::User, &member.id)?;
        done()
    })
}

fn remove_member(hub: &Hub, request: &Request) -> Result<Response> {
    as_admin(hub, request, |sql, admin| {
        let user = request.param("userId").unwrap_or_default();
        let squad = sql.squad(id(request))?;
        let squad = squad.filter(|squad| squad.organization_id == admin.organization_id);
        let Some(squad) = squad else {
            return refuse(404, "el squad no existe");
        };
        if sql.delete_membership(&squad.id, user)? {
            sql.policy_changed(Scope::User, user)?;
        }
        done()
    })
}

fn client_accounts(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let accounts = sql.client_accounts_of_org(&user.organization_id)?;
        ok(views::list(accounts.iter().map(views::client_account)))
    })
}

fn add_client_account(hub: &Hub, request: &Request) -> Result<Response> {
    as_admin(hub, request, |sql, admin| {
        let body = body(request)?;
        only(&body, &["slug", "name"])?;
        let slug = slug(&required(&body, "slug")?)?;
        let name = required(&body, "name")?;
        let organization = &admin.organization_id;
        if sql.client_account_by_slug(organization, &slug)?.is_some() {
            return refuse(409, "ya existe una cuenta con ese slug");
        }
        let id = sql.insert_client_account(organization, &slug, &name)?;
        match sql.client_account(&id)? {
            Some(account) => ok(views::client_account(&account)),
            None => refuse(404, "la cuenta de cliente no existe"),
        }
    })
}
