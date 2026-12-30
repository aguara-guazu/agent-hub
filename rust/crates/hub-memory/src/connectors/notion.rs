//! Import of the pages shared with a Notion integration.

use std::collections::HashSet;

use hub_contracts::ContractError;
use hub_js::JsValue;
use url::Url;

use crate::connectors::http::{Failed, Login, encode_component, rich_text};
use crate::connectors::jobs::Import;
use crate::data::{Data, js, object, string, to_text, truthy};
use crate::module::{JobFailure, Reply};
use crate::sql::write;

const API: &str = "https://api.notion.com/v1";
const MAX_DEPTH: u32 = 100;

fn array(value: Option<&JsValue>) -> Vec<JsValue> {
    match value {
        Some(JsValue::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

/// The cursor of the page that follows, when there is one.
fn following(answer: &JsValue) -> Option<String> {
    let cursor = answer
        .get("next_cursor")
        .filter(|_| truthy(answer.get("has_more")));
    string(cursor).filter(|cursor| !cursor.is_empty())
}

/// The pages to import, in the order they were found.
#[derive(Default)]
struct Found {
    order: Vec<String>,
    known: HashSet<String>,
}

impl Found {
    fn add(&mut self, id: String) {
        if self.known.insert(id.clone()) {
            self.order.push(id);
        }
    }
}

/// The blocks of one page.
#[derive(Default)]
struct Blocks {
    fragments: Vec<JsValue>,
    originals: Vec<JsValue>,
    visited: HashSet<String>,
}

fn block_text(block: &JsValue) -> (String, Option<String>) {
    let kind = string(block.get("type")).unwrap_or_else(|| "undefined".to_owned());
    let content = block.get(&kind);
    let of = |name: &str| {
        let value = content.and_then(|content| content.get(name));
        value.filter(|value| **value != JsValue::Null)
    };
    let text = match of("cells").filter(|cells| truthy(Some(cells))) {
        Some(cells) => {
            let cells = array(Some(cells));
            let cells: Vec<String> = cells.iter().map(|cell| rich_text(Some(cell))).collect();
            cells.join(" | ")
        }
        None => rich_text(of("rich_text").or_else(|| of("caption"))),
    };
    let text = match text.is_empty() {
        false => text,
        true => {
            let other = of("title").or_else(|| of("url"));
            other
                .filter(|value| truthy(Some(value)))
                .map(to_text)
                .unwrap_or_default()
        }
    };
    (text, block.get("type").map(to_text))
}

impl Import<'_> {
    pub(super) async fn notion(&self) -> Result<(), JobFailure> {
        let Some(token) = self.credential("token") else {
            let message = "Configurá el token de la integración de Notion";
            return Err(ContractError::new(409, message).into());
        };
        let headers = [
            ("Authorization", format!("Bearer {token}")),
            ("Notion-Version", "2025-09-03".to_owned()),
        ];
        let mut found = Found::default();
        for id in array(self.connector.config.get("page_ids")) {
            found.add(to_text(&id));
        }
        if found.order.is_empty() {
            self.search(&headers, &mut found).await?;
        }
        let (mut imported, mut inaccessible) = (0u32, 0u32);
        let mut index = 0;
        while let Some(id) = found.order.get(index).cloned() {
            index += 1;
            self.run.check()?;
            match self.page(&headers, &id, &mut found).await {
                Ok(true) => imported += 1,
                Ok(false) => continue,
                Err(Failed { status, failure }) => {
                    let limited = failure.error.as_ref().is_some_and(|error| error.transient);
                    if limited || !matches!(status, Some(403 | 404)) {
                        return Err(failure);
                    }
                    self.mark_page(&id, "inaccessible").await?;
                    inaccessible += 1;
                }
            }
            let progress = object([
                ("imported", js(imported)),
                ("inaccessible", js(inaccessible)),
                ("discovered", js(found.order.len())),
            ]);
            self.run.progress(progress).await?;
        }
        if inaccessible > 0 {
            let message = format!(
                "Se importaron {imported} páginas; {inaccessible} requieren revisar acceso en Notion"
            );
            return Err(ContractError::new(409, message).into());
        }
        Ok(())
    }

    /// Every page the integration sees.
    async fn search(
        &self,
        headers: &[(&'static str, String)],
        found: &mut Found,
    ) -> Result<(), JobFailure> {
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        loop {
            let filter = object([("value", js("page")), ("property", js("object"))]);
            let mut body = Data::default();
            body.put("filter".into(), filter);
            body.set("page_size", 100);
            if let Some(cursor) = &cursor {
                body.set("start_cursor", cursor.as_str());
            }
            let url = format!("{API}/search");
            let page = self
                .http
                .json(&url, headers, Some(&body.into_value()))
                .await?;
            for item in array(page.get("results")) {
                found.add(item.get("id").map(to_text).unwrap_or_default());
            }
            cursor = following(&page);
            let Some(next) = &cursor else {
                return Ok(());
            };
            if !seen.insert(next.clone()) {
                return Err(ContractError::new(502, "Notion repitió un cursor").into());
            }
        }
    }

    async fn mark_page(&self, id: &str, status: &'static str) -> Result<(), JobFailure> {
        let (account, page) = (self.connector.id.clone(), id.to_owned());
        let query = "UPDATE sources SET status=$3 WHERE provider='notion' AND account=$1 AND \
                     external_id=$2";
        write(&self.store.context.db, move |sql| {
            sql.query(query, &[account.into(), page.into(), status.into()])?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    /// Whether the page was imported: one in the trash is only marked.
    async fn page(
        &self,
        headers: &[(&'static str, String)],
        id: &str,
        found: &mut Found,
    ) -> Result<bool, Failed> {
        let url = format!("{API}/pages/{}", encode_component(id));
        let page = self
            .http
            .exchange(&url, Login::Headers(headers), None)
            .await?;
        if truthy(page.get("in_trash")) || truthy(page.get("archived")) {
            self.mark_page(id, "deleted").await?;
            return Ok(false);
        }
        let mut blocks = Blocks::default();
        self.children(headers, id, 0, &mut blocks, found).await?;
        let properties = match page.get("properties") {
            Some(JsValue::Object(entries)) => entries.iter().map(|(_, value)| value).collect(),
            _ => Vec::new(),
        };
        let title: String = properties
            .into_iter()
            .filter(|property| string(property.get("type")).as_deref() == Some("title"))
            .map(|property| rich_text(property.get("title")))
            .collect();
        let title = match title.is_empty() {
            true => "Página de Notion".to_owned(),
            false => title,
        };
        let fragments = match blocks.fragments.is_empty() {
            true => vec![object([
                ("text", js(title.as_str())),
                ("metadata", JsValue::Object(Vec::new())),
            ])],
            false => blocks.fragments,
        };
        let mut metadata = Data::default();
        for (key, name) in [
            ("modified_at", "last_edited_time"),
            ("properties", "properties"),
            ("parent", "parent"),
        ] {
            if let Some(value) = page.get(name) {
                metadata.put(key.into(), value.clone());
            }
        }
        let original = object([
            ("page", page.clone()),
            ("blocks", JsValue::Array(blocks.originals)),
        ]);
        let account = self.connector.id.as_str();
        let mut input = Data::default();
        input.set("provider", "notion");
        input.set("account", account);
        input.set("connector_id", account);
        input.set("external_id", id);
        input.set("kind", "document");
        input.set("title", title.as_str());
        if let Some(url) = page.get("url").filter(|url| truthy(Some(url))) {
            input.put("url".into(), url.clone());
        }
        input.set("text", title.as_str());
        input.put("fragments".into(), JsValue::Array(fragments));
        input.put("project_ids".into(), self.connector.project_ids.clone());
        input.put("metadata".into(), metadata.into_value());
        input.put("original".into(), original);
        self.ingest(input.into_value())
            .await
            .map_err(JobFailure::from)?;
        Ok(true)
    }

    /// The blocks under `block`, each followed by its own.
    fn children<'a>(
        &'a self,
        headers: &'a [(&'static str, String)],
        block: &'a str,
        depth: u32,
        blocks: &'a mut Blocks,
        found: &'a mut Found,
    ) -> Reply<'a, (), Failed> {
        Box::pin(async move {
            if depth >= MAX_DEPTH || !blocks.visited.insert(block.to_owned()) {
                let message = "Jerarquía de Notion circular o demasiado profunda";
                return Err(JobFailure::from(ContractError::new(422, message)).into());
            }
            let mut cursor: Option<String> = None;
            let mut seen = HashSet::new();
            loop {
                let address = format!("{API}/blocks/{}/children", encode_component(block));
                let mut url = Url::parse(&address)
                    .map_err(|_| JobFailure::from(ContractError::internal()))?;
                url.query_pairs_mut().append_pair("page_size", "100");
                if let Some(cursor) = &cursor {
                    url.query_pairs_mut().append_pair("start_cursor", cursor);
                }
                let login = Login::Headers(headers);
                let batch = self.http.exchange(url.as_str(), login, None).await?;
                for child in array(batch.get("results")) {
                    blocks.originals.push(child.clone());
                    let (text, kind) = block_text(&child);
                    let id = child.get("id").map(to_text).unwrap_or_default();
                    if !text.is_empty() {
                        let mut metadata = Data::default();
                        if let Some(kind) = &kind {
                            metadata.set("block_type", kind.as_str());
                        }
                        metadata.set("depth", depth);
                        let mut fragment = Data::default();
                        fragment.set("text", text);
                        if let Some(id) = child.get("id") {
                            fragment.put("external_id".into(), id.clone());
                        }
                        fragment.put("metadata".into(), metadata.into_value());
                        blocks.fragments.push(fragment.into_value());
                    }
                    if kind.as_deref() == Some("child_page") {
                        found.add(id.clone());
                    }
                    if truthy(child.get("has_children")) {
                        self.children(headers, &id, depth + 1, blocks, found)
                            .await?;
                    }
                }
                cursor = following(&batch);
                let Some(next) = &cursor else {
                    return Ok(());
                };
                if !seen.insert(next.clone()) {
                    let message = "Notion repitió un cursor";
                    return Err(JobFailure::from(ContractError::new(422, message)).into());
                }
            }
        })
    }
}
