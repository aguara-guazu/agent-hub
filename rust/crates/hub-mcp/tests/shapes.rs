//! The projection against what SDK 1.30.0 returned for the same synthetic input.

use hub_js::{JsValue, stringify};
use hub_mcp::shapes;

fn text(value: Option<&JsValue>) -> String {
    value
        .and_then(JsValue::as_str_units)
        .map(|text| text.to_string_lossy())
        .unwrap_or_default()
}

#[test]
fn matches_the_sdk_schemas() {
    let fixtures = hub_js::parse(include_str!("fixtures/sdk-shapes.json")).unwrap();
    let JsValue::Array(cases) = fixtures else {
        panic!("fixtures are a list");
    };
    let mut wrong = Vec::new();
    for case in &cases {
        let schema = text(case.get("schema"));
        let project = match schema.as_str() {
            "CallToolResult" => shapes::call_tool_result,
            "ListToolsResult" => shapes::list_tools_result,
            "ListRootsResult" => shapes::list_roots_result,
            other => panic!("unknown schema {other}"),
        };
        let got = project(case.get("input").unwrap()).map_or("null".to_owned(), |v| stringify(&v));
        let expected = stringify(case.get("output").unwrap());
        if got != expected {
            wrong.push(format!(
                "{}: expected {expected} got {got}",
                text(case.get("name"))
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
