//! What the SDK result schemas keep of a message: known members in schema order, unknown ones only
//! where the schema is loose. `None` is a rejected value.

use hub_js::{JsString, JsValue};

type Check = fn(&JsValue) -> Option<JsValue>;

struct Member {
    name: &'static str,
    check: Check,
    required: bool,
}

const fn req(name: &'static str, check: Check) -> Member {
    Member {
        name,
        check,
        required: true,
    }
}

const fn opt(name: &'static str, check: Check) -> Member {
    Member {
        name,
        check,
        required: false,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Unknown {
    Strip,
    Keep,
}

fn shape(value: &JsValue, members: &[Member], unknown: Unknown) -> Option<JsValue> {
    let JsValue::Object(entries) = value else {
        return None;
    };
    let mut out = Vec::with_capacity(entries.len());
    for member in members {
        match value.get(member.name) {
            Some(found) => out.push((JsString::from(member.name), (member.check)(found)?)),
            None if member.required => return None,
            None => {}
        }
    }
    if unknown == Unknown::Keep {
        out.extend(
            entries
                .iter()
                .filter(|(key, _)| {
                    !members
                        .iter()
                        .any(|member| key.units().iter().copied().eq(member.name.encode_utf16()))
                })
                .cloned(),
        );
    }
    Some(JsValue::Object(out))
}

fn text(value: &JsValue) -> Option<String> {
    value.as_str_units().map(JsString::to_string_lossy)
}

fn keep(value: &JsValue, accepted: bool) -> Option<JsValue> {
    accepted.then(|| value.clone())
}

fn string(value: &JsValue) -> Option<JsValue> {
    keep(value, matches!(value, JsValue::String(_)))
}

fn boolean(value: &JsValue) -> Option<JsValue> {
    keep(value, matches!(value, JsValue::Bool(_)))
}

fn number(value: &JsValue) -> Option<JsValue> {
    keep(value, matches!(value, JsValue::Number(x) if x.is_finite()))
}

fn record(value: &JsValue) -> Option<JsValue> {
    keep(value, matches!(value, JsValue::Object(_)))
}

fn object_or_array(value: &JsValue) -> Option<JsValue> {
    keep(
        value,
        matches!(value, JsValue::Object(_) | JsValue::Array(_)),
    )
}

fn array(value: &JsValue, item: Check) -> Option<JsValue> {
    let JsValue::Array(items) = value else {
        return None;
    };
    items
        .iter()
        .map(item)
        .collect::<Option<_>>()
        .map(JsValue::Array)
}

fn one_of(value: &JsValue, accepted: &[&str]) -> Option<JsValue> {
    keep(
        value,
        text(value).is_some_and(|text| accepted.contains(&text.as_str())),
    )
}

fn strings(value: &JsValue) -> Option<JsValue> {
    array(value, string)
}

/// Accepted by `atob`.
fn base64(value: &JsValue) -> Option<JsValue> {
    let units = value.as_str_units()?.units();
    let mut data: Vec<u16> = units
        .iter()
        .copied()
        .filter(|unit| !matches!(unit, 0x09 | 0x0a | 0x0c | 0x0d | 0x20))
        .collect();
    if data.len().is_multiple_of(4) {
        for _ in 0..2 {
            if data.last() == Some(&u16::from(b'=')) {
                data.pop();
            }
        }
    }
    let alphabet = |unit: &u16| {
        u8::try_from(*unit)
            .is_ok_and(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
    };
    keep(value, data.len() % 4 != 1 && data.iter().all(alphabet))
}

/// `z.iso.datetime({ offset: true })`.
fn datetime(value: &JsValue) -> Option<JsValue> {
    let source = text(value)?;
    let (date, rest) = source.split_once('T')?;
    let digits = |part: &str, length: usize| {
        (part.len() == length && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse::<u32>().ok())
            .flatten()
    };
    let mut date = date.split('-');
    let (year, month, day) = (
        digits(date.next()?, 4)?,
        digits(date.next()?, 2)?,
        digits(date.next()?, 2)?,
    );
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if date.next().is_some() || day == 0 || day > days {
        return None;
    }
    let clock = |part: &str| {
        let (hour, minute) = part.split_once(':')?;
        Some(digits(hour, 2)? < 24 && digits(minute, 2)? < 60)
    };
    let time = match rest.strip_suffix('Z') {
        Some(time) => time,
        None => {
            let sign = rest.rfind(['+', '-'])?;
            let (time, offset) = rest.split_at_checked(sign)?;
            if !clock(offset.get(1..)?)? {
                return None;
            }
            time
        }
    };
    let (hours_minutes, seconds) = time.split_at_checked(5).unwrap_or((time, ""));
    let seconds_valid = seconds.is_empty()
        || seconds.strip_prefix(':').is_some_and(|seconds| {
            let (whole, fraction) = match seconds.split_once('.') {
                Some((whole, fraction)) => (whole, Some(fraction)),
                None => (seconds, None),
            };
            digits(whole, 2).is_some_and(|whole| whole < 60)
                && fraction.is_none_or(|fraction| {
                    !fraction.is_empty() && fraction.bytes().all(|byte| byte.is_ascii_digit())
                })
        });
    keep(value, clock(hours_minutes)? && seconds_valid)
}

/// `_meta` of a result.
fn result_meta(value: &JsValue) -> Option<JsValue> {
    fn related(value: &JsValue) -> Option<JsValue> {
        shape(value, &[req("taskId", string)], Unknown::Strip)
    }
    fn progress(value: &JsValue) -> Option<JsValue> {
        match value {
            JsValue::String(_) => Some(value.clone()),
            JsValue::Number(x) => keep(
                value,
                x.fract() == 0.0 && x.abs() <= 9_007_199_254_740_991.0,
            ),
            _ => None,
        }
    }
    shape(
        value,
        &[
            opt("progressToken", progress),
            opt("io.modelcontextprotocol/related-task", related),
        ],
        Unknown::Keep,
    )
}

fn annotations(value: &JsValue) -> Option<JsValue> {
    fn audience(value: &JsValue) -> Option<JsValue> {
        array(value, |role| one_of(role, &["user", "assistant"]))
    }
    fn priority(value: &JsValue) -> Option<JsValue> {
        keep(
            value,
            matches!(value, JsValue::Number(x) if (0.0..=1.0).contains(x)),
        )
    }
    shape(
        value,
        &[
            opt("audience", audience),
            opt("priority", priority),
            opt("lastModified", datetime),
        ],
        Unknown::Strip,
    )
}

fn icons(value: &JsValue) -> Option<JsValue> {
    array(value, |icon| {
        fn theme(value: &JsValue) -> Option<JsValue> {
            one_of(value, &["light", "dark"])
        }
        shape(
            icon,
            &[
                req("src", string),
                opt("mimeType", string),
                opt("sizes", strings),
                opt("theme", theme),
            ],
            Unknown::Strip,
        )
    })
}

fn resource_contents(value: &JsValue) -> Option<JsValue> {
    let member = |name, check| {
        shape(
            value,
            &[
                req("uri", string),
                opt("mimeType", string),
                opt("_meta", record),
                req(name, check),
            ],
            Unknown::Strip,
        )
    };
    member("text", string).or_else(|| member("blob", base64))
}

fn content_block(value: &JsValue) -> Option<JsValue> {
    match value.get("type").and_then(text)?.as_str() {
        "text" => shape(
            value,
            &[
                req("type", string),
                req("text", string),
                opt("annotations", annotations),
                opt("_meta", record),
            ],
            Unknown::Strip,
        ),
        "image" | "audio" => shape(
            value,
            &[
                req("type", string),
                req("data", base64),
                req("mimeType", string),
                opt("annotations", annotations),
                opt("_meta", record),
            ],
            Unknown::Strip,
        ),
        "resource_link" => shape(
            value,
            &[
                req("name", string),
                opt("title", string),
                opt("icons", icons),
                req("uri", string),
                opt("description", string),
                opt("mimeType", string),
                opt("size", number),
                opt("annotations", annotations),
                opt("_meta", record),
                req("type", string),
            ],
            Unknown::Strip,
        ),
        "resource" => shape(
            value,
            &[
                req("type", string),
                req("resource", resource_contents),
                opt("annotations", annotations),
                opt("_meta", record),
            ],
            Unknown::Strip,
        ),
        _ => None,
    }
}

fn content(value: &JsValue) -> Option<JsValue> {
    array(value, content_block)
}

/// `CallToolResultSchema`; an absent `content` becomes an empty list.
pub fn call_tool_result(value: &JsValue) -> Option<JsValue> {
    let mut value = value.clone();
    if let JsValue::Object(entries) = &mut value
        && !entries
            .iter()
            .any(|(key, _)| key.units().iter().copied().eq("content".encode_utf16()))
    {
        entries.push(("content".into(), JsValue::Array(Vec::new())));
    }
    shape(
        &value,
        &[
            opt("_meta", result_meta),
            req("content", content),
            opt("structuredContent", record),
            opt("isError", boolean),
        ],
        Unknown::Keep,
    )
}

fn tool_schema(value: &JsValue) -> Option<JsValue> {
    fn kind(value: &JsValue) -> Option<JsValue> {
        one_of(value, &["object"])
    }
    fn properties(value: &JsValue) -> Option<JsValue> {
        let JsValue::Object(entries) = value else {
            return None;
        };
        entries
            .iter()
            .all(|(_, property)| object_or_array(property).is_some())
            .then(|| value.clone())
    }
    shape(
        value,
        &[
            req("type", kind),
            opt("properties", properties),
            opt("required", strings),
        ],
        Unknown::Keep,
    )
}

fn tool(value: &JsValue) -> Option<JsValue> {
    fn hints(value: &JsValue) -> Option<JsValue> {
        shape(
            value,
            &[
                opt("title", string),
                opt("readOnlyHint", boolean),
                opt("destructiveHint", boolean),
                opt("idempotentHint", boolean),
                opt("openWorldHint", boolean),
            ],
            Unknown::Strip,
        )
    }
    fn execution(value: &JsValue) -> Option<JsValue> {
        fn support(value: &JsValue) -> Option<JsValue> {
            one_of(value, &["required", "optional", "forbidden"])
        }
        shape(value, &[opt("taskSupport", support)], Unknown::Strip)
    }
    shape(
        value,
        &[
            req("name", string),
            opt("title", string),
            opt("icons", icons),
            opt("description", string),
            req("inputSchema", tool_schema),
            opt("outputSchema", tool_schema),
            opt("annotations", hints),
            opt("execution", execution),
            opt("_meta", record),
        ],
        Unknown::Strip,
    )
}

/// `ListToolsResultSchema`.
pub fn list_tools_result(value: &JsValue) -> Option<JsValue> {
    fn tools(value: &JsValue) -> Option<JsValue> {
        array(value, tool)
    }
    shape(
        value,
        &[
            opt("_meta", result_meta),
            opt("nextCursor", string),
            req("tools", tools),
        ],
        Unknown::Keep,
    )
}

/// `ListRootsResultSchema`.
pub fn list_roots_result(value: &JsValue) -> Option<JsValue> {
    fn roots(value: &JsValue) -> Option<JsValue> {
        array(value, |root| {
            fn file_uri(value: &JsValue) -> Option<JsValue> {
                keep(
                    value,
                    text(value).is_some_and(|uri| uri.starts_with("file://")),
                )
            }
            shape(
                root,
                &[
                    req("uri", file_uri),
                    opt("name", string),
                    opt("_meta", record),
                ],
                Unknown::Strip,
            )
        })
    }
    shape(
        value,
        &[opt("_meta", result_meta), req("roots", roots)],
        Unknown::Keep,
    )
}

/// `InitializeResultSchema`, as far as the client reads it.
pub fn initialize_result(value: &JsValue) -> Option<JsValue> {
    fn server_info(value: &JsValue) -> Option<JsValue> {
        shape(
            value,
            &[
                req("name", string),
                opt("title", string),
                opt("icons", icons),
                req("version", string),
                opt("websiteUrl", string),
                opt("description", string),
            ],
            Unknown::Strip,
        )
    }
    shape(
        value,
        &[
            opt("_meta", result_meta),
            req("protocolVersion", string),
            req("capabilities", record),
            req("serverInfo", server_info),
            opt("instructions", string),
        ],
        Unknown::Keep,
    )
}
