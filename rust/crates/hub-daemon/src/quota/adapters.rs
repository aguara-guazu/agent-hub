//! The native quota answers of each client as `UsageQuotaObservation` values
//! (`usage-quota-adapters.ts`). `now` is in milliseconds.

use hub_js::{JsValue, iso_string, parse_date};
use sha2::{Digest, Sha256};

use crate::js::{number, object, set, text};

const CODEX_REFERENCE: &str = "https://learn.chatgpt.com/docs/app-server";
const STATUSLINE_REFERENCE: &str = "https://code.claude.com/docs/en/statusline";
const CONTROL_REFERENCE: &str = "https://unpkg.com/@anthropic-ai/claude-agent-sdk@0.3.301/sdk.d.ts";
const UNKNOWN_TTL: i64 = 300_000;
const COOLDOWN_TTL: i64 = 60_000;

fn member<'a>(value: &'a JsValue, key: &str) -> &'a JsValue {
    value.get(key).unwrap_or(&JsValue::Null)
}

fn entries(value: &JsValue) -> &[(hub_js::JsString, JsValue)] {
    match value {
        JsValue::Object(entries) => entries,
        _ => &[],
    }
}

fn items(value: &JsValue) -> Option<&[JsValue]> {
    match value {
        JsValue::Array(items) => Some(items),
        _ => None,
    }
}

fn finite(value: &JsValue) -> Option<f64> {
    match value {
        JsValue::Number(found) if found.is_finite() => Some(*found),
        _ => None,
    }
}

fn string(value: &JsValue) -> Option<String> {
    value.as_str_units().map(|found| found.to_string_lossy())
}

fn float(value: f64) -> JsValue {
    JsValue::Number(value)
}

fn flag(value: &JsValue, expected: bool) -> bool {
    matches!(value, JsValue::Bool(found) if *found == expected)
}

fn at(millis: i64) -> String {
    iso_string(millis).unwrap_or_default()
}

fn epoch(value: &JsValue) -> Option<String> {
    let seconds = finite(value).filter(|found| *found > 0.0 && *found < 8.64e12)?;
    iso_string((seconds * 1000.0) as i64)
}

fn remove(record: &mut JsValue, key: &str) {
    if let JsValue::Object(entries) = record {
        entries.retain(|(name, _)| name.to_string_lossy() != key);
    }
}

fn source(adapter: &str, reference: Option<&str>) -> JsValue {
    let mut source = object([("kind", text("native")), ("adapter", text(adapter))]);
    if let Some(reference) = reference {
        set(&mut source, "reference", text(reference));
    }
    source
}

pub fn quota_provider(cli: &str) -> &str {
    match cli {
        "codex_cli" => "openai",
        "claude_code" | "claude_desktop" => "anthropic",
        "kiro" => "kiro",
        "gemini_cli" => "google",
        "antigravity" => "google-antigravity",
        "opencode" => "opencode",
        other => other,
    }
}

pub fn unknown_quota(cli: &str, adapter: &str, reason: &str, now: i64) -> JsValue {
    object([
        ("cli", text(cli)),
        ("provider", text(quota_provider(cli))),
        ("pool_id", text("subscription")),
        ("observed_at", text(&at(now))),
        ("expires_at", text(&at(now + UNKNOWN_TTL))),
        ("source", source(adapter, None)),
        ("model_scope", text("unknown")),
        ("windows", JsValue::Array(Vec::new())),
        ("status", text("unknown")),
        ("complete", JsValue::Bool(false)),
        ("reason", text(reason)),
    ])
}

/// An observation that states no status: its windows speak for it.
fn measured(cli: &str, adapter: &str, now: i64, windows: Vec<JsValue>, complete: bool) -> JsValue {
    let mut observation = unknown_quota(cli, adapter, "native_windows_incomplete", now);
    set(&mut observation, "windows", JsValue::Array(windows));
    set(&mut observation, "complete", JsValue::Bool(complete));
    remove(&mut observation, "status");
    if complete {
        remove(&mut observation, "reason");
    }
    observation
}

