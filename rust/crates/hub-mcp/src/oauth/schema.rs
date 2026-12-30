//! The checks and projections of `shared/auth.js`. Errors name the field, never its value.

use hub_js::JsValue;
use reqwest::Url;

use super::OAuthError;
use super::json::set;

type Check = fn(&JsValue) -> bool;

fn text(value: &JsValue) -> bool {
    value.as_str_units().is_some()
}

fn texts(value: &JsValue) -> bool {
    matches!(value, JsValue::Array(items) if items.iter().all(text))
}

fn flag(value: &JsValue) -> bool {
    matches!(value, JsValue::Bool(_))
}

fn number(value: &JsValue) -> bool {
    matches!(value, JsValue::Number(x) if x.is_finite())
}

fn parsed(value: &JsValue) -> Option<Url> {
    Url::parse(&value.as_str_units()?.to_utf8()?).ok()
}

fn url(value: &JsValue) -> bool {
    parsed(value).is_some()
}

fn safe_url(value: &JsValue) -> bool {
    parsed(value).is_some_and(|url| !matches!(url.scheme(), "javascript" | "data" | "vbscript"))
}

fn safe_urls(value: &JsValue) -> bool {
    matches!(value, JsValue::Array(items) if items.iter().all(safe_url))
}

/// `""` is accepted where the optional URL of the SDK turns it into nothing.
fn blank_or_safe_url(value: &JsValue) -> bool {
    value.as_str_units().is_some_and(|x| x.units().is_empty()) || safe_url(value)
}

fn any(_: &JsValue) -> bool {
    true
}

fn check(
    value: &JsValue,
    required: &[(&str, Check)],
    optional: &[(&str, Check)],
) -> Result<(), OAuthError> {
    let invalid = |key: &str| OAuthError::Failed(format!("respuesta OAuth inválida: {key}"));
    if !matches!(value, JsValue::Object(_)) {
        return Err(invalid("se esperaba un objeto"));
    }
    for (key, test) in required {
        if !value.get(key).is_some_and(test) {
            return Err(invalid(key));
        }
    }
    for (key, test) in optional {
        if value.get(key).is_some_and(|field| !test(field)) {
            return Err(invalid(key));
        }
    }
    Ok(())
}

/// RFC 9728.
pub(super) fn resource_metadata(value: &JsValue) -> Result<(), OAuthError> {
    check(
        value,
        &[("resource", url)],
        &[
            ("authorization_servers", safe_urls),
            ("jwks_uri", url),
            ("scopes_supported", texts),
            ("bearer_methods_supported", texts),
            ("resource_signing_alg_values_supported", texts),
            ("resource_name", text),
            ("resource_documentation", text),
            ("resource_policy_uri", url),
            ("resource_tos_uri", url),
            ("tls_client_certificate_bound_access_tokens", flag),
            ("authorization_details_types_supported", texts),
            ("dpop_signing_alg_values_supported", texts),
            ("dpop_bound_access_tokens_required", flag),
        ],
    )
}

/// RFC 8414.
pub(super) fn server_metadata(value: &JsValue) -> Result<(), OAuthError> {
    check(
        value,
        &[
            ("issuer", text),
            ("authorization_endpoint", safe_url),
            ("token_endpoint", safe_url),
            ("response_types_supported", texts),
        ],
        &[
            ("registration_endpoint", safe_url),
            ("scopes_supported", texts),
            ("response_modes_supported", texts),
            ("grant_types_supported", texts),
            ("token_endpoint_auth_methods_supported", texts),
            ("token_endpoint_auth_signing_alg_values_supported", texts),
            ("service_documentation", safe_url),
            ("revocation_endpoint", safe_url),
            ("revocation_endpoint_auth_methods_supported", texts),
            (
                "revocation_endpoint_auth_signing_alg_values_supported",
                texts,
            ),
            ("introspection_endpoint", text),
            ("introspection_endpoint_auth_methods_supported", texts),
            (
                "introspection_endpoint_auth_signing_alg_values_supported",
                texts,
            ),
            ("code_challenge_methods_supported", texts),
            ("client_id_metadata_document_supported", flag),
        ],
    )
}

