//! `sharing/archive.ts`: a shared project as one encrypted and signed file, and its restore.

use std::sync::LazyLock;

use hub_contracts::error::check;
use hub_contracts::schema::{Schema, array, object, one_of, record, string};
use hub_contracts::{ContractError, Secret};
use hub_js::{JsValue, KeyOrder, canonical, iso_string, parse_date};
use hub_net::{
    BoxValue, box_schema, decrypt, digest, encrypt, envelope_schema, event_schema,
    invitation_schema, public_identity_schema, random_key, recovery, seal, sign, unseal, verify,
};

use crate::data::{js, object as value};
use crate::error::{Error, Result};
use crate::sharing::policy::{
    active, field, identity_of, identity_value, items, member, role, text_of, unsigned,
};
use crate::sharing::projects::{Book, envelope_of, envelope_value, net};
use crate::sharing::publications::{apply_pending, in_transaction};
use crate::sql::{count, one};
use crate::store::Store;

/// Above this a project does not fit in one file.
const LIMIT: f64 = 115_000_000.0;
const TOO_LARGE: &str = "Este proyecto supera el límite de respaldo de 115 MB";
const UNREADABLE: &str = "No se pudo abrir el respaldo: clave incorrecta o archivo alterado";
const FORMAT: &str = "agenthub-project-encrypted-v1";

static ARCHIVE: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("format", one_of(&[FORMAT])),
        ("project", string().uuid()),
        ("created_at", string().datetime(false)),
        ("exporter", public_identity_schema()),
        ("recovery", public_identity_schema()),
        ("recipients", record(envelope_schema())),
        ("body", box_schema()),
        ("signature", string().max(200)),
    ])
    .strict()
});

static SNAPSHOT: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("invitation", invitation_schema()),
        ("events", array(event_schema()).max(100_000)),
    ])
    .strict()
});

fn require(schema: &Schema, input: &JsValue) -> Result<()> {
    let parsed = schema.parse(Some(&input.to_serde()));
    parsed.map_err(ContractError::from)?;
    Ok(())
}

/// The invitation and what the project shares, sealed for this hub and for its recovery.
pub fn export(book: &Book<'_, '_>, project_id: &str) -> Result<JsValue> {
    let found = book.member(project_id, false)?;
    let (project, who) = (found.project, found.who);
    let row = one(
        book.sql,
        "SELECT COALESCE(sum(length(document)),0) AS bytes FROM shared_events WHERE project_id=$1",
        &[project_id.into()],
    )?;
    check(count(row.as_ref(), "bytes") <= LIMIT, TOO_LARGE, 422)?;
    let rows = book.sql.query(
        "SELECT document FROM shared_events WHERE project_id=$1
      AND (payload->>'kind' IN('publication','object','observation') OR (payload->>'kind'='message' AND payload->>'to_member' IS NULL AND payload->>'expires_at'>now())) ORDER BY seq",
        &[project_id.into()],
    )?;
    let events = rows
        .iter()
        .map(|row| Ok(row.json("document")?.cloned().unwrap_or(JsValue::Null)))
        .collect::<Result<Vec<_>>>()?;
    let snapshot = value([
        ("invitation", book.invitation(project_id)?),
        ("events", JsValue::Array(events)),
    ]);
    let size = canonical(&snapshot, KeyOrder::CodeUnits).len();
    #[allow(clippy::cast_precision_loss)]
    check(size as f64 <= LIMIT, TOO_LARGE, 422)?;
    let key = random_key().map_err(net)?;
    let purpose = format!("archive:{project_id}");
    let root = identity_of(field(&project.genesis, "recovery"));
    let shared = js(key.expose());
    let mut recipients = Vec::new();
    for recipient in [who.public(), &root] {
        let envelope = seal(&shared, recipient, &purpose).map_err(net)?;
        recipients.push((recipient.id.as_str().into(), envelope_value(&envelope)));
    }
    let body = encrypt(&snapshot, &key, &purpose).map_err(net)?;
    let created = iso_string(book.now_ms).unwrap_or_default();
    let mut archive = vec![
        ("format", js(FORMAT)),
        ("project", js(project_id)),
        ("created_at", js(created)),
        ("exporter", identity_value(who.public())),
        ("recovery", field(&project.genesis, "recovery").clone()),
        ("recipients", JsValue::Object(recipients)),
        (
            "body",
            value([
                ("nonce", js(body.nonce)),
                ("ciphertext", js(body.ciphertext)),
                ("tag", js(body.tag)),
            ]),
        ),
    ];
    let entry = |(key, value): &(&str, JsValue)| ((*key).into(), value.clone());
    let unsigned = JsValue::Object(archive.iter().map(entry).collect());
    archive.push(("signature", js(sign(&unsigned, &who).map_err(net)?)));
    Ok(JsValue::Object(archive.iter().map(entry).collect()))
}

/// What a file holds, once its signature, its key and its project check out.
struct Opened {
    project: String,
    invitation: JsValue,
    events: Vec<JsValue>,
    exporter: String,
    exported_at: String,
    exported_ms: i64,
}