fn percent_window(id: &str, raw: &JsValue, field: &str, reset: &str) -> Option<JsValue> {
    let used = finite(member(raw, field)).filter(|used| (0.0..=100.0).contains(used))?;
    let mut window = object([
        ("id", text(id)),
        ("unit", text("percent")),
        ("used", float(used)),
        ("limit", number(100)),
        ("remaining", float(100.0 - used)),
    ]);
    if let Some(resets_at) = epoch(member(raw, reset)) {
        set(&mut window, "resets_at", text(&resets_at));
    }
    Some(window)
}

fn resets_after(window: &JsValue, now: i64) -> Option<bool> {
    let resets_at = string(window.get("resets_at")?)?;
    Some(parse_date(&resets_at).is_some_and(|reset| reset > now))
}

/// The native routing id of the account, never an email or a credential.
pub fn codex_account_id(raw: &JsValue) -> Option<String> {
    let id = string(member(member(raw, "workspaceRouting"), "chatgptAccountId"))?;
    let length = id.encode_utf16().count();
    (length > 0 && length < 512).then_some(id)
}

pub fn opaque_quota_account(provider: &str, id: &str) -> String {
    let pair = JsValue::Array(vec![text(provider), text(id)]);
    hex::encode(Sha256::digest(hub_js::stringify(&pair)))
}

pub fn codex_quotas(raw: &JsValue, account_ref: Option<&str>, now: i64) -> Vec<JsValue> {
    let by_id = entries(member(raw, "rateLimitsByLimitId"));
    let buckets: Vec<&JsValue> = if by_id.is_empty() {
        vec![member(raw, "rateLimits")]
    } else {
        by_id.iter().map(|(_, bucket)| bucket).collect()
    };
    let mut result = Vec::new();
    for bucket in buckets.into_iter().take(50) {
        let Some(id) = string(member(bucket, "limitId"))
            .filter(|id| !id.is_empty() && id.encode_utf16().count() <= 200)
        else {
            continue;
        };
        let mut complete = true;
        let mut windows = Vec::new();
        for name in ["primary", "secondary"] {
            if matches!(bucket.get(name), Some(JsValue::Null)) {
                continue;
            }
            let raw = member(bucket, name);
            let window = percent_window(name, raw, "usedPercent", "resetsAt")
                .filter(|window| resets_after(window, now).unwrap_or(true));
            let Some(mut window) = window else {
                complete = false;
                continue;
            };
            if let Some(duration) =
                finite(member(raw, "windowDurationMins")).filter(|found| *found > 0.0)
            {
                set(&mut window, "duration_minutes", float(duration));
            }
            windows.push(window);
        }
        complete = complete && !windows.is_empty();
        let mut observation = measured("codex_cli", "codex-app-server", now, windows, complete);
        set(&mut observation, "pool_id", text(&id));
        let scope = if id == "codex" { "all" } else { "unknown" };
        set(&mut observation, "model_scope", text(scope));
        if let Some(account) = account_ref {
            set(&mut observation, "account_ref", text(account));
        }
        set(
            &mut observation,
            "source",
            source("codex-app-server", Some(CODEX_REFERENCE)),
        );
        if string(member(bucket, "rateLimitReachedType")).is_some_and(|found| !found.is_empty()) {
            set(&mut observation, "status", text("exhausted"));
            set(&mut observation, "reason", text("native_limit_reached"));
        } else if flag(member(raw, "ordinaryUsageAllowed"), false)
            || flag(member(bucket, "spendControlReached"), true)
        {
            set(&mut observation, "complete", JsValue::Bool(false));
            set(&mut observation, "reason", text("native_usage_unavailable"));
        }
        result.push(observation);
    }
    result
}

/// Statusline data is absent until the first API response; none is triggered to measure.
pub fn claude_quotas(raw: &JsValue, now: i64) -> JsValue {
    let limits = member(raw, "rate_limits");
    let mut windows = Vec::new();
    let mut complete = true;
    let current = |id: &str| {
        percent_window(id, member(limits, id), "used_percentage", "resets_at")
            .filter(|window| resets_after(window, now) == Some(true))
    };
    for (id, minutes) in [("five_hour", 300), ("seven_day", 10_080)] {
        match current(id) {
            Some(mut window) => {
                set(&mut window, "duration_minutes", number(minutes));
                windows.push(window);
            }
            None => complete = false,
        }
    }
    if limits.get("spend_limit").is_some() {
        match current("spend_limit") {
            Some(window) => windows.push(window),
            None => complete = false,
        }
    }
    let mut observation = measured("claude_code", "claude-statusline", now, windows, complete);
    set(&mut observation, "model_scope", text("all"));
    set(
        &mut observation,
        "source",
        source("claude-statusline", Some(STATUSLINE_REFERENCE)),
    );
    observation
}

