//! The body of every MCP method, written once and shared by both protocol builds.
//!
//! `rpc.rs` and `rpc_legacy.rs` differ only in the envelope: how a connection opens, how a result is
//! wrapped, how a subscription starts. The work inside - what `tools/list` returns, what a tool call
//! answers, how a template matches a URI, how a list is paged - is the same whichever protocol carries
//! it, so it lives here. The names follow the newer protocol, and `rpc_legacy.rs` adapts at the few
//! points where the older one differs.

use std::panic::{self, AssertUnwindSafe};

use serde_json::{Value, json};

use crate::{Ctx, Door, Level, Mcp, Out, Resource, STATUS, Wire, subs};

const JSON: &str = "application/json";

/// The `_meta` key a caller sends to ask for progress. Both protocols spell it the same way, so it is
/// named once here rather than in each dispatcher.
pub(crate) const PROGRESS_TOKEN: &str = "progressToken";

/// How many items one page of a list holds.
///
/// Deliberately small. A per-user daemon serves only a handful of tools or resources, so a larger page
/// would fit every list in one response, and the code that fetches a second page would run only in
/// tests. At three, an ordinary `tools/list` or `resources/list` spans more than one page. A round trip
/// is about 46 microseconds, and both clients follow the cursor without being asked, so paging this
/// often is cheap.
pub(crate) const PAGE: usize = 3;

pub(crate) const METHOD_NOT_FOUND: i32 = -32601;
pub(crate) const INVALID_PARAMS: i32 = -32602;
/// A fault on our side of the wire, not the caller's. A backend closure that panicked is the only
/// thing here that uses it: nothing the caller sent could have been different.
pub(crate) const INTERNAL_ERROR: i32 = -32603;

/// A JSON-RPC error being returned to the caller: a code, a message, and an optional data payload.
/// This is a real protocol error, unlike a failing tool, which comes back as a normal result.
///
/// `data` stays absent unless the protocol defines a payload for the code. An optional field sent as
/// `null` is a type error, and a strict client rejects the whole message over it.
///
/// The `Debug` derive is fine here: it is built into the compiler and adds no crate. The rule this
/// project keeps is against serde's derive macros, which would pull `syn` into the build.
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

/// Build a JSON-RPC error for a bare code and message. `sock.rs` calls this for the failures it meets
/// before a `Fault` exists - a parse error, or a connection over its in-flight limit.
pub(crate) fn fault(id: Value, code: i32, message: &str) -> Value {
    error(id, Fault::new(code, message.to_owned()))
}

/// Wrap a [`Fault`] as the error reply to one request.
pub(crate) fn error(id: Value, f: Fault) -> Value {
    let mut e = json!({ "code": f.code, "message": f.message });
    // Absent, not null: `data` is optional, and a strict client rejects a message that sends it as null.
    if let Some(data) = f.data {
        e["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": e })
}

/// Add a human label to a listing entry, or leave the field out entirely.
///
/// Absent, never null: an optional field sent as null is a type error, and a strict client rejects the
/// whole result over one. Every list method that can carry a title goes through here, so none of them
/// can forget the rule.
fn titled(mut entry: Value, title: Option<&'static str>) -> Value {
    if let Some(title) = title {
        entry["title"] = json!(title);
    }
    entry
}

/// The capabilities this door advertises.
///
/// Tools, resource subscriptions, and logging are always on. Prompts appear only if the door has any,
/// and completions only if it has prompts or templates - the two features that offer them.
///
/// `listChanged` appears only on a list this door is asked for. A `const` list cannot move, so claiming
/// it could would promise a notification the daemon can never send - and a client reads this to decide
/// whether to install a refresh handler at all, so a door that promises nothing is one whose client
/// will never be told. That is why the promise is made per list and per door rather than once.
pub(crate) fn capabilities(door: &Door) -> Value {
    let mut caps = json!({ "tools": {}, "resources": { "subscribe": true }, "logging": {} });
    if door.tools.is_asked() {
        caps["tools"]["listChanged"] = json!(true);
    }
    if door.resources.is_asked() {
        caps["resources"]["listChanged"] = json!(true);
    }
    // A list that is asked for counts as having prompts even while it is momentarily empty: it may
    // fill later, and a client that was told there are no prompts would never look again.
    let has_prompts = door.prompts.is_asked() || !door.prompts.now().is_empty();
    if has_prompts {
        caps["prompts"] = json!({});
        if door.prompts.is_asked() {
            caps["prompts"]["listChanged"] = json!(true);
        }
    }
    if has_prompts || !door.templates.is_empty() {
        caps["completions"] = json!({});
    }
    caps
}

