//! The skills of the catalog.

use std::path::Path;

use hub_contracts::catalog::SKILL_ZIP_MAX_BYTES;
use hub_contracts::core::{SKILL_FILENAME, SkillSource, render_skill_md};
use hub_contracts::memory::trimmed;
use hub_js::JsValue;
use hub_memory::data::{Data, js};
use hub_memory::error::Result;
use hub_memory::{Body, Request, Response};

use super::{Endpoint, Handler, as_user, done, id, ok, quick};
use crate::events::Scope;
use crate::hub::Hub;
use crate::input::{body, catalog_slug, invalid, only, optional, refuse, required, restorable};
use crate::store::{NewSkill, Skill, Sql, User};
use crate::{hashing, views, zip};

pub const ENDPOINTS: &[Endpoint] = &[
    quick("GET", "/api/catalog/skills", skills),
    quick("POST", "/api/catalog/skills", add),
    Endpoint {
        method: "POST",
        path: "/api/catalog/skills/import",
        body_limit: Some(SKILL_ZIP_MAX_BYTES),
        handler: Handler::Archive(import),
    },
    quick("PATCH", "/api/catalog/skills/:id", change),
    quick("DELETE", "/api/catalog/skills/:id", remove),
    quick("GET", "/api/catalog/skills/:id/zip", export),
    quick("POST", "/api/catalog/skills/:id/restore", restore),
];

fn skills(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let agents = sql.agents_of_user(&user.id)?;
        let skills = sql.skills_of_user(&user.id)?;
        let shown = skills.iter().map(|skill| views::skill(skill, &agents));
        ok(views::list(shown))
    })
}

fn find(sql: &Sql<'_>, user: &User, id: &str) -> Result<Skill> {
    match sql.skill(id)?.filter(|skill| skill.user_id == user.id) {
        Some(skill) => Ok(skill),
        None => refuse(404, "la skill no existe"),
    }
}

fn view(sql: &Sql<'_>, user: &User, id: &str) -> Result<JsValue> {
    let skill = find(sql, user, id)?;
    Ok(views::skill(&skill, &sql.agents_of_user(&user.id)?))
}

/// One of the library of the computer is changed there. The hub only says who sees it.
fn of_the_hub(skill: &Skill, verb: &str) -> Result<()> {
    if skill.source != SkillSource::External {
        return Ok(());
    }
    let (slug, path) = (&skill.slug, &skill.source_path);
    let message = format!(
        "la skill {slug} viene de la biblioteca de skills ({path}); {verb} con npx skills, no \
         desde el hub"
    );
    refuse(409, message)
}

fn insert(sql: &Sql<'_>, user: &User, skill: NewSkill<'_>) -> Result<String> {
    let slug = skill.slug;
    if sql.skill_by_slug(&user.id, slug)?.is_some() {
        return refuse(409, format!("ya tenes una skill con el slug {slug}"));
    }
    let hash = hashing::skill(skill.display_name, skill.description, skill.body);
    let id = sql.insert_skill(NewSkill {
        user_id: &user.id,
        content_hash: &hash,
        ..skill
    })?;
    sql.policy_changed(Scope::User, &user.id)?;
    Ok(id)
}

fn add(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let data = body(request)?;
        only(&data, &["slug", "display_name", "description", "body"])?;
        let slug = required(&data, "slug")?;
        catalog_slug(&slug)?;
        let new = NewSkill {
            slug: &slug,
            display_name: &required(&data, "display_name")?,
            description: &optional(&data, "description")?,
            body: &optional(&data, "body")?,
            ..NewSkill::default()
        };
        let id = insert(sql, &user, new)?;
        Ok(Response::json(201, view(sql, &user, &id)?))
    })
}