fn billing_reset(value: &JsValue) -> Option<String> {
    let day = string(value)?;
    let shaped = day.len() == 10
        && day.bytes().enumerate().all(|(at, byte)| match at {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    shaped
        .then(|| parse_date(&format!("{day}T00:00:00Z")))
        .flatten()
        .and_then(iso_string)
}

/// Credits are shared, never multiplied by the number of models.
pub fn kiro_quotas(raw: &JsValue, now: i64) -> JsValue {
    let data = member(raw, "data");
    let base = unknown_quota("kiro", "kiro-acp", "native_usage_schema_unsupported", now);
    let Some(rows) =
        items(member(data, "usageBreakdowns")).filter(|_| flag(member(raw, "success"), true))
    else {
        return base;
    };
    let empty = |key: &str| items(member(data, key)).is_some_and(<[JsValue]>::is_empty);
    let mut complete = flag(member(data, "overagesEnabled"), false)
        && empty("bonusCredits")
        && empty("addOnCredits");
    let reset = billing_reset(member(data, "billingCycleReset"));
    let mut windows = Vec::new();
    for row in rows.iter().take(30) {
        let used = finite(member(row, "used")).filter(|found| *found >= 0.0);
        let limit = finite(member(row, "limit")).filter(|found| *found >= 0.0);
        let credit = string(member(row, "resourceType")).as_deref() == Some("CREDIT")
            && flag(member(row, "hasLimit"), true);
        let (Some(used), Some(limit), true) = (used, limit, credit) else {
            complete = false;
            continue;
        };
        let mut window = object([
            ("id", text("monthly-credits")),
            ("unit", text("credits")),
            ("used", float(used)),
            ("limit", float(limit)),
            ("remaining", float((limit - used).max(0.0))),
        ]);
        if let Some(reset) = &reset {
            set(&mut window, "resets_at", text(reset));
        }
        windows.push(window);
    }
    let mut observation = base.clone();
    // Bonus, add-on and overage pools are alternatives: without knowing which applies, the base
    // measurement never declares exhaustion.
    if !complete {
        set(&mut observation, "windows", JsValue::Array(windows));
        set(
            &mut observation,
            "reason",
            text("additional_capacity_unverified"),
        );
        return observation;
    }
    if windows.len() != 1 {
        return base;
    }
    remove(&mut observation, "status");
    remove(&mut observation, "reason");
    set(&mut observation, "model_scope", text("all"));
    set(&mut observation, "windows", JsValue::Array(windows));
    set(&mut observation, "complete", JsValue::Bool(true));
    observation
}

fn model_name(model: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "_.:/-".contains(c);
    model.starts_with(|c: char| c.is_ascii_alphanumeric())
        && model.len() <= 151
        && model.chars().all(allowed)
}

/// The windows of one model.
struct Pool {
    model: String,
    windows: Vec<(String, JsValue)>,
    duplicated: bool,
    invalid: bool,
}

/// Google reports `remainingFraction`, including 1 when `remainingAmount` is omitted.
pub fn google_quotas(raw: &JsValue, cli: &str, now: i64) -> Vec<JsValue> {
    let adapter = if cli == "gemini_cli" {
        "gemini-quota"
    } else {
        "antigravity-statusline"
    };
    let incomplete = || {
        vec![unknown_quota(
            cli,
            adapter,
            "native_windows_incomplete",
            now,
        )]
    };
    let Some(rows) = items(member(raw, "buckets")).filter(|rows| !rows.is_empty()) else {
        return incomplete();
    };
    // In the order the models appear.
    let mut grouped: Vec<Pool> = Vec::new();
    for row in rows.iter().take(100) {
        let Some(model) = string(member(row, "modelId")).filter(|model| model_name(model)) else {
            continue;
        };
        let index = grouped
            .iter()
            .position(|pool| pool.model == model)
            .unwrap_or_else(|| {
                grouped.push(Pool {
                    model,
                    windows: Vec::new(),
                    duplicated: false,
                    invalid: false,
                });
                grouped.len() - 1
            });
        let pool = &mut grouped[index];
        let fraction =
            finite(member(row, "remainingFraction")).filter(|found| (0.0..=1.0).contains(found));
        let reset = string(member(row, "resetTime"))
            .and_then(|reset| parse_date(&reset))
            .filter(|reset| *reset > now);
        let (Some(fraction), Some(reset)) = (fraction, reset) else {
            pool.invalid = true;
            continue;
        };
        let id = string(member(row, "tokenType"))
            .filter(|id| {
                (1..=50).contains(&id.len())
                    && id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
            })
            .unwrap_or_else(|| "quota".into());
        if pool.windows.iter().any(|(known, _)| *known == id) {
            pool.duplicated = true;
            continue;
        }
        let window = object([
            ("id", text(&id)),
            ("unit", text("percent")),
            ("used", float((1.0 - fraction) * 100.0)),
            ("remaining", float(fraction * 100.0)),
            ("limit", number(100)),
            ("resets_at", text(&at(reset))),
        ]);
        pool.windows.push((id, window));
    }
    if grouped.is_empty() {
        return incomplete();
    }
    grouped
        .into_iter()
        .map(|pool| {
            let model = pool.model;
            let windows = pool.windows.into_iter().map(|(_, window)| window).collect();
            let complete = !pool.invalid && !pool.duplicated;
            let mut observation = measured(cli, adapter, now, windows, complete);
            // A repeated window alone leaves the pool incomplete without a reason.
            if !pool.invalid {
                remove(&mut observation, "reason");
            }
            set(&mut observation, "pool_id", text(&model));
            if cli == "gemini_cli" {
                set(&mut observation, "model_scope", text("listed"));
                set(
                    &mut observation,
                    "model_ids",
                    JsValue::Array(vec![text(&model)]),
                );
            }
            observation
        })
        .collect()
}

pub fn antigravity_quotas(raw: &JsValue, now: i64) -> Vec<JsValue> {
    let buckets = entries(member(raw, "quota"))
        .iter()
        .map(|(model, value)| {
            let mut bucket = object([("modelId", JsValue::String(model.clone()))]);
            for (from, to) in [
                ("remaining_fraction", "remainingFraction"),
                ("reset_time", "resetTime"),
            ] {
                if let Some(found) = value.get(from) {
                    set(&mut bucket, to, found.clone());
                }
            }
            bucket
        })
        .collect();
    google_quotas(
        &object([("buckets", JsValue::Array(buckets))]),
        "antigravity",
        now,
    )
}

/// A native rate limit event establishes throttling, not exhaustion nor a reset time.
pub fn kiro_rate_limit(now: i64) -> JsValue {
    let mut observation = unknown_quota("kiro", "kiro-acp", "native_rate_limit", now);
    set(&mut observation, "status", text("cooldown"));
    set(
        &mut observation,
        "expires_at",
        text(&at(now + COOLDOWN_TTL)),
    );
    observation
}

fn slug(label: &str) -> String {
    let mut slug = String::new();
    let mut separated = false;
    for character in label.to_lowercase().chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            slug.push(character);
            separated = false;
        } else if !separated {
            slug.push('-');
            separated = true;
        }
    }
    slug.truncate(100);
    format!("model-{slug}")
}

