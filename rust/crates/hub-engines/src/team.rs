//! The programs and models with which a team can be made.

use std::sync::Arc;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_js::JsValue;
use hub_memory::Reply;
use hub_memory::agents::teams::Catalog;
use hub_memory::clis::Cli;
use hub_memory::data::{js, object};

use crate::failure::{label, matches, refused, said};
use crate::models::{Model, Status, now, texts, with};
use crate::programs::Programs;

/// The clients of the hub that cannot be members.
const OTHERS: [(&str, &str); 4] = [
    ("gemini_cli", "Gemini CLI"),
    ("opencode", "OpenCode"),
    ("antigravity", "Antigravity"),
    ("claude_desktop", "Claude Desktop"),
];

const DECLARED: &str = "Effort levels are adapter-declared compatibility: Kiro CLI did not report \
                        them; access unverified.";

const EXPLORES: &str = "Prefer for repetitive tooling, scoped searches and exploration with \
                        bounded goals and outputs.";
const IMPLEMENTS: &str = "Consider for routine coding; Terra or Sonnet are mid-tier preferences; \
                          start at medium effort when the catalog allows.";
const DESIGNS: &str = "Consider for coordination, reasoning and design when ambiguity or \
                       difficulty justifies more capability.";
const REVIEWS: &str = "Consider for review tasks.";

said! {
    SMALL = r"(?:^|[^a-z0-9])(?:luna|haiku)(?:$|[^a-z0-9])";
    MEDIUM = r"(?:^|[^a-z0-9])(?:terra|sonnet|sol)(?:$|[^a-z0-9])";
    LARGE = r"(?:^|[^a-z0-9])(?:astra|opus)(?:$|[^a-z0-9])";
}

pub struct TeamCatalog(pub Arc<Programs>);

/// What a family of models is good for. Nothing is said of the unknown ones.
fn hints(model: &Model) -> &'static [(&'static str, &'static str)] {
    let family = format!("{} {}", model.id, model.name);
    if matches(&SMALL, &family) {
        &[("exploration", EXPLORES)]
    } else if matches(&MEDIUM, &family) {
        &[("implementation", IMPLEMENTS)]
    } else if matches(&LARGE, &family) {
        &[("design", DESIGNS), ("review", REVIEWS)]
    } else {
        &[]
    }
}

/// Efforts that Kiro CLI does not tell, and are taken from what it documents.
fn declared(model: &Model) -> bool {
    !model.native && !model.efforts.is_empty()
}

fn described(cli: Cli, status: &Status, model: &Model) -> JsValue {
    let hints = hints(model);
    let native = model.description.as_deref().map(str::trim);
    let native = native.filter(|text| !text.is_empty()).map(str::to_owned);
    let guessed = || {
        let reasons: Vec<_> = hints.iter().map(|(_, rationale)| *rationale).collect();
        (!reasons.is_empty()).then(|| (reasons.join(" "), "heuristic"))
    };
    let description = native.map(|text| (text, "native")).or_else(guessed);
    let mut fields = vec![
        ("cli", js(cli.name())),
        ("id", js(model.id.as_str())),
        ("name", js(model.name.as_str())),
    ];
    if let Some((text, source)) = description {
        fields.push(("description", js(text)));
        fields.push(("description_source", js(source)));
    }
    fields.extend(model.told());
    let hint = |(role, rationale): &(&str, &str)| {
        object([
            ("role", js(*role)),
            ("rationale", js(*rationale)),
            ("source", js("heuristic")),
        ])
    };
    let warnings = declared(model).then(|| js(DECLARED));
    fields.extend([
        ("reasoning_efforts", texts(&model.efforts)),
        ("reasoning_efforts_source", js(model.source())),
        ("checked_at", js(status.checked_at.as_str())),
        ("source", js("native")),
        ("access", js("unverified")),
        (
            "role_hints",
            JsValue::Array(hints.iter().map(hint).collect()),
        ),
        ("warnings", JsValue::Array(warnings.into_iter().collect())),
    ]);
    with(fields)
}

