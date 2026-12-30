//! Records of the collections.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::{check, parse};
use hub_contracts::memory::{CollectionField, FIELDS, INSTANT, RECORD_INPUT, RecordInput, id};
use hub_contracts::schema::{Schema, array, string as text_schema};
use hub_js::JsValue;
use hub_store::{Param, Row, Transaction};
use serde_json::{Map, Value};

use crate::data::{Data, js, new_id, object};
use crate::error::Result;
use crate::projects::entities::{
    audit, check_evidence, check_id, distinct, require_entity, require_writable,
};
use crate::sql::{count, json, jsons, one, text};

static DATE: LazyLock<Schema> = LazyLock::new(|| text_schema().date());

/// Without `evidence_ids` a change keeps the stored evidence.
static RECORD_PATCH: LazyLock<Schema> = LazyLock::new(|| {
    RECORD_INPUT
        .clone()
        .extend(vec![("evidence_ids", array(id()).max(100).optional())])
});

fn fields_of(collection: &Data) -> Result<Vec<CollectionField>> {
    let fields = collection.get("fields").map(JsValue::to_serde);
    Ok(parse(&FIELDS, fields.as_ref())?)
}

fn check_values(
    sql: &Transaction<'_>,
    fields: &[CollectionField],
    values: &Map<String, Value>,
) -> Result<()> {
    let known = |key: &String| fields.iter().any(|field| field.key == *key);
    let message = "El registro contiene campos no definidos";
    check(values.keys().all(known), message, 422)?;
    for field in fields {
        let value = values.get(&field.key).filter(|value| !value.is_null());
        let Some(value) = value.filter(|value| value.as_str() != Some("")) else {
            check(
                !field.required,
                &format!("Falta el campo {}", field.label),
                422,
            )?;
            continue;
        };
        let (holds, form) = match field.field_type.as_str() {
            "text" => (value.is_string(), "texto"),
            "number" => (value.as_f64().is_some_and(f64::is_finite), "un número"),
            "boolean" => (value.is_boolean(), "verdadero/falso"),
            "date" => (DATE.parse(Some(value)).map(|_| true)?, ""),
            "datetime" => (INSTANT.parse(Some(value)).map(|_| true)?, ""),
            "entity" => {
                let entity: String = parse(&id(), Some(value))?;
                require_writable(sql, &entity, None)?;
                (true, "")
            }
            _ => (true, ""),
        };
        check(holds, &format!("{} requiere {form}", field.label), 422)?;
    }
    Ok(())
}

fn add_evidence(sql: &Transaction<'_>, record: &str, fragments: &[String]) -> Result<()> {
    for fragment in distinct(fragments) {
        sql.query(
            "INSERT INTO record_evidence VALUES($1,$2) ON CONFLICT DO NOTHING",
            &[record.into(), fragment.as_str().into()],
        )?;
    }
    Ok(())
}

fn returned(row: Option<Row>) -> Result<Row> {
    Ok(row.ok_or_else(|| hub_store::Error::rejected("empty_returning"))?)
}

pub fn add(
    sql: &Transaction<'_>,
    collection: &str,
    raw: Option<&Value>,
    origin: &str,
) -> Result<JsValue> {
    let input: RecordInput = parse(&RECORD_INPUT, raw)?;
    let entity = require_writable(sql, collection, Some("collection"))?;
    check_values(sql, &fields_of(&entity.data)?, &input.values)?;
    check_evidence(sql, &input.evidence_ids)?;
    let version = entity.data.some("schema_version").cloned();
    let row = one(
        sql,
        "INSERT INTO collection_records(id,collection_id,\"values\",schema_version,idempotency_key,\
         origin) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(collection_id,idempotency_key) DO UPDATE \
         SET idempotency_key=excluded.idempotency_key RETURNING *",
        &[
            new_id().into(),
            collection.into(),
            (&Data::from(&input.values)).into(),
            crate::sql::param(Some(&version.unwrap_or(JsValue::Number(1.0)))),
            input.idempotency_key.into(),
            origin.into(),
        ],
    )?;
    let row = returned(row)?;
    let id = text(&row, "id");
    add_evidence(sql, &id, &input.evidence_ids)?;
    let after = object([("record_id", js(id))]);
    audit(
        sql,
        collection,
        "record.added",
        origin,
        JsValue::Null,
        after,
    )?;
    json(&row)
}

pub fn update(
    sql: &Transaction<'_>,
    record: &str,
    raw: Option<&Value>,
    actor: &str,
) -> Result<JsValue> {
    let input = RECORD_PATCH.parse(raw)?;
    check_id(record)?;
    let query = "SELECT * FROM collection_records WHERE id=$1";
    let missing = || ContractError::new(404, "Registro inexistente");
    let row = one(sql, query, &[record.into()])?.ok_or_else(missing)?;
    let collection = text(&row, "collection_id");
    let entity = require_writable(sql, &collection, Some("collection"))?;
    let values = input.get("values").and_then(Value::as_object);
    let values = values.cloned().unwrap_or_default();
    check_values(sql, &fields_of(&entity.data)?, &values)?;
    if let Some(Value::Array(fragments)) = input.get("evidence_ids") {
        let fragments = fragments.iter().filter_map(Value::as_str);
        let fragments: Vec<String> = fragments.map(str::to_owned).collect();
        check_evidence(sql, &fragments)?;
        let query = "DELETE FROM record_evidence WHERE record_id=$1";
        sql.query(query, &[record.into()])?;
        add_evidence(sql, record, &fragments)?;
    }
    let values = Data::from(&values);
    let before = row.json("values")?.cloned().unwrap_or(JsValue::Null);
    let after = values.value().clone();
    audit(sql, &collection, "record.updated", actor, before, after)?;
    let row = one(
        sql,
        "UPDATE collection_records SET \"values\"=$2,origin='manual',updated_at=clock_timestamp() \
         WHERE id=$1 RETURNING *",
        &[record.into(), (&values).into()],
    )?;
    json(&returned(row)?)
}

pub fn list(
    sql: &Transaction<'_>,
    collection: &str,
    limit: i64,
    offset: i64,
    filter: JsValue,
) -> Result<JsValue> {
    require_entity(sql, collection, Some("collection"))?;
    let mut params = vec![Param::from(collection), Param::Json(filter)];
    let query = "SELECT count(*) AS total FROM collection_records WHERE collection_id=$1 AND \
                 jsonb_contains(\"values\",$2)";
    let total = count(one(sql, query, &params)?.as_ref(), "total");
    params.extend([
        Param::Number(limit.min(200) as f64),
        Param::Number(offset as f64),
    ]);
    let items = sql.query(
        "SELECT r.*,COALESCE((SELECT json_group_array(re.fragment_id) FROM record_evidence re \
         WHERE re.record_id=r.id),'[]') AS \"evidence_ids:json\",EXISTS(SELECT 1 FROM \
         record_evidence re JOIN fragments f ON f.id=re.fragment_id JOIN versions v ON \
         v.id=f.version_id JOIN sources s ON s.id=v.source_id WHERE re.record_id=r.id AND \
         s.current_version_id<>v.id) AS \"stale:bool\" FROM collection_records r WHERE \
         collection_id=$1 AND jsonb_contains(r.\"values\",$2) ORDER BY created_at DESC,id LIMIT $3 \
         OFFSET $4",
        &params,
    )?;
    Ok(object([
        ("items", jsons(&items)?),
        ("total", JsValue::Number(total)),
        ("limit", js(limit)),
        ("offset", js(offset)),
    ]))
}