fn present<'a>(candidates: &[&'a JsValue]) -> Option<&'a JsValue> {
    candidates
        .iter()
        .copied()
        .find(|value| !matches!(value, JsValue::Null))
}

fn converted(value: &JsValue) -> JsValue {
    let mut window = object([]);
    if let Some(used) = value.get("utilization") {
        set(&mut window, "used_percentage", used.clone());
    }
    if let Some(reset) = string(member(value, "resets_at")).and_then(|reset| parse_date(&reset)) {
        set(&mut window, "resets_at", float(reset as f64 / 1000.0));
    }
    window
}

fn upsert(scoped: &mut Vec<(String, JsValue)>, key: String, value: JsValue) {
    match scoped.iter_mut().find(|(known, _)| *known == key) {
        Some(entry) => entry.1 = value,
        None => scoped.push((key, value)),
    }
}

/// The structured `/usage` of the current Claude CLI. Model buckets are never a universal balance.
pub fn claude_control_quotas(raw: &JsValue, now: i64) -> Vec<JsValue> {
    let limits = member(raw, "rate_limits");
    let control = source("claude-control", Some(CONTROL_REFERENCE));
    if !flag(member(raw, "rate_limits_available"), true) {
        let mut unavailable = unknown_quota(
            "claude_code",
            "claude-control",
            "subscription_limits_unavailable",
            now,
        );
        set(&mut unavailable, "source", control);
        return vec![unavailable];
    }
    let windows = object([
        ("five_hour", converted(member(limits, "five_hour"))),
        ("seven_day", converted(member(limits, "seven_day"))),
    ]);
    let mut base = claude_quotas(&object([("rate_limits", windows)]), now);
    set(&mut base, "source", control.clone());
    let mut result = vec![base];
    let mut scoped = Vec::new();
    for key in ["seven_day_opus", "seven_day_sonnet", "seven_day_oauth_apps"] {
        if let Some(value) = present(&[member(limits, key)]) {
            upsert(&mut scoped, key.into(), value.clone());
        }
    }
    for item in items(member(limits, "model_scoped"))
        .unwrap_or_default()
        .iter()
        .take(30)
    {
        if let Some(name) = string(member(item, "display_name")) {
            upsert(&mut scoped, slug(&name), item.clone());
        }
    }
    // New servers carry the authoritative rows even without `model_scoped`.
    for row in items(member(limits, "limits"))
        .unwrap_or_default()
        .iter()
        .take(30)
    {
        let kind = member(row, "kind");
        if matches!(string(kind).as_deref(), Some("session" | "weekly_all")) {
            continue;
        }
        let scope = member(row, "scope");
        let label = present(&[
            member(member(scope, "model"), "display_name"),
            member(member(scope, "surface"), "display_name"),
            kind,
        ]);
        if let Some(label) = label.and_then(string) {
            let mut value = object([]);
            for (from, to) in [("percent", "utilization"), ("resets_at", "resets_at")] {
                if let Some(found) = row.get(from) {
                    set(&mut value, to, found.clone());
                }
            }
            upsert(&mut scoped, slug(&label), value);
        }
    }
    for (pool, value) in scoped {
        let window = percent_window(
            "seven_day",
            &converted(&value),
            "used_percentage",
            "resets_at",
        )
        .filter(|window| resets_after(window, now) == Some(true));
        let mut observation =
            unknown_quota("claude_code", "claude-control", "unknown_model_scope", now);
        set(&mut observation, "source", control.clone());
        set(&mut observation, "pool_id", text(&pool));
        set(
            &mut observation,
            "complete",
            JsValue::Bool(window.is_some()),
        );
        let windows = window.map(|mut window| {
            set(&mut window, "duration_minutes", number(10_080));
            window
        });
        set(
            &mut observation,
            "windows",
            JsValue::Array(windows.into_iter().collect()),
        );
        result.push(observation);
    }
    result
}

