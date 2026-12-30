//! The quota of the programs, as the hub has observed it.

use hub_js::JsValue;
use serde_json::Value;

use super::ports::{Quota, Usability};
use crate::agents::allowance::Allowance;
use crate::data::Data;
use crate::error::Error;
use crate::module::Reply;
use crate::sql;
use crate::store::Store;

impl Usability {
    /// Reads an availability as the usage tools tell it.
    pub fn read(told: &Value) -> Self {
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
        let pools = list(&told["pools"]);
        let mut usability = Self {
            status: text(&told["status"]).unwrap_or_else(|| "unknown".into()),
            adapter: pools
                .first()
                .and_then(|pool| text(&pool["observation"]["source"]["adapter"])),
            ..Self::default()
        };
        for pool in &pools {
            usability.pool_ids.extend(text(&pool["pool_id"]));
            let bindings = list(&pool["binding_ids"]);
            usability
                .binding_ids
                .extend(bindings.iter().filter_map(text));
            let windows = list(&pool["observation"]["windows"]);
            let resets = windows
                .iter()
                .filter_map(|window| text(&window["resets_at"]));
            usability.resets.extend(resets);
        }
        usability
    }
}

pub struct ObservedQuota {
    pub store: Store,
}

impl Quota for ObservedQuota {
    fn for_program<'a>(&'a self, cli: &'a str, model: &'a str) -> Reply<'a, Usability, Error> {
        Box::pin(async move {
            let (cli, model) = (cli.to_owned(), model.to_owned());
            let now = self.store.context.clock.now_ms();
            let told = sql::write(&self.store.context.db, move |sql| {
                let allowance = Allowance { sql, now };
                let available = allowance.of_program(&cli, Some(&model))?;
                let mut told = Data::default();
                available.add_to(&mut told);
                Ok::<JsValue, Error>(told.into_value())
            })
            .await?;
            Ok(Usability::read(&told.to_serde()))
        })
    }
}
