//! Import of the issues of a JQL, with their comments.

use std::collections::HashSet;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hub_contracts::ContractError;
use hub_contracts::memory::trimmed;
use hub_js::{JsValue, iso_string, parse_date};
use url::Url;

use crate::connectors::http::{encode_component, rich_text};
use crate::connectors::jobs::Import;
use crate::data::{Data, js, object, to_text, truthy};
use crate::module::JobFailure;
use crate::projects::tasks::jira::{mirror, normalize};

const FIELDS: [&str; 13] = [
    "summary",
    "description",
    "status",
    "issuetype",
    "priority",
    "assignee",
    "reporter",
    "updated",
    "created",
    "duedate",
    "project",
    "issuelinks",
    "labels",
];
const COVERAGE: &str = "Issues que coinciden con el JQL y todos sus comentarios accesibles";

fn given(value: Option<&JsValue>) -> Option<&JsValue> {
    value.filter(|value| **value != JsValue::Null)
}

fn array(value: Option<&JsValue>) -> Vec<JsValue> {
    match value {
        Some(JsValue::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

/// An object without the entries that are absent.
fn present<const N: usize>(entries: [(&str, Option<JsValue>); N]) -> JsValue {
    let mut data = Data::default();
    for (key, value) in entries {
        if let Some(value) = value {
            data.put(key.into(), value);
        }
    }
    data.into_value()
}

/// A value inside a template literal.
fn shown(value: Option<&JsValue>) -> String {
    value.map_or_else(|| "undefined".to_owned(), to_text)
}

fn instant(value: &JsValue) -> Result<JsValue, JobFailure> {
    let text = to_text(value);
    let instant = parse_date(&text).and_then(iso_string);
    instant.map(js).ok_or_else(|| JobFailure {
        diagnostic: Some("Invalid time value".to_owned()),
        ..JobFailure::default()
    })
}

/// The people and the fragments of the comments of an issue.
fn commented(
    comments: &[JsValue],
    fragments: &mut Vec<JsValue>,
) -> Result<Vec<JsValue>, JobFailure> {
    let mut participants = Vec::new();
    let mut known = HashSet::new();
    for comment in comments {
        let author = comment.get("author");
        let of = |name: &str| author.and_then(|author| author.get(name));
        let account = of("accountId").filter(|account| truthy(Some(account)));
        if let Some(account) = account
            && known.insert(to_text(account))
        {
            let name = given(of("displayName")).unwrap_or(account);
            let email = of("emailAddress").filter(|email| truthy(Some(email)));
            participants.push(present([
                ("external_id", Some(account.clone())),
                ("name", Some(name.clone())),
                ("email", email.cloned()),
                ("identity_verified", Some(js(true))),
            ]));
        }
        let text = rich_text(comment.get("body"));
        let text = trimmed(&text);
        if text.is_empty() {
            continue;
        }
        let created = comment.get("created").filter(|at| truthy(Some(at)));
        let updated = given(comment.get("updated")).cloned();
        let metadata = object([
            ("section", js("comment")),
            ("updated", updated.unwrap_or(JsValue::Null)),
        ]);
        fragments.push(present([
            ("text", Some(js(text))),
            ("external_id", comment.get("id").cloned()),
            ("speaker", account.cloned()),
            ("start_time", created.map(instant).transpose()?),
            ("metadata", Some(metadata)),
        ]));
    }
    Ok(participants)
}

impl Import<'_> {
    pub(super) async fn jira(&self) -> Result<(), JobFailure> {
        let (Some(email), Some(token)) = (self.credential("email"), self.credential("token"))
        else {
            return Err(ContractError::new(409, "Configurá el email y token de Jira").into());
        };
        let config = &self.connector.config;
        let address = given(config.get("site_url")).map(to_text);
        let site = Url::parse(&address.unwrap_or_default()).map_err(|error| JobFailure {
            diagnostic: Some(error.to_string()),
            ..JobFailure::default()
        })?;
        let cloud = site.scheme() == "https"
            && site
                .host_str()
                .is_some_and(|host| host.ends_with(".atlassian.net"))
            && site.username().is_empty()
            && site.password().is_none_or(str::is_empty);
        if !cloud {
            let message = "Usá la URL HTTPS de tu sitio de Jira Cloud";
            return Err(ContractError::new(422, message).into());
        }
        let origin = site.origin().ascii_serialization();
        let basic = STANDARD.encode(format!("{email}:{token}"));
        let headers = [
            ("Authorization", format!("Basic {basic}")),
            ("Accept", "application/json".to_owned()),
        ];
        let jql = given(config.get("jql")).map(to_text).unwrap_or_default();
        let jql = trimmed(&jql).to_owned();
        if jql.is_empty() {
            let message = "Configurá el JQL que delimita las tareas a importar";
            return Err(ContractError::new(409, message).into());
        }
        let (mut next, mut imported) = (None::<JsValue>, 0u32);
        let mut seen = HashSet::new();
        loop {
            self.run.check()?;
            let body = present([
                ("jql", Some(js(jql.as_str()))),
                ("maxResults", Some(js(100))),
                (
                    "fields",
                    Some(JsValue::Array(
                        FIELDS.iter().map(|field| js(*field)).collect(),
                    )),
                ),
                ("nextPageToken", next.clone()),
            ]);
            let search = format!("{origin}/rest/api/3/search/jql");
            let page = self.http.json(&search, &headers, Some(&body)).await?;
            for issue in array(page.get("issues")) {
                self.jira_issue(&origin, &headers, &issue).await?;
                imported += 1;
                let progress = object([("imported", js(imported)), ("coverage", js(COVERAGE))]);
                self.run.progress(progress).await?;
            }
            let last = truthy(page.get("isLast"));
            let cursor = given(page.get("nextPageToken")).filter(|_| !last);
            next = cursor.filter(|cursor| truthy(Some(cursor))).cloned();
            let Some(cursor) = &next else {
                return Ok(());
            };
            if !seen.insert(to_text(cursor)) {
                let message = "Jira repitió un cursor de búsqueda";
                return Err(ContractError::new(422, message).into());
            }
        }
    }

    async fn jira_issue(
        &self,
        origin: &str,
        headers: &[(&'static str, String)],
        issue: &JsValue,
    ) -> Result<(), JobFailure> {
        let empty = JsValue::Object(Vec::new());
        let fields = given(issue.get("fields")).unwrap_or(&empty);
        let id = encode_component(&shown(issue.get("id")));
        let mut comments: Vec<JsValue> = Vec::new();
        let (mut start, mut total) = (0usize, 1.0f64);
        while (start as f64) < total {
            let url =
                format!("{origin}/rest/api/3/issue/{id}/comment?startAt={start}&maxResults=100");
            let batch = self.http.json(&url, headers, None).await?;
            let page = array(batch.get("comments"));
            let received = page.len();
            comments.extend(page);
            total = match given(batch.get("total")) {
                Some(JsValue::Number(total)) => *total,
                _ => comments.len() as f64,
            };
            if received == 0 && (start as f64) < total {
                let message = "Jira devolvió una página de comentarios incompleta";
                return Err(ContractError::new(422, message).into());
            }
            start += received;
        }
        let (key, summary) = (issue.get("key"), fields.get("summary"));
        let title = format!("{}: {}", shown(key), shown(summary));
        let text = format!("{title}\n{}", rich_text(fields.get("description")));
        let mut fragments = vec![object([
            ("text", js(trimmed(&text))),
            ("metadata", object([("section", js("description"))])),
        ])];
        let participants = commented(&comments, &mut fragments)?;
        let updated = fields.get("updated").filter(|at| truthy(Some(at)));
        let or_null = |name: &str| given(fields.get(name)).cloned().unwrap_or(JsValue::Null);
        let or_empty = |name: &str| {
            let value = given(fields.get(name)).cloned();
            Some(value.unwrap_or(JsValue::Array(Vec::new())))
        };
        let status = fields.get("status").and_then(|status| status.get("name"));
        let metadata = present([
            ("key", key.cloned()),
            (
                "status",
                Some(given(status).cloned().unwrap_or(JsValue::Null)),
            ),
            ("assignee", Some(or_null("assignee"))),
            ("due_date", Some(or_null("duedate"))),
            ("jira_project", Some(or_null("project"))),
            ("issue_links", or_empty("issuelinks")),
            ("labels", or_empty("labels")),
        ]);
        let browse = format!("{origin}/browse/{}", encode_component(&shown(key)));
        let account = self.connector.id.as_str();
        let input = present([
            ("provider", Some(js("jira"))),
            ("account", Some(js(account))),
            ("connector_id", Some(js(account))),
            ("external_id", issue.get("id").cloned()),
            ("kind", Some(js("issue"))),
            ("title", Some(js(title))),
            ("url", Some(js(browse))),
            ("occurred_at", updated.map(instant).transpose()?),
            ("fragments", Some(JsValue::Array(fragments))),
            ("participants", Some(JsValue::Array(participants))),
            ("project_ids", Some(self.connector.project_ids.clone())),
            ("metadata", Some(metadata)),
            (
                "original",
                Some(object([
                    ("issue", issue.clone()),
                    ("comments", JsValue::Array(comments)),
                ])),
            ),
        ]);
        self.ingest(input).await?;
        if let Some(task) = normalize(issue, Some(origin)) {
            self.store
                .change(move |sql| mirror(sql, vec![task], "connector:jira", None).map(drop))
                .await?;
        }
        Ok(())
    }
}
