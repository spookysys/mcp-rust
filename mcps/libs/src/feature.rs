//! Every MCP feature, once.
//!
//! The two dispatchers differ in their envelope - how a session opens, what a result is wrapped in,
//! how a subscription starts - and in nothing else. What a `tools/list` *says*, what a prompt renders
//! to, how a template matches a URI: all of that is the same work whichever protocol carries it, so it
//! lives here and is written once.
//!
//! The names are MCP `2026-07-28`'s. `rpc_legacy.rs` translates at the edge where the older protocol
//! disagrees, which is a much smaller job than a second copy of this file.

use std::panic::{self, AssertUnwindSafe};

use serde_json::{Value, json};

use crate::{Ctx, Door, Level, Mcp, Out, STATUS, Wire, subs};

const JSON: &str = "application/json";
const STATUS_NAME: &str = "status";
const STATUS_DESC: &str = "This backend's state, as a status card would show it.";

/// How many items one page of a list holds.
///
/// Small on purpose. A per-user daemon serves a handful of everything, so a large page would mean the
/// paging path never runs outside a test, and a path that never runs is a path that rots. A round trip
/// costs about 46 µs here, and both clients follow the cursor without being asked, so the only thing a
/// small page buys is that the code is exercised every time anybody lists anything.
pub(crate) const PAGE: usize = 3;

pub(crate) const METHOD_NOT_FOUND: i32 = -32601;
pub(crate) const INVALID_PARAMS: i32 = -32602;

/// A JSON-RPC error on its way out. `data` is absent unless the specification defines a payload for
/// the code, because an optional field that arrives as `null` is a type error.
///
/// `Debug` is the built-in derive, which is part of the compiler and pulls in no crate. The rule
/// against derives is about `serde`'s, which would put `syn` in the build.
#[derive(Debug)]
pub(crate) struct Fault {
    pub code: i32,
    pub message: String,
    pub data: Option<Value>,
}

impl Fault {
    pub(crate) fn new(code: i32, message: String) -> Fault {
        Fault {
            code,
            message,
            data: None,
        }
    }

    /// Only the newer protocol defines an error with a payload, so the older build never calls this.
    #[cfg_attr(not(feature = "modern"), allow(dead_code))]
    pub(crate) fn with(self, data: Value) -> Fault {
        Fault {
            data: Some(data),
            ..self
        }
    }
}

/// What this daemon can do, as a door reports it.
///
/// `listChanged` is deliberately absent everywhere. A door's tools, resources, templates and prompts
/// are `const` slices, so none of those lists can change while the process lives, and a capability the
/// daemon could never act on would be a claim it cannot meet.
pub(crate) fn capabilities(door: &Door) -> Value {
    let mut caps = json!({ "tools": {}, "resources": { "subscribe": true }, "logging": {} });
    if !door.prompts.is_empty() {
        caps["prompts"] = json!({});
    }
    if !door.prompts.is_empty() || !door.templates.is_empty() {
        caps["completions"] = json!({});
    }
    caps
}

// ---- tools ----------------------------------------------------------------------------------------

pub(crate) fn tools_list(door: &Door, params: &Value) -> Result<Value, Fault> {
    let (page, next) = paginate(door.tools, params)?;
    let tools: Vec<Value> = page
        .iter()
        .map(|t| {
            let mut entry = json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": (t.schema)(),
                "annotations": {
                    "readOnlyHint": t.hints.read_only,
                    "destructiveHint": t.hints.destructive,
                    "idempotentHint": t.hints.idempotent,
                    "openWorldHint": t.hints.open_world,
                },
            });
            // Absent, not null. An optional field that arrives as `null` is a type error, and a strict
            // client refuses the whole result over one.
            if let Some(title) = t.title {
                entry["title"] = json!(title);
            }
            if let Some(output) = t.output {
                entry["outputSchema"] = output();
            }
            entry
        })
        .collect();
    Ok(listing(json!({ "tools": tools }), next))
}

