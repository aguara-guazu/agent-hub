use super::{Answer, OAuthError, refusal, shown_description};

const REFRESH: &str = "r/e+f=1&2";
const BASIC: &str = "Basic Y2xpZW50LTE6c3ludGhldGlj";
const HEADER: &str = "synthetic key";

fn secrets() -> Vec<String> {
    [REFRESH, BASIC, "Y2xpZW50LTE6c3ludGhldGlj", HEADER, "c"]
        .map(str::to_owned)
        .to_vec()
}

#[test]
fn a_description_with_any_form_of_a_secret_never_shows_it() {
    for echoed in [
        "r/e+f=1&2",
        "r%2Fe%2Bf%3D1%262",
        "r%2fe%2bf%3d1%262",
        "r%2Fe+f=1&2",
        BASIC,
        "synthetic+key",
        "synthetic%20key",
        "c3ludGhldGljIGtleQ==",
        "c",
    ] {
        let shown = shown_description(&format!("got {echoed} here"), &secrets());
        for secret in [REFRESH, BASIC, HEADER, "r%2", "synthetic"] {
            assert!(
                shown.as_deref().is_none_or(|x| !x.contains(secret)),
                "{echoed}: {shown:?}"
            );
        }
    }
    assert_eq!(
        shown_description("the code of r/e+f=1&2", &secrets()),
        None,
        "a short secret in the rest of the text omits it all"
    );
}

#[test]
fn the_rest_of_a_description_stays() {
    let secrets = [REFRESH.to_owned()];
    assert_eq!(
        shown_description("token r/e+f=1&2 expired", &secrets).as_deref(),
        Some("token *** expired")
    );
    assert_eq!(
        shown_description(&"x".repeat(1000), &secrets).map(|x| x.len()),
        Some(300)
    );
}

fn message(body: &str) -> (String, String) {
    let answer = Answer {
        status: 400,
        body: body.as_bytes().to_vec(),
        withheld: None,
    };
    match refusal(&answer, &secrets()) {
        OAuthError::Refused { code, message, .. } => (code, message),
        other => (String::new(), other.to_string()),
    }
}

#[test]
fn only_the_code_and_the_description_of_a_body_are_shown() {
    let (code, shown) = message(r#"{"error":"invalid_grant","error_description":"code expired"}"#);
    // The one-letter secret is in "code": the whole description goes.
    assert_eq!(code, "invalid_grant");
    assert_eq!(shown, "el servidor de autorización respondió invalid_grant");
    for body in [
        "<html>r/e+f=1&2</html>",
        r#"{"error":"r/e+f=1&2"}"#,
        r#"{"message":"synthetic key"}"#,
    ] {
        let (code, shown) = message(body);
        assert_eq!(code, "server_error", "{body}");
        assert_eq!(shown, "HTTP 400: respuesta de error OAuth no válida");
    }
}
