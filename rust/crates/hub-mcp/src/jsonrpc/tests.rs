use super::*;

fn round(line: &str) -> String {
    Message::parse(line).unwrap().serialize()
}

#[test]
fn unknown_payload_members_and_numbers_are_forwarded() {
    let line =
        r#"{"result":{"x":{"b":1.0,"a":12345678901234567890},"_meta":{}},"jsonrpc":"2.0","id":7}"#;
    assert_eq!(
        round(line),
        r#"{"result":{"x":{"b":1,"a":12345678901234567000},"_meta":{}},"jsonrpc":"2.0","id":7}"#
    );
}

#[test]
fn envelopes_are_strict() {
    for line in [
        r#"{"jsonrpc":"2.0","id":1,"method":"ping","extra":1}"#,
        r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":[]}"#,
        r#"{"jsonrpc":"2.0","result":{}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":[]}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":"x","message":"m"}}"#,
        r#"[]"#,
    ] {
        assert_eq!(Message::parse(line), Err(InvalidMessage::Shape), "{line}");
    }
    assert_eq!(Message::parse(""), Err(InvalidMessage::Json));
}

#[test]
fn errors_may_lack_an_id() {
    let line = r#"{"jsonrpc":"2.0","error":{"code":-32700,"message":"Parse error","other":1}}"#;
    assert_eq!(
        round(line),
        r#"{"jsonrpc":"2.0","error":{"code":-32700,"message":"Parse error"}}"#
    );
}