/// Failure is data, not a fault. A failing tool comes back as a result whose `isError` is true, never
/// as a JSON-RPC error, so the model can read why and pick a different move - a transport-level refusal
/// would blind it. A *panicking* tool is treated the same way: `panic = "abort"` is deliberately not
/// set and the call is caught here, so one bad tool degrades into a failed call instead of taking the
/// connection - or the daemon - down with it.
pub(crate) fn tools_call(door: &Door, params: &Value, wire: &Wire) -> Result<Value, Fault> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = params.get("arguments").unwrap_or(&Value::Null);

    let tool = door.tools.iter().find(|t| t.name == name).ok_or_else(|| {
        Fault::new(
            INVALID_PARAMS,
            // Deliberately the same answer whether the tool exists nowhere or merely lives on another
            // door. Not for secrecy - the doors are not a boundary, and everything here is one user -
            // but because "no such tool" is the honest truth from this connection's viewpoint, and
            // hinting at a tool it cannot call serves nobody.
            format!("no such tool: {name}"),
        )
    })?;

    let ctx = Ctx { args, wire };
    let outcome =
        panic::catch_unwind(AssertUnwindSafe(|| (tool.call)(&ctx))).unwrap_or_else(|_| {
            Err(format!(
                "`{name}` panicked; see the journal for the backtrace"
            ))
        });

    Ok(match outcome {
        Ok(out) => answered(out, false),
        Err(message) => answered(Out::Text(message), true),
    })
}

/// One tool answer on the wire.
///
/// Structured data is sent twice on purpose: once as `structuredContent`, and once serialised into a
/// text block, because the specification says a tool that returns structured output should do both and
/// a client that reads only `content` would otherwise see nothing.
fn answered(out: Out, failed: bool) -> Value {
    let content = match &out {
        Out::Text(text) => json!([{ "type": "text", "text": text }]),
        Out::Data(data) => json!([{ "type": "text", "text": data.to_string() }]),
        Out::Link { uri, name, mime } => json!([{
            "type": "resource_link", "uri": uri, "name": name, "mimeType": mime,
        }]),
    };
    let mut result = json!({ "content": content, "isError": failed });
    if let Out::Data(data) = out {
        result["structuredContent"] = data;
    }
    result
}

// ---- resources and templates ----------------------------------------------------------------------

pub(crate) fn resources_list(door: &Door, params: &Value) -> Result<Value, Fault> {
    // The status resource is served on every door and listed first; a door's own resources follow.
    let status = Resourceish {
        uri: STATUS,
        name: STATUS_NAME,
        title: None,
        description: STATUS_DESC,
        mime: JSON,
    };
    let all: Vec<Resourceish> = std::iter::once(status)
        .chain(door.resources.iter().map(|r| Resourceish {
            uri: r.uri,
            name: r.name,
            title: r.title,
            description: r.description,
            mime: r.mime,
        }))
        .collect();

    let (page, next) = paginate(&all, params)?;
    let resources: Vec<Value> = page.iter().map(Resourceish::listed).collect();
    Ok(listing(json!({ "resources": resources }), next))
}

pub(crate) fn templates_list(door: &Door, params: &Value) -> Result<Value, Fault> {
    let (page, next) = paginate(door.templates, params)?;
    let templates: Vec<Value> = page
        .iter()
        .map(|t| {
            let mut entry = json!({
                "uriTemplate": t.uri,
                "name": t.name,
                "description": t.description,
                "mimeType": t.mime,
            });
            if let Some(title) = t.title {
                entry["title"] = json!(title);
            }
            entry
        })
        .collect();
    Ok(listing(json!({ "resourceTemplates": templates }), next))
}

pub(crate) fn resources_read<T: Mcp>(
    door: &Door,
    params: &Value,
    wire: &Wire,
) -> Result<Value, Fault> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if uri == STATUS {
        return Ok(contents(STATUS, JSON, status_json::<T>().to_string()));
    }

    if let Some(res) = door.resources.iter().find(|r| r.uri == uri) {
        let text = guarded(uri, || {
            (res.read)(&Ctx {
                args: &Value::Null,
                wire,
            })
        })?;
        return Ok(contents(res.uri, res.mime, text));
    }

    // A template is tried only after every exact URI, so a resource can never be shadowed by a shape
    // that happens to match it.
    for template in door.templates {
        if let Some(vars) = fill(template.uri, uri) {
            let text = guarded(uri, || (template.read)(&Ctx { args: &vars, wire }))?;
            return Ok(contents(uri, template.mime, text));
        }
    }

    Err(Fault::new(
        INVALID_PARAMS,
        format!("no such resource: {uri}"),
    ))
}