fn import(hub: &Hub, request: &Request, archive: &[u8]) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let query = Data::new(Some(&request.query));
        only(&query, &["slug", "display_name"])?;
        if archive.is_empty() {
            return invalid("el cuerpo debe ser un archivo ZIP");
        }
        let draft = zip::draft(archive)?;
        let or = |value: &str, other: &str| if value.is_empty() { other } else { value }.to_owned();
        let slug = or(&optional(&query, "slug")?, &draft.name);
        catalog_slug(&slug)?;
        let name = optional(&query, "display_name")?;
        let new = NewSkill {
            slug: &slug,
            display_name: &or(trimmed(&name), &draft.display_name),
            description: &draft.description,
            body: &draft.body,
            ..NewSkill::default()
        };
        let id = insert(sql, &user, new)?;
        let mut shown = Data::new(Some(&view(sql, &user, &id)?));
        let ignored = views::list(draft.ignored.into_iter().map(js));
        shown.put("ignored_files".into(), ignored);
        Ok(Response::json(201, shown.into_value()))
    })
}

fn export(hub: &Hub, request: &Request) -> Result<Response> {
    let skill = hub.store.work(|sql| {
        let user = crate::session::user(sql, &hub.signer, request)?;
        find(sql, &user, id(request))
    })?;
    let slug = &skill.slug;
    let files = match skill.source {
        SkillSource::External => match zip::collect(Path::new(&skill.source_path))? {
            Some(files) => files,
            None => {
                let path = &skill.source_path;
                return refuse(409, format!("la carpeta de la skill ya no está en {path}"));
            }
        },
        SkillSource::Hub => {
            let (name, description) = (&skill.display_name, &skill.description);
            let text = render_skill_md(slug, name, description, &skill.body);
            vec![(SKILL_FILENAME.to_owned(), text.into_bytes())]
        }
    };
    let inside = files
        .into_iter()
        .map(|(name, data)| (format!("{slug}/{name}"), data));
    let archive = zip::build(&inside.collect::<Vec<_>>())?;
    let response = Response {
        status: 200,
        headers: Vec::new(),
        body: Body::Bytes(archive),
    };
    Ok(response.header("content-type", "application/zip").header(
        "content-disposition",
        format!("attachment; filename=\"{slug}.zip\""),
    ))
}

fn change(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let skill = find(sql, &user, id(request))?;
        of_the_hub(&skill, "se edita")?;
        let data = body(request)?;
        only(&data, &["display_name", "description", "body"])?;
        let given = |name: &str| data.get(name).is_some();
        let display_name = match given("display_name") {
            true => required(&data, "display_name")?,
            false => skill.display_name,
        };
        let description = match given("description") {
            true => optional(&data, "description")?,
            false => skill.description,
        };
        let text = match given("body") {
            true => optional(&data, "body")?,
            false => skill.body,
        };
        let hash = hashing::skill(&display_name, &description, &text);
        let mut fields = vec![
            ("display_name", display_name.into()),
            ("description", description.into()),
            ("body", text.into()),
        ];
        if hash != skill.content_hash {
            fields.push(("version", (skill.version + 1).into()));
            fields.push(("content_hash", hash.into()));
        }
        sql.update_skill(&skill.id, fields)?;
        sql.policy_changed(Scope::User, &user.id)?;
        ok(view(sql, &user, &skill.id)?)
    })
}

fn remove(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let skill = find(sql, &user, id(request))?;
        of_the_hub(&skill, "se quita")?;
        sql.delete_skill(&skill.id)?;
        sql.policy_changed(Scope::User, &user.id)?;
        done()
    })
}

fn restore(hub: &Hub, request: &Request) -> Result<Response> {
    as_user(hub, request, |sql, user| {
        let id = id(request);
        let deleted = sql.deleted_skill(id)?.filter(|skill| {
            let at = skill.deleted_at.as_deref();
            skill.user_id == user.id && at.is_some_and(restorable)
        });
        let Some(deleted) = deleted else {
            if sql.skill(id)?.is_some_and(|skill| skill.user_id == user.id) {
                return refuse(409, "la skill no está eliminada");
            }
            let message = "la skill no existe o ya venció el plazo para restaurarla";
            return refuse(404, message);
        };
        of_the_hub(&deleted, "se restaura")?;
        let slug = &deleted.slug;
        if sql.skill_by_slug(&user.id, slug)?.is_some() {
            return refuse(409, format!("ya tenes otra skill con el slug {slug}"));
        }
        sql.restore_skill(id)?;
        sql.policy_changed(Scope::User, &user.id)?;
        ok(view(sql, &user, id)?)
    })
}
