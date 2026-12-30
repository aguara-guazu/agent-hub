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

#[test]
fn a_server_may_present_the_certificate_that_the_person_added() {
    let read = |pem: &str| certificates(pem.as_bytes()).0;
    let (added, other) = (read(ADDED).remove(0), read(OTHER).remove(0));
    let extra = Extra {
        certificates: vec![added.clone()],
        unused: None,
    };
    let verifier = verifier(&extra).unwrap();
    let accepts = |server: &CertificateDer<'_>, name: &str, year: u64| {
        let since = Duration::from_secs((year - 1970) * 31_557_600);
        let name = ServerName::try_from(name.to_owned()).unwrap();
        let now = UnixTime::since_unix_epoch(since);
        let verified = verifier.verify_server_cert(server, &[], &name, &[], now);
        verified.is_ok()
    };
    assert!(accepts(&added, "localhost", 2030));
    assert!(!accepts(&added, "other.test", 2030));
    assert!(!accepts(&added, "localhost", 2020));
    assert!(!accepts(&added, "localhost", 2200));
    assert!(!accepts(&other, "other.test", 2030));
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