struct Resourceish {
    uri: &'static str,
    name: &'static str,
    title: Option<&'static str>,
    description: &'static str,
    mime: &'static str,
}

impl Resourceish {
    fn listed(&self) -> Value {
        let mut entry = json!({
            "uri": self.uri,
            "name": self.name,
            "description": self.description,
            "mimeType": self.mime,
        });
        if let Some(title) = self.title {
            entry["title"] = json!(title);
        }
        entry
    }
}

fn contents(uri: &str, mime: &str, text: String) -> Value {
    json!({ "contents": [{ "uri": uri, "mimeType": mime, "text": text }] })
}

fn guarded(uri: &str, read: impl FnOnce() -> Result<String, String>) -> Result<String, Fault> {
    panic::catch_unwind(AssertUnwindSafe(read))
        .unwrap_or_else(|_| Err(format!("reading `{uri}` panicked")))
        .map_err(|message| Fault::new(INVALID_PARAMS, message))
}

/// Match a concrete URI against a template such as `mcp://note/{id}` and pull the variables out.
///
/// This is the small part of RFC 6570 that a local daemon needs: a variable in braces stands for one
/// run of characters, and everything else must match exactly. A variable never swallows a `/`, so
/// `mcp://note/{id}` does not match `mcp://note/a/b`, and one template cannot quietly capture another
/// one's namespace.
fn fill(template: &str, uri: &str) -> Option<Value> {
    let mut vars = serde_json::Map::new();
    let mut rest = uri;
    let mut shape = template;

    while let Some(open) = shape.find('{') {
        let literal = &shape[..open];
        rest = rest.strip_prefix(literal)?;
        let close = shape[open..].find('}')? + open;
        let name = &shape[open + 1..close];
        shape = &shape[close + 1..];

        // The variable runs until whatever the template says comes next, or to the end.
        let end = match shape.find('{') {
            Some(next) => &shape[..next],
            None => shape,
        };
        let taken = match end.is_empty() {
            true => rest,
            false => &rest[..rest.find(end)?],
        };
        if taken.is_empty() || taken.contains('/') {
            return None;
        }
        vars.insert(name.to_owned(), json!(taken));
        rest = &rest[taken.len()..];
    }

    (rest == shape).then_some(Value::Object(vars))
}

// ---- prompts ---------------------------------------------------------------------------------------

pub(crate) fn prompts_list(door: &Door, params: &Value) -> Result<Value, Fault> {
    let (page, next) = paginate(door.prompts, params)?;
    let prompts: Vec<Value> = page
        .iter()
        .map(|p| {
            let mut entry = json!({
                "name": p.name,
                "description": p.description,
                "arguments": p.arguments.iter().map(|a| {
                    let mut arg = json!({
                        "name": a.name,
                        "description": a.description,
                        "required": a.required,
                    });
                    if let Some(title) = a.title {
                        arg["title"] = json!(title);
                    }
                    arg
                }).collect::<Vec<_>>(),
            });
            if let Some(title) = p.title {
                entry["title"] = json!(title);
            }
            entry
        })
        .collect();
    Ok(listing(json!({ "prompts": prompts }), next))
}

pub(crate) fn prompts_get(door: &Door, params: &Value, wire: &Wire) -> Result<Value, Fault> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = params.get("arguments").unwrap_or(&Value::Null);

    let prompt = door
        .prompts
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| Fault::new(INVALID_PARAMS, format!("no such prompt: {name}")))?;

    // A prompt is built for a person, not read by a model that can recover, so a missing argument is a
    // fault rather than a result. The specification names the code.
    for arg in prompt.arguments.iter().filter(|a| a.required) {
        if args.get(arg.name).is_none() {
            return Err(Fault::new(
                INVALID_PARAMS,
                format!("`{}` is required by the `{name}` prompt", arg.name),
            ));
        }
    }

    let ctx = Ctx { args, wire };
    let messages = panic::catch_unwind(AssertUnwindSafe(|| (prompt.render)(&ctx)))
        .unwrap_or_else(|_| Err(format!("the `{name}` prompt panicked")))
        .map_err(|message| Fault::new(INVALID_PARAMS, message))?;

    Ok(json!({
        "description": prompt.description,
        "messages": messages.iter().map(|m| json!({
            "role": m.role,
            "content": { "type": "text", "text": m.text },
        })).collect::<Vec<_>>(),
    }))
}