fn open(book: &Book<'_, '_>, archive: &JsValue, phrase: Option<&str>) -> Result<Opened> {
    require(&ARCHIVE, archive)?;
    let who = book.identity()?;
    let project = text_of(archive, "project");
    let purpose = format!("archive:{project}");
    let exporter = identity_of(field(archive, "exporter"));
    let signed = verify(
        &unsigned(archive),
        &text_of(archive, "signature"),
        &exporter,
    );
    check(signed, "Firma del respaldo inválida", 422)?;
    let root = match phrase.filter(|phrase| !phrase.is_empty()) {
        Some(phrase) => Some(recovery(Some(phrase)).map_err(net)?.1),
        None => None,
    };
    let recovery_id = text_of(field(archive, "recovery"), "id");
    if let Some(root) = &root {
        let owned = root.public().id == recovery_id;
        check(owned, "La frase no pertenece al respaldo", 403)?;
    }
    let recipient = root.as_ref().unwrap_or(&who);
    let envelope = field(archive, "recipients").get(&recipient.public().id);
    let Some(envelope) = envelope else {
        let message = "Este respaldo necesita la frase de recuperación del proyecto";
        return Err(ContractError::new(403, message).into());
    };
    let body = field(archive, "body");
    let boxed = BoxValue {
        nonce: text_of(body, "nonce"),
        ciphertext: text_of(body, "ciphertext"),
        tag: text_of(body, "tag"),
    };
    let unreadable = || Error::Store(hub_store::Error::rejected(UNREADABLE));
    let snapshot = unseal(&envelope_of(envelope), recipient, &purpose)
        .ok()
        .and_then(|key| key.as_str_units().and_then(|key| key.to_utf8()))
        .and_then(|key| decrypt(&boxed, &Secret::new(key), &purpose).ok())
        .filter(|snapshot| require(&SNAPSHOT, snapshot).is_ok())
        .ok_or_else(unreadable)?;
    let invitation = field(&snapshot, "invitation").clone();
    let genesis = field(&invitation, "genesis");
    let same = text_of(genesis, "id") == project
        && digest(field(genesis, "recovery")) == digest(field(archive, "recovery"));
    check(same, "El respaldo pertenece a otro proyecto", 422)?;
    let exported_at = text_of(archive, "created_at");
    let exported_ms = parse_date(&exported_at).unwrap_or_default();
    let last = items(&invitation, "policies").last();
    let had = last.is_some_and(|last| active(member(last, &exporter.id), exported_ms));
    check(had, "El exportador no tenía acceso vigente", 403)?;
    Ok(Opened {
        project,
        events: items(&snapshot, "events").to_vec(),
        invitation,
        exporter: exporter.id,
        exported_at,
        exported_ms,
    })
}

/// Everything in one transaction: an invalid event leaves nothing behind.
fn import(book: &Book<'_, '_>, opened: &Opened, phrase: Option<&str>) -> Result<()> {
    let phrase = phrase.filter(|phrase| !phrase.is_empty());
    let project = opened.project.as_str();
    book.import(&opened.invitation, phrase.is_some())?
        .answer()?;
    if let Some(phrase) = phrase {
        book.recover(project, phrase)?;
    }
    let current = book.get(project)?;
    let policies = items(&opened.invitation, "policies");
    let last = policies.last().cloned().unwrap_or(JsValue::Null);
    let digests = policies.iter().map(|policy| js(digest(policy)));
    // A signed file carries historical data: only the exported chain authorizes its entries.
    let authorized = value([
        ("policy_hash", js(digest(&last))),
        ("policies", JsValue::Array(digests.collect())),
        ("exported_at", js(opened.exported_at.as_str())),
    ]);
    for event in &opened.events {
        let here = text_of(event, "project") == project;
        check(here, "Aporte de otro proyecto en el respaldo", 422)?;
        let author = member(&last, &text_of(event, "author"));
        let historical = active(author, opened.exported_ms)
            && author.is_some_and(|author| role(author) != "reader");
        let proof = historical.then_some(&authorized);
        book.receive(event, &opened.exporter, proof)?;
    }
    // Checkpoints the restored history, so that the verified contributions of authors revoked
    // since can reach new members.
    if let Some(phrase) = phrase {
        book.recover(project, phrase)?;
    }
    let clean = current.conflict.as_deref().is_none_or(str::is_empty);
    check(clean, "El respaldo tiene conflictos de administración", 409)?;
    Ok(())
}

/// Restores an exported file over this hub and applies what it brought.
pub async fn restore(store: &Store, archive: JsValue, phrase: Option<String>) -> Result<JsValue> {
    let secret = phrase.clone();
    let opened = in_transaction(store, move |book| open(book, &archive, secret.as_deref())).await?;
    let recovered = phrase.as_deref().is_some_and(|phrase| !phrase.is_empty());
    let (project, events) = (opened.project.clone(), opened.events.len());
    in_transaction(store, move |book| import(book, &opened, phrase.as_deref())).await?;
    // Original files have their own lock; after a crash the event log still tells what is left.
    while apply_pending(store).await? > 0 {}
    #[allow(clippy::cast_precision_loss)]
    let events = JsValue::Number(events as f64);
    Ok(value([
        ("project_id", js(project)),
        ("restored", JsValue::Bool(true)),
        ("recovered_as_owner", JsValue::Bool(recovered)),
        ("events", events),
    ]))
}
