//! Cases of `secrets.test.ts` and of the path cases in `platform.test.ts`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

fn env(entries: &[(&str, &str)]) -> Box<EnvBackend> {
    Box::new(EnvBackend::new(
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    ))
}

fn value(result: Result<Secret, SecretError>) -> String {
    result.unwrap().expose().to_owned()
}

fn failure(result: Result<Secret, SecretError>) -> String {
    result.unwrap_err().to_string()
}

#[test]
fn parses_and_lowercases_the_scheme() {
    let parsed = parse_ref("Keychain://agenthub/github-token", "GITHUB_TOKEN").unwrap();
    assert_eq!(parsed.scheme, "keychain");
    assert_eq!(parsed.path, "agenthub/github-token");
    assert_eq!(parsed.key, "GITHUB_TOKEN");
}

#[test]
fn a_value_without_scheme_is_not_repeated() {
    let message = parse_ref("ghp_supersecreto", "GITHUB_TOKEN")
        .unwrap_err()
        .to_string();
    assert_eq!(
        message,
        format!("secret_refs[\"GITHUB_TOKEN\"]: {NO_SCHEME_REASON}")
    );
}

#[test]
fn env_backend() {
    let backend = env(&[("HUB_TOKEN", "valor")]);
    let present = parse_ref("env://HUB_TOKEN", "T").unwrap();
    assert_eq!(value(backend.get(&present)), "valor");
    let absent = parse_ref("env://AUSENTE", "T").unwrap();
    assert!(failure(backend.get(&absent)).contains("no esta definida"));
}

#[cfg(unix)]
#[test]
fn file_backend_requires_owner_only_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("hub-gateway-secret-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, mode, text) in [("ok", 0o600, "contenido-secreto\n"), ("open", 0o644, "x")] {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    let of = |name: &str| parse_ref(&format!("file://{}/{name}", dir.display()), "T").unwrap();
    assert_eq!(value(FileSecretBackend.get(&of("ok"))), "contenido-secreto");
    assert!(failure(FileSecretBackend.get(&of("open"))).contains("tiene permisos 0644"));
    assert!(failure(FileSecretBackend.get(&of("none"))).contains("no existe"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn file_paths_are_decoded_once() {
    assert_eq!(
        secret_file_path("/C:/Users/Ana%20P%C3%A9rez/secret%2520%23.txt", true).as_deref(),
        Some("C:\\Users\\Ana Pérez\\secret%20#.txt")
    );
    assert_eq!(
        secret_file_path("/tmp/secret%2520%23.txt", false).as_deref(),
        Some("/tmp/secret%20#.txt")
    );
    for raw in [
        "server/share",
        "//server/share",
        "/\\server/share",
        "/tmp/%00",
        "/tmp/%2fsecret",
        "/tmp/%zz",
    ] {
        assert_eq!(secret_file_path(raw, true), None, "{raw}");
        assert_eq!(secret_file_path(raw, false), None, "{raw}");
    }
}

#[test]
fn keychain_splits_service_and_account() {
    let backend = KeychainBackend::new(
        DEFAULT_KEYCHAIN_SERVICE,
        Box::new(|service, account| {
            Ok((service == "agenthub" && account == "github-token").then(|| Secret::new("tok")))
        }),
    );
    for reference in [
        "keychain://github-token",
        "keychain://agenthub/github-token",
    ] {
        assert_eq!(
            value(backend.get(&parse_ref(reference, "T").unwrap())),
            "tok"
        );
    }
    let other = parse_ref("keychain://otro/x", "T").unwrap();
    assert!(failure(backend.get(&other)).contains("no tiene una entrada"));
}

#[test]
fn resolver_caches_until_the_ttl() {
    let now = Arc::new(AtomicU64::new(0));
    let hits = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&hits);
    let keychain = KeychainBackend::new(
        DEFAULT_KEYCHAIN_SERVICE,
        Box::new(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(Some(Secret::new("v")))
        }),
    );
    let clock = Arc::clone(&now);
    let resolver = SecretResolver::new(vec![Box::new(keychain)]).with_ttl(
        Duration::from_millis(100),
        Box::new(move || clock.load(Ordering::SeqCst)),
    );
    resolver.resolve("keychain://hub", "A").unwrap();
    resolver.resolve("keychain://hub", "B").unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    now.store(200, Ordering::SeqCst);
    resolver.resolve("keychain://hub", "C").unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[test]
fn env_and_header_destinations_are_validated() {
    let resolver = SecretResolver::new(vec![env(&[("HUB", "v"), ("MULTI", "a\nb")])]);
    let resolved = resolver.resolve_env([("TARGET", "env://HUB")]).unwrap();
    assert_eq!(resolved[0].0, "TARGET");
    assert_eq!(resolved[0].1.expose(), "v");
    let error = resolver
        .resolve_env([("mal=nombre", "env://HUB")])
        .unwrap_err();
    assert!(error.to_string().contains("no es un nombre valido"));
    let error = resolver
        .resolve_headers([("Authorization", "env://MULTI")])
        .unwrap_err();
    assert!(error.to_string().contains("saltos de linea"));
}

#[test]
fn an_unknown_scheme_does_not_leak_the_path() {
    let resolver = SecretResolver::new(vec![env(&[])]);
    let message = failure(resolver.resolve("https://hooks.example/secreto", "HOOK"));
    assert!(!message.contains("hooks.example"));
    assert!(message.contains("Este gateway resuelve: env"));
}
