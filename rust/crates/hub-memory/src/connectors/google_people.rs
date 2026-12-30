//! The address of who took part in a meeting, asked to the People API.

use std::collections::{HashMap, HashSet};

use hub_contracts::schema::string as text_schema;
use hub_js::JsValue;
use url::Url;

use crate::connectors::google_auth::GoogleBearer;
use crate::connectors::http::{Failed, Login};
use crate::connectors::jobs::Import;
use crate::connectors::values::{filled, items};
use crate::data::{Data, js, object, string, truthy};
use crate::module::JobFailure;

const SOURCES: [&str; 3] = [
    "READ_SOURCE_TYPE_PROFILE",
    "READ_SOURCE_TYPE_CONTACT",
    "READ_SOURCE_TYPE_OTHER_CONTACT",
];
const DENIED: &str = "Google no permitió leer algunos perfiles. Revisá People API y reconectá Google para autorizar contactos y directorio.";
const UNPUBLISHED: &str = "Google no publicó el email de algunos participantes.";

/// The addresses of a profile that are one, and the one that is of the person.
fn addresses(profile: &JsValue, attendees: &[String]) -> (Option<String>, Vec<String>) {
    let valid = text_schema().email();
    let mut candidates: Vec<String> = Vec::new();
    let mut primary: HashSet<String> = HashSet::new();
    let mut first_primary = None;
    for entry in items(profile.get("emailAddresses")) {
        let Some(value) = entry.get("value") else {
            continue;
        };
        if valid.parse(Some(&value.to_serde())).is_err() {
            continue;
        }
        let address = hub_js::lower(&string(Some(value)).unwrap_or_default()).into_owned();
        let metadata = entry.get("metadata");
        if truthy(metadata.and_then(|metadata| metadata.get("primary"))) {
            first_primary.get_or_insert_with(|| address.clone());
            primary.insert(address.clone());
        }
        if !candidates.contains(&address) {
            candidates.push(address);
        }
    }
    let attending: HashSet<String> = attendees
        .iter()
        .map(|address| hub_js::lower(address).into_owned())
        .collect();
    let mut invited = candidates
        .iter()
        .filter(|address| attending.contains(*address));
    let email = match (invited.next(), invited.next()) {
        (Some(only), None) => Some(only.clone()),
        _ if primary.len() == 1 => first_primary,
        _ if candidates.len() == 1 => candidates.first().cloned(),
        _ => None,
    };
    (email, candidates)
}

/// Profiles by resource: each one is asked once per run, also when it cannot be read.
#[derive(Default)]
pub(super) struct People {
    profiles: HashMap<String, Result<JsValue, (Option<u16>, JobFailure)>>,
}

impl Import<'_> {
    /// `person` with what Google knows of them. Only the id of Google gives an identity; an equal
    /// display name never does.
    pub(super) async fn resolve_person(
        &self,
        people: &mut People,
        person: JsValue,
        attendees: &[String],
    ) -> Result<JsValue, JobFailure> {
        let mut known = Data::new(Some(&person));
        let external = known.string("external_id").unwrap_or_default();
        let user = external.strip_prefix("users/");
        let Some(user) = user.filter(|user| !user.is_empty() && !user.contains('/')) else {
            known.set("email_status", "missing");
            return Ok(known.into_value());
        };
        let resource = format!("people/{user}");
        if !people.profiles.contains_key(&resource) {
            let mut url = Url::parse(&format!("https://people.googleapis.com/v1/{resource}"))
                .map_err(|_| hub_contracts::ContractError::internal())?;
            url.query_pairs_mut()
                .append_pair("personFields", "names,emailAddresses,metadata");
            for source in SOURCES {
                url.query_pairs_mut().append_pair("sources", source);
            }
            let bearer = GoogleBearer {
                google: self.google,
                connector: &self.connector.id,
            };
            let answer = self
                .http
                .exchange(url.as_str(), Login::Bearer(&bearer), None);
            let answer = answer.await;
            let answer = answer.map_err(|Failed { status, failure }| (status, failure));
            people.profiles.insert(resource.clone(), answer);
        }
        match people.profiles.get(&resource) {
            Some(Ok(profile)) => {
                let (email, candidates) = addresses(profile, attendees);
                let status = match (&email, candidates.is_empty()) {
                    (Some(_), _) => "verified",
                    (None, false) => "ambiguous",
                    (None, true) => "missing",
                };
                if let Some(email) = filled(email.map(js).as_ref()) {
                    known.put("email".into(), email.clone());
                }
                let candidates = candidates.into_iter().take(30).map(js).collect();
                known.put("email_candidates".into(), JsValue::Array(candidates));
                known.set("email_status", status);
                known.set("email_source", format!("google_people:{resource}"));
            }
            Some(Err((status, failure))) => {
                let limited = failure.error.as_ref().is_some_and(|error| error.transient);
                if limited || !matches!(status, Some(403 | 404)) {
                    return Err(failure.clone());
                }
                let denied = *status == Some(403);
                let warning = if denied { DENIED } else { UNPUBLISHED };
                self.run
                    .progress(object([("identity_warning", js(warning))]))
                    .await?;
                let status = if denied {
                    "permission_required"
                } else {
                    "missing"
                };
                known.set("email_status", status);
            }
            None => return Err(hub_contracts::ContractError::internal().into()),
        }
        Ok(known.into_value())
    }
}