// ---- completion --------------------------------------------------------------------------------------

/// Suggestions for the argument somebody is part way through typing.
///
/// The reference says what is being filled in: a prompt by name, or a resource template by its shape.
/// Anything else, or a thing that offers no suggestions, answers with an empty list rather than an
/// error - a client asks this on every keystroke, and a refusal it cannot act on would only be noise.
pub(crate) fn complete(door: &Door, params: &Value, wire: &Wire) -> Result<Value, Fault> {
    let reference = params.get("ref").unwrap_or(&Value::Null);
    let argument = params.get("argument").unwrap_or(&Value::Null);
    let typed = argument.get("value").and_then(Value::as_str).unwrap_or("");

    // What the client has already filled in, plus the name of the argument being typed, so one
    // function can answer for every argument a prompt takes.
    let mut args = params
        .get("context")
        .and_then(|c| c.get("arguments"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(name) = argument.get("name").and_then(Value::as_str) {
        args.insert("argument".to_owned(), json!(name));
    }
    let args = Value::Object(args);
    let ctx = Ctx { args: &args, wire };

    let suggest = match reference.get("type").and_then(Value::as_str) {
        Some("ref/prompt") => reference
            .get("name")
            .and_then(Value::as_str)
            .and_then(|name| door.prompts.iter().find(|p| p.name == name))
            .and_then(|p| p.suggest),
        Some("ref/resource") => reference
            .get("uri")
            .and_then(Value::as_str)
            .and_then(|uri| door.templates.iter().find(|t| t.uri == uri))
            .and_then(|t| t.suggest),
        _ => None,
    };

    let mut values = match suggest {
        Some(suggest) => {
            panic::catch_unwind(AssertUnwindSafe(|| suggest(&ctx, typed))).unwrap_or_default()
        }
        None => Vec::new(),
    };
    // The specification caps a response at a hundred, so the cap is applied here and no backend has to
    // remember it.
    let total = values.len();
    values.truncate(100);

    Ok(json!({
        "completion": {
            "values": values,
            "total": total,
            "hasMore": total > values.len(),
        }
    }))
}

// ---- status, and the parts every list shares ---------------------------------------------------------

/// Adds what only the spine can compute to the backend's own status: name, version, and the number of
/// open connections.
pub(crate) fn status_json<T: Mcp>() -> Value {
    let mut v = T::status();
    if let Some(obj) = v.as_object_mut() {
        obj.insert("name".into(), json!(T::NAME));
        obj.insert("version".into(), json!(T::VERSION));
        obj.insert("connections".into(), json!(subs::connections()));
    }
    v
}

/// Cut one page out of a list, and say where the next one starts.
///
/// A cursor is opaque to a client by contract, so it is simply where to resume. An unreadable one is a
/// fault rather than a silent restart from the beginning, which would loop a paging client forever.
fn paginate<'a, T>(items: &'a [T], params: &Value) -> Result<(&'a [T], Option<String>), Fault> {
    let from = match params.get("cursor").and_then(Value::as_str) {
        None => 0,
        Some(cursor) => cursor.parse::<usize>().map_err(|_| {
            Fault::new(
                INVALID_PARAMS,
                format!("this cursor is not one of ours: {cursor}"),
            )
        })?,
    };
    if from > items.len() {
        return Err(Fault::new(
            INVALID_PARAMS,
            format!("this cursor points past the end of the list: {from}"),
        ));
    }

    let to = items.len().min(from + PAGE);
    let next = (to < items.len()).then(|| to.to_string());
    Ok((&items[from..to], next))
}

/// A list result, with the cursor for the next page when there is one.
fn listing(mut result: Value, next: Option<String>) -> Value {
    if let Some(next) = next {
        result["nextCursor"] = json!(next);
    }
    result
}

/// The lowest level of log record a caller asked for, from wherever its protocol carries that.
pub(crate) fn wanted_level(named: Option<&str>) -> Result<Option<Level>, Fault> {
    match named {
        None => Ok(None),
        Some(name) => Level::parse(name)
            .map(Some)
            .ok_or_else(|| Fault::new(INVALID_PARAMS, format!("no such log level: {name}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A template variable stands for one run of characters and never crosses a `/`, so one shape
    /// cannot quietly capture another one's namespace.
    #[test]
    fn a_template_matches_its_own_shape_and_nothing_else() {
        let vars = fill("mcp://note/{id}", "mcp://note/7").expect("matches");
        assert_eq!(vars["id"], "7");

        assert!(fill("mcp://note/{id}", "mcp://note/7/extra").is_none());
        assert!(fill("mcp://note/{id}", "mcp://note/").is_none());
        assert!(fill("mcp://note/{id}", "mcp://other/7").is_none());
        assert!(fill("mcp://note/{id}", "mcp://note").is_none());
    }

    #[test]
    fn a_template_can_carry_more_than_one_variable() {
        let vars = fill("mcp://n/{book}/p/{page}", "mcp://n/red/p/12").expect("matches");
        assert_eq!(vars["book"], "red");
        assert_eq!(vars["page"], "12");
    }

    #[test]
    fn a_short_list_is_one_page_and_says_there_is_no_next() {
        let items: Vec<usize> = (0..3).collect();
        let (page, next) = paginate(&items, &json!({})).expect("a first page");
        assert_eq!(page.len(), 3);
        assert_eq!(next, None, "a short list must not invite another request");
    }

    /// A client follows `nextCursor` until it stops coming, so the last page must not offer one and
    /// every item must appear exactly once.
    #[test]
    fn a_long_list_pages_through_every_item_exactly_once() {
        let items: Vec<usize> = (0..PAGE * 2 + 5).collect();

        let mut seen = Vec::new();
        let mut params = json!({});
        loop {
            let (page, next) = paginate(&items, &params).expect("a page");
            seen.extend_from_slice(page);
            match next {
                Some(cursor) => params = json!({ "cursor": cursor }),
                None => break,
            }
        }
        assert_eq!(seen, items);
    }

    /// A cursor we did not issue is refused rather than silently restarting, which would loop a paging
    /// client forever.
    #[test]
    fn a_cursor_that_is_not_ours_is_refused() {
        let items: Vec<usize> = (0..3).collect();
        for bad in ["nonsense", "999"] {
            let f = paginate(&items, &json!({ "cursor": bad })).expect_err(bad);
            assert_eq!(f.code, INVALID_PARAMS, "{bad}");
        }
    }

    #[test]
    fn an_unknown_log_level_is_refused_and_a_missing_one_is_simply_absent() {
        assert_eq!(wanted_level(None).expect("none is fine"), None);
        assert_eq!(
            wanted_level(Some("warning")).expect("a real level"),
            Some(Level::Warning)
        );
        assert_eq!(
            wanted_level(Some("chatty")).expect_err("not a level").code,
            INVALID_PARAMS
        );
    }

    /// Structured output travels twice: as data, and serialised into a text block. A client that reads
    /// only `content` would otherwise be told nothing at all.
    #[test]
    fn structured_output_is_also_sent_as_text() {
        let answer = answered(Out::Data(json!({ "n": 1 })), false);
        assert_eq!(answer["structuredContent"]["n"], 1);
        assert_eq!(answer["content"][0]["type"], "text");
        assert_eq!(answer["content"][0]["text"], r#"{"n":1}"#);
        assert_eq!(answer["isError"], false);
    }

    #[test]
    fn a_link_points_at_a_resource_rather_than_carrying_it() {
        let answer = answered(
            Out::link("mcp://note/1", "note 1", "application/json"),
            false,
        );
        assert_eq!(answer["content"][0]["type"], "resource_link");
        assert_eq!(answer["content"][0]["uri"], "mcp://note/1");
        assert_eq!(answer.get("structuredContent"), None);
    }
}