/// The three simultaneous percentage windows of OpenCode Go. Its subscription does not cover the
/// third-party providers configured in OpenCode.
pub fn opencode_quotas(raw: &JsValue, now: i64) -> JsValue {
    let usage = member(raw, "usage");
    let mut windows = Vec::new();
    let mut complete = true;
    for (id, minutes) in [
        ("rolling", Some(300)),
        ("weekly", Some(10_080)),
        ("monthly", None),
    ] {
        let row = member(usage, id);
        let percent = finite(member(row, "percent")).filter(|found| (0.0..=100.0).contains(found));
        let reset = string(member(row, "resetsAt"))
            .and_then(|reset| parse_date(&reset))
            .filter(|reset| *reset > now);
        let (Some(percent), Some(reset)) = (percent, reset) else {
            complete = false;
            continue;
        };
        let mut window = object([
            ("id", text(id)),
            ("unit", text("percent")),
            ("used", float(percent)),
            ("remaining", float(100.0 - percent)),
            ("limit", number(100)),
            ("resets_at", text(&at(reset))),
        ]);
        if let Some(minutes) = minutes {
            set(&mut window, "duration_minutes", number(minutes));
        }
        windows.push(window);
    }
    let mut observation = measured("opencode", "opencode-go", now, windows, complete);
    set(&mut observation, "pool_id", text("go"));
    observation
}
