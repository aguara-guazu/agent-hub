use super::*;

fn between(from: &str, to: &str) -> Option<Hop> {
    Some(hop(&Url::parse(from).ok()?, &Url::parse(to).ok()?))
}

#[test]
fn only_the_default_upgrade_of_a_host_keeps_the_headers() {
    for (from, to, expected) in [
        (
            "http://a.test/mcp",
            "http://a.test:80/other",
            Hop::SameOrigin,
        ),
        ("http://a.test/mcp", "https://a.test/mcp", Hop::Upgrade),
        (
            "http://a.test:80/mcp",
            "https://a.test:443/mcp",
            Hop::Upgrade,
        ),
        ("https://a.test/mcp", "http://a.test/mcp", Hop::Foreign),
        ("http://a.test:8080/mcp", "https://a.test/mcp", Hop::Foreign),
        ("http://a.test/mcp", "https://a.test:8443/mcp", Hop::Foreign),
        (
            "https://a.test/mcp",
            "https://a.test:8443/mcp",
            Hop::Foreign,
        ),
        ("https://a.test/mcp", "https://b.a.test/mcp", Hop::Foreign),
        ("http://a.test/mcp", "https://b.test/mcp", Hop::Foreign),
    ] {
        assert_eq!(between(from, to), Some(expected), "{from} -> {to}");
    }
}

#[test]
fn a_shown_url_has_no_query() {
    let url = Url::parse("https://a.test/mcp?key=synthetic#part").ok();
    assert_eq!(
        url.as_ref().map(shown),
        Some("https://a.test/mcp".to_owned())
    );
}

const ADDED: &str = include_str!("../../tests/fixtures/added-certificate.pem");
const OTHER: &str = include_str!("../../tests/fixtures/other-certificate.pem");

const COMMON: &str = include_str!("../../tests/fixtures/common-name-certificates.pem");

/// Whether a verifier that trusts `added` takes that server at that name on the first of a year.
fn accepts(added: &[CertificateDer<'static>], server: &str, name: &str, year: u64) -> bool {
    let extra = Extra {
        certificates: added.to_vec(),
        unused: None,
    };
    let server = certificates(server.as_bytes()).0.remove(0);
    let since = Duration::from_secs((year - 1970) * 31_557_600);
    let name = ServerName::try_from(name.to_owned()).unwrap();
    let verified = verifier(&extra).unwrap().verify_server_cert(
        &server,
        &[],
        &name,
        &[],
        UnixTime::since_unix_epoch(since),
    );
    verified.is_ok()
}

#[test]
fn a_server_may_present_the_certificate_that_the_person_added() {
    let added = certificates(ADDED.as_bytes()).0;
    assert!(accepts(&added, ADDED, "localhost", 2030));
    assert!(!accepts(&added, ADDED, "other.test", 2030));
    assert!(!accepts(&added, ADDED, "localhost", 2020));
    assert!(!accepts(&added, ADDED, "localhost", 2200));
    assert!(!accepts(&added, OTHER, "other.test", 2030));
}

#[test]
fn an_added_certificate_may_only_have_a_common_name() {
    let added = certificates(COMMON.as_bytes()).0;
    let (authority, server) = COMMON.split_at(COMMON.rfind("-----BEGIN").unwrap());
    for (certificate, name, taken) in [
        (authority, "localhost", true),
        (authority, "LOCALHOST", true),
        (authority, "127.0.0.1", false),
        (authority, "other.test", false),
        (server, "one.example.test", true),
        (server, "example.test", false),
        (server, "one.two.example.test", false),
        (server, "one.other.test", false),
    ] {
        assert_eq!(accepts(&added, certificate, name, 2030), taken, "{name}");
        assert!(!accepts(&added, certificate, name, 2020), "{name}");
        let others = certificates(ADDED.as_bytes()).0;
        assert!(!accepts(&others, certificate, name, 2030), "{name}");
    }
}

#[test]
fn a_damaged_subject_has_no_names() {
    let name = [0x31, 0x08, 0x30, 0x06, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c];
    for cut in 0..name.len() {
        assert!(common_names(&name[..cut]).is_empty());
    }
    assert!(common_names(&[0x31, 0x84, 0xff, 0xff, 0xff, 0xff]).is_empty());
}

#[test]
fn the_certificates_before_a_damaged_one_are_used() {
    let count = |pem: String| {
        let (read, failed) = certificates(pem.as_bytes());
        (read.len(), failed.is_some())
    };
    let damaged = OTHER.replace("-----END", "?\n-----END");
    assert_eq!(count(format!("{ADDED}{OTHER}")), (2, false));
    assert_eq!(count(format!("{ADDED}{damaged}{OTHER}")), (1, true));
    let older = ADDED.replace("CERTIFICATE", "X509 CERTIFICATE");
    assert_eq!(count(older), (1, false));
    assert_eq!(count("text".to_owned()), (0, false));
}

#[test]
fn a_certificate_that_cannot_be_read_is_told() {
    let file = std::env::temp_dir().join(format!("hub-certificates-{}.pem", std::process::id()));
    let unused = |pem: String| {
        std::fs::write(&file, pem).unwrap();
        Extra::read(&file).unused
    };
    let broken = "-----BEGIN CERTIFICATE-----\nMAMCAQE=\n-----END CERTIFICATE-----\n";
    assert_eq!(unused(ADDED.to_owned()), None);
    let told = unused(format!("{ADDED}{broken}")).unwrap();
    std::fs::remove_file(&file).unwrap();
    assert!(
        told.ends_with(": 1 of its certificates cannot be read"),
        "{told}"
    );
}