/// OpenID Connect Discovery.
pub(super) fn openid_metadata(value: &JsValue) -> Result<(), OAuthError> {
    check(
        value,
        &[
            ("issuer", text),
            ("authorization_endpoint", safe_url),
            ("token_endpoint", safe_url),
            ("jwks_uri", safe_url),
            ("response_types_supported", texts),
            ("subject_types_supported", texts),
            ("id_token_signing_alg_values_supported", texts),
        ],
        &[
            ("userinfo_endpoint", safe_url),
            ("registration_endpoint", safe_url),
            ("scopes_supported", texts),
            ("response_modes_supported", texts),
            ("grant_types_supported", texts),
            ("acr_values_supported", texts),
            ("id_token_encryption_alg_values_supported", texts),
            ("id_token_encryption_enc_values_supported", texts),
            ("userinfo_signing_alg_values_supported", texts),
            ("userinfo_encryption_alg_values_supported", texts),
            ("userinfo_encryption_enc_values_supported", texts),
            ("request_object_signing_alg_values_supported", texts),
            ("request_object_encryption_alg_values_supported", texts),
            ("request_object_encryption_enc_values_supported", texts),
            ("token_endpoint_auth_methods_supported", texts),
            ("token_endpoint_auth_signing_alg_values_supported", texts),
            ("display_values_supported", texts),
            ("claim_types_supported", texts),
            ("claims_supported", texts),
            ("service_documentation", text),
            ("claims_locales_supported", texts),
            ("ui_locales_supported", texts),
            ("claims_parameter_supported", flag),
            ("request_parameter_supported", flag),
            ("request_uri_parameter_supported", flag),
            ("require_request_uri_registration", flag),
            ("op_policy_uri", safe_url),
            ("op_tos_uri", safe_url),
            ("client_id_metadata_document_supported", flag),
            ("code_challenge_methods_supported", texts),
        ],
    )
}

/// The keys of `value` that are in `keys`, in that order.
fn pick(value: &JsValue, keys: &[&str]) -> JsValue {
    let mut picked = JsValue::Object(Vec::new());
    for key in keys {
        if let Some(field) = value.get(key) {
            set(&mut picked, key, field.clone());
        }
    }
    picked
}

/// `Number(value)` for the values `z.coerce.number()` accepts.
fn coerce(value: &JsValue) -> Option<f64> {
    let number = match value {
        JsValue::Number(x) => *x,
        JsValue::Null | JsValue::Bool(false) => 0.0,
        JsValue::Bool(true) => 1.0,
        JsValue::String(text) => match text.to_utf8()?.trim() {
            "" => 0.0,
            text => text.parse().ok()?,
        },
        JsValue::Array(_) | JsValue::Object(_) => return None,
    };
    number.is_finite().then_some(number)
}

pub(super) fn tokens(value: &JsValue) -> Result<JsValue, OAuthError> {
    check(
        value,
        &[("access_token", text), ("token_type", text)],
        &[("id_token", text), ("scope", text), ("refresh_token", text)],
    )?;
    let mut tokens = pick(
        value,
        &[
            "access_token",
            "id_token",
            "token_type",
            "expires_in",
            "scope",
            "refresh_token",
        ],
    );
    if let Some(lifetime) = value.get("expires_in") {
        let lifetime = coerce(lifetime)
            .ok_or_else(|| OAuthError::Failed("respuesta OAuth inválida: expires_in".into()))?;
        set(&mut tokens, "expires_in", JsValue::Number(lifetime));
    }
    Ok(tokens)
}

/// The response of a dynamic registration, RFC 7591.
pub(super) fn registration(value: &JsValue) -> Result<JsValue, OAuthError> {
    check(
        value,
        &[("redirect_uris", safe_urls), ("client_id", text)],
        &[
            ("token_endpoint_auth_method", text),
            ("grant_types", texts),
            ("response_types", texts),
            ("client_name", text),
            ("client_uri", safe_url),
            ("logo_uri", blank_or_safe_url),
            ("scope", text),
            ("contacts", texts),
            ("tos_uri", blank_or_safe_url),
            ("policy_uri", text),
            ("jwks_uri", safe_url),
            ("jwks", any),
            ("software_id", text),
            ("software_version", text),
            ("software_statement", text),
            ("client_secret", text),
            ("client_id_issued_at", number),
            ("client_secret_expires_at", number),
        ],
    )?;
    let mut information = pick(
        value,
        &[
            "redirect_uris",
            "token_endpoint_auth_method",
            "grant_types",
            "response_types",
            "client_name",
            "client_uri",
            "logo_uri",
            "scope",
            "contacts",
            "tos_uri",
            "policy_uri",
            "jwks_uri",
            "jwks",
            "software_id",
            "software_version",
            "software_statement",
            "client_id",
            "client_secret",
            "client_id_issued_at",
            "client_secret_expires_at",
        ],
    );
    for key in ["logo_uri", "tos_uri"] {
        if information
            .get(key)
            .and_then(JsValue::as_str_units)
            .is_some_and(|x| x.units().is_empty())
        {
            super::json::remove(&mut information, key);
        }
    }
    Ok(information)
}