// ---- tools ----------------------------------------------------------------------------------------

pub(crate) fn tools_list(door: &Door, params: &Value) -> Result<Value, Fault> {
    let tools = door.tools.now();
    let (page, next) = paginate(&tools, params)?;
    // `schema` and `output` are the backend's own closures and can panic like any other backend code,
    // and this was the last place in this file that called one without catching. A panic here would
    // unwind the request thread, which then answers nothing at all. Faulting names the tool, where
    // leaving it out of the list would read as a backend that does not have it.
    let tools: Vec<Value> = page
        .iter()
        .map(|t| {
            panic::catch_unwind(AssertUnwindSafe(|| {
                let mut entry = titled(
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": (t.schema)(),
                        "annotations": {
                            "readOnlyHint": t.hints.read_only,
                            "destructiveHint": t.hints.destructive,
                            "idempotentHint": t.hints.idempotent,
                            "openWorldHint": t.hints.open_world,
                        },
                    }),
                    t.title,
                );
                // Absent, never null, for the same reason `titled` omits a missing title.
                if let Some(output) = t.output {
                    entry["outputSchema"] = output();
                }
                let mut meta = serde_json::Map::new();
                if let Some(group) = t.group {
                    meta.insert("group".into(), json!(group));
                }
                if t.confirm {
                    meta.insert("anthropic/requiresUserInteraction".into(), json!(true));
                }
                if !meta.is_empty() {
                    entry["_meta"] = Value::Object(meta);
                }
                entry
            }))
            .map_err(|_| {
                Fault::new(
                    INTERNAL_ERROR,
                    format!("the schema for `{}` panicked; see the journal", t.name),
                )
            })
        })
        .collect::<Result<_, _>>()?;
    Ok(listing(json!({ "tools": tools }), next))
}

