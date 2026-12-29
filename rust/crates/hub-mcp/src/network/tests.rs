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