fn program(cli: Cli, status: &Status) -> JsValue {
    let selectable = status.installed && !status.models.is_empty();
    let mut fields = vec![
        ("id", js(cli.name())),
        ("label", js(label(cli))),
        ("installed", js(status.installed)),
        ("catalogable", js(true)),
        ("model_selectable", js(selectable)),
        ("launchable", js(selectable)),
        ("launch_route", js("hub_fleet")),
        ("checked_at", js(status.checked_at.as_str())),
        ("source", js("native")),
    ];
    let detail = status.detail.as_deref().filter(|detail| !detail.is_empty());
    fields.extend(detail.map(|detail| ("detail", js(detail))));
    with(fields)
}

fn other((id, label): (&str, &str)) -> JsValue {
    let detail = "Not yet supported for team member discovery or launch.";
    object([
        ("id", js(id)),
        ("label", js(label)),
        ("installed", JsValue::Null),
        ("catalogable", js(false)),
        ("model_selectable", js(false)),
        ("launchable", js(false)),
        ("launch_route", js("unsupported")),
        ("checked_at", js(now())),
        ("source", js("unsupported")),
        ("detail", js(detail)),
    ])
}

impl TeamCatalog {
    async fn chosen(
        &self,
        cli: &str,
        id: &str,
        effort: Option<&str>,
    ) -> Result<JsValue, ContractError> {
        let unknown = "Ese cliente no admite miembros de equipo.";
        let cli = Cli::named(cli).ok_or_else(|| refused(422, unknown))?;
        let label = label(cli);
        let status = self.0.fleet_status(cli).await;
        let message = format!("{label} no está instalado o no se pudo verificar.");
        check(status.installed, &message, 409)?;
        let detail = status.detail.clone().filter(|_| cli == Cli::Kiro);
        let message = detail
            .filter(|detail| !detail.is_empty())
            .unwrap_or_else(|| {
                format!(
                    "{label} no devolvió un catálogo de modelos; no se puede lanzar el miembro."
                )
            });
        check(!status.models.is_empty(), &message, 409)?;
        let model = status.models.iter().find(|model| model.id == id);
        let model = model.ok_or_else(|| {
            let message = format!(
                "{label} no ofrece el modelo elegido. Actualizá el catálogo y volvé a elegirlo."
            );
            refused(409, message)
        })?;
        let effort = effort.filter(|effort| !effort.is_empty());
        if let Some(effort) = effort {
            let takes = model.efforts.iter().any(|level| level == effort);
            let message = format!("{label} no ofrece ese esfuerzo para el modelo elegido.");
            check(takes, &message, 409)?;
        }
        let mut chosen = vec![("cli", js(cli.name())), ("model", js(id))];
        chosen.extend(effort.map(|effort| ("effort", js(effort))));
        let listed = [
            ("cli", program(cli, &status)),
            ("model", described(cli, &status, model)),
        ];
        chosen.push(("capabilities", object(listed)));
        Ok(with(chosen))
    }
}

impl Catalog for TeamCatalog {
    fn view(&self) -> Reply<'_, JsValue> {
        Box::pin(async {
            let [claude, codex, kiro] = Cli::ALL.map(|cli| self.0.fleet_status(cli));
            let (claude, codex, kiro) = tokio::join!(claude, codex, kiro);
            let all = Cli::ALL.into_iter().zip([claude, codex, kiro]);
            let all: Vec<(Cli, Status)> = all.collect();
            let programs = all.iter().map(|(cli, status)| program(*cli, status));
            let programs = programs.chain(OTHERS.into_iter().map(other)).collect();
            let models = all.iter().flat_map(|(cli, status)| {
                let models = status.models.iter();
                models.map(|model| described(*cli, status, model))
            });
            Ok(object([
                ("clis", JsValue::Array(programs)),
                ("models", JsValue::Array(models.collect())),
            ]))
        })
    }

    fn validate<'a>(
        &'a self,
        cli: &'a str,
        model: &'a str,
        effort: Option<&'a str>,
    ) -> Reply<'a, JsValue> {
        Box::pin(self.chosen(cli, model, effort))
    }
}