/// Run a tool and answer with its result.
///
/// A tool that returns `Err`, or panics, comes back as a normal result with `isError` set, never as a
/// JSON-RPC error. The model reads the message and tries something else; a transport-level error would
/// hide that from it. The call runs inside `catch_unwind`, and `panic = "abort"` is deliberately unset,
/// so one panicking tool fails its own call rather than taking down the connection or the daemon.
pub(crate) fn tools_call(door: &Door, params: &Value, wire: &Wire) -> Result<Value, Fault> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = params.get("arguments").unwrap_or(&Value::Null);

    let tools = door.tools.now();
    let tool = tools.iter().find(|t| t.name == name).ok_or_else(|| {
        Fault::new(
            INVALID_PARAMS,
            // The same answer whether the tool exists nowhere or lives on another door. A door is not a
            // boundary and this is all one user, so the sameness is not for secrecy. From this
            // connection, which sees only its own door's tools, "no such tool" is simply accurate, and
            // naming a tool it cannot call would help nobody.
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

    // A tool call is the only request that can change what a door serves, so this is where a list that
    // moved is noticed. It runs whether the tool succeeded or not: a tool that failed part way may
    // still have changed something before it did.
    subs::relist();

    Ok(match outcome {
        Ok(out) => answered(out, false),
        Err(message) => answered(Out::Text(message), true),
    })
}

/// Turn a tool's [`Out`] into the wire result, with `isError` set when the tool failed.
///
/// `Data` goes out twice: as `structuredContent`, and serialised into a text block. The protocol asks
/// for both, and a client that reads only `content` would otherwise get nothing. `Link` becomes a
/// `resource_link` the caller can follow to fetch the content itself.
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

pub(crate) fn resources_list<T: Mcp>(door: &Door, params: &Value) -> Result<Value, Fault> {
    let all: Vec<Resource> = served::<T>(door);
    let (page, next) = paginate(&all, params)?;
    let resources: Vec<Value> = page
        .iter()
        .map(|r| {
            titled(
                json!({
                    "uri": r.uri,
                    "name": r.name,
                    "description": r.description,
                    "mimeType": r.mime,
                }),
                r.title,
            )
        })
        .collect();
    Ok(listing(json!({ "resources": resources }), next))
}

/// Everything this door serves for reading: the free status resource first, then the door's own.
///
/// The status resource is an ordinary [`Resource`] here, not a case the list and read paths each carry
/// separately. A second resource the lib serves for free would join this list and need nothing else.
fn served<T: Mcp>(door: &Door) -> Vec<Resource> {
    std::iter::once(status_resource::<T>())
        .chain(door.resources.now().iter().copied())
        .collect()
}

/// The free [`STATUS`] resource, as a [`Resource`] like any other. A generic fn item coerces to the
/// plain fn pointer `read` holds, which is what lets the backend type travel into an ordinary literal.
fn status_resource<T: Mcp>() -> Resource {
    Resource {
        uri: STATUS,
        name: "status",
        title: None,
        description: "This backend's state, as a status card would show it.",
        mime: JSON,
        read: status_read::<T>,
    }
}

fn status_read<T: Mcp>(_: &Ctx) -> Result<String, String> {
    Ok(status_json::<T>().to_string())
}

pub(crate) fn templates_list(door: &Door, params: &Value) -> Result<Value, Fault> {
    let (page, next) = paginate(door.templates, params)?;
    let templates: Vec<Value> = page
        .iter()
        .map(|t| {
            titled(
                json!({
                    "uriTemplate": t.uri,
                    "name": t.name,
                    "description": t.description,
                    "mimeType": t.mime,
                }),
                t.title,
            )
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

    if let Some(res) = served::<T>(door).into_iter().find(|r| r.uri == uri) {
        let text = guarded(uri, || {
            (res.read)(&Ctx {
                args: &Value::Null,
                wire,
            })
        })?;
        return Ok(contents(res.uri, res.mime, text));
    }

    // Templates are tried only after every exact URI. So a concrete resource is never shadowed by a
    // template shape that happens to match its URI.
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

fn contents(uri: &str, mime: &str, text: String) -> Value {
    json!({ "contents": [{ "uri": uri, "mimeType": mime, "text": text }] })
}

/// Run a resource or template read, catching a panic. A failed read - `Err` or panic - is returned as
/// a JSON-RPC fault, not as an `isError` result the way a tool failure is: a resource read has no model
/// waiting to read the message and recover.
fn guarded(uri: &str, read: impl FnOnce() -> Result<String, String>) -> Result<String, Fault> {
    panic::catch_unwind(AssertUnwindSafe(read))
        .unwrap_or_else(|_| Err(format!("reading `{uri}` panicked")))
        .map_err(|message| Fault::new(INVALID_PARAMS, message))
}

/// Match a concrete URI against a template such as `mcp://note/{id}`, and pull the variables out.
///
/// This is the small part of RFC 6570 a local daemon needs: a `{name}` in braces stands for one run of
/// characters, and everything else must match exactly. A variable never spans a `/`, so
/// `mcp://note/{id}` matches `mcp://note/7` but not `mcp://note/a/b`, and one template cannot capture
/// another's namespace.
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

        // The variable runs up to whatever literal the template has next, or to the end.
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
    let prompts = door.prompts.now();
    let (page, next) = paginate(&prompts, params)?;
    let prompts: Vec<Value> = page
        .iter()
        .map(|p| {
            titled(
                json!({
                    "name": p.name,
                    "description": p.description,
                    "arguments": p.arguments.iter().map(|a| titled(json!({
                        "name": a.name,
                        "description": a.description,
                        "required": a.required,
                    }), a.title)).collect::<Vec<_>>(),
                }),
                p.title,
            )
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

    let prompts = door.prompts.now();
    let prompt = prompts
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| Fault::new(INVALID_PARAMS, format!("no such prompt: {name}")))?;

    // A required argument that is missing is a fault, not a result: a prompt is built for a person, and
    // no model is waiting to read an error and recover. The protocol names the code.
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

/// Completions for the argument a person is part way through typing.
///
/// The reference says what is being filled in: a prompt by name, or a resource template by its shape.
/// Anything with no matching suggester answers with an empty list, not an error. A client asks this on
/// every keystroke, so a refusal it cannot act on would only be noise.
pub(crate) fn complete(door: &Door, params: &Value, wire: &Wire) -> Result<Value, Fault> {
    let reference = params.get("ref").unwrap_or(&Value::Null);
    let argument = params.get("argument").unwrap_or(&Value::Null);
    let typed = argument.get("value").and_then(Value::as_str).unwrap_or("");

    // What the client has already filled in, plus the name of the argument being typed. So one suggest
    // function can answer for every argument a prompt or template takes.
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

    let prompts = door.prompts.now();
    let suggest = match reference.get("type").and_then(Value::as_str) {
        Some("ref/prompt") => reference
            .get("name")
            .and_then(Value::as_str)
            .and_then(|name| prompts.iter().find(|p| p.name == name))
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
    // The protocol caps a completion response at 100. `total` reports the true count before the cap, so
    // a client learns there was more even when it gets 100.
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

/// Merge the fields only the lib can know - name, version, the number of open connections, and the
/// doors - into the backend's own `status()`.
///
/// `doors` is what lets the Cockpit page show what an agent is offered at each door without a line of
/// page code per backend: it opens each one by name and lists what it serves. The bare door is named
/// `main`, the name its socket descriptor has.
pub(crate) fn status_json<T: Mcp>() -> Value {
    let mut v = T::status();
    // `status()` returns a `Value`, so a backend may hand back a list or a string. Merging into that is
    // impossible, and dropping the three fields would leave the status card empty with nothing to say
    // why, so put the backend's value under a key and carry on. Every caller then finds the fields the
    // lib promises, whatever the backend returned.
    if !v.is_object() {
        v = json!({ "status": v });
    }
    let obj = v.as_object_mut().expect("just made it an object");
    obj.insert("name".into(), json!(T::NAME));
    obj.insert("version".into(), json!(T::VERSION));
    obj.insert("connections".into(), json!(subs::connections()));
    obj.insert(
        "doors".into(),
        json!(
            T::doors()
                .iter()
                .map(|door| {
                    json!({
                        "door": door.suffix.unwrap_or("main"),
                        "socket": format!("{}.sock", door.stem(T::NAME)),
                        "unit": format!("{}.socket", door.stem(T::NAME)),
                        "description": door.describes(T::NAME),
                    })
                })
                .collect::<Vec<_>>()
        ),
    );
    v
}

/// Cut one page out of a list, and say where the next page starts.
///
/// The cursor is opaque to a client by contract, so here it is just the start index as a string. One
/// that will not parse, or points past the end, is a fault - not a silent restart from the beginning,
/// which would loop a paging client forever.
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

/// Parse the log level a caller asked for. `None` means it asked for nothing, and an unknown name is a
/// fault. Both protocols carry the level, in different places, and both end up here.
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
    use crate::Tool;

    /// A backend's schema closure is backend code, so it may panic. `tools/list` must answer with a
    /// fault naming the tool, rather than unwind into the request thread, which would send no reply at
    /// all and leave the caller waiting for a list that never comes.
    #[test]
    fn a_panicking_schema_faults_the_listing_instead_of_the_thread() {
        fn boom() -> Value {
            panic!("this schema is broken")
        }
        fn never(_: &Ctx) -> Result<Out, String> {
            unreachable!("the test never calls the tool")
        }

        const BROKEN: &[Tool] = &[Tool::new("broken", "has a bad schema", boom, never)];
        const DOOR: Door = Door::new(None, BROKEN);

        // The panic message still reaches stderr. Silence it, or the test output reads like a failure.
        let previous = panic::take_hook();
        panic::set_hook(Box::new(|_| {}));
        let answered = tools_list(&DOOR, &json!({}));
        panic::set_hook(previous);

        let fault = answered.expect_err("a panicking schema must fault");
        assert_eq!(fault.code, INTERNAL_ERROR);
        assert!(fault.message.contains("broken"), "{}", fault.message);
    }

    /// A template variable stands for one run of characters and never crosses a `/`, so one shape
    /// cannot capture another one's namespace.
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
