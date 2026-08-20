//! The one place every MCP message is answered — agent connections and page connections alike. Because
//! both go through this same code, a capability is implemented once or not at all, and the two can
//! never drift apart.

use std::panic::{self, AssertUnwindSafe};

use serde_json::{Value, json};

use crate::{Ctx, Door, Mcp, STATUS, subs};

/// The versions we speak, newest first. Negotiation answers the client with its own version when that
/// version is here; an unknown one falls back to the first entry.
const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const JSON: &str = "application/json";
const STATUS_NAME: &str = "status";
const STATUS_DESC: &str = "This backend's state, as a status card would show it.";

const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;

/// Everything the dispatcher knows about one connection.
pub(crate) struct Session {
    /// The door this connection was accepted on, decided in `sock` by the kernel and passed in here —
    /// never from a message. It *is* the tool list: there is no filtering step anywhere below,
    /// because a door already carries exactly what it serves.
    pub door: &'static Door,
    /// Identifies the connection to the subscription registry.
    pub id: u64,
}

/// Turn one request into at most one response. A notification (no `id`) yields `None`; that single
/// rule is why `notifications/initialized` needs no branch of its own.
pub(crate) fn answer<T: Mcp>(req: &Value, session: &Session) -> Option<Value> {
    let id = req.get("id")?.clone();
    let method = req
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = req.get("params").unwrap_or(&Value::Null);

    let result = match method {
        "initialize" => {
            let mut result = json!({
                "protocolVersion": negotiate(params),
                "capabilities": {
                    "tools": {},
                    "resources": { "subscribe": true, "listChanged": false },
                },
                "serverInfo": { "name": T::NAME, "version": T::VERSION },
            });
            // Absent, not null, when a backend stays silent. `instructions` is an optional *string*
            // in the schema, so a null is a type error — and a strict client rejects the whole
            // handshake over it, which is a dead server rather than a missing hint. Writing
            // `"instructions": T::instructions()` inside the literal above emits exactly that null,
            // because `json!` renders `None` rather than dropping the key.
            if let Some(text) = T::instructions() {
                result["instructions"] = json!(text);
            }
            Ok(result)
        }
        "ping" => Ok(json!({})),

        "tools/list" => Ok(json!({
            "tools": session.door.tools
                .iter()
                .map(|t| json!({
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": (t.schema)(),
                }))
                .collect::<Vec<_>>(),
        })),
        "tools/call" => call_tool(params, session),

        // The status resource is served on every door and listed first; a door's own resources follow.
        "resources/list" => Ok(json!({
            "resources": std::iter::once(json!({
                "uri": STATUS,
                "name": STATUS_NAME,
                "description": STATUS_DESC,
                "mimeType": JSON,
            }))
            .chain(session.door.resources.iter().map(|r| json!({
                "uri": r.uri,
                "name": r.name,
                "description": r.description,
                "mimeType": r.mime,
            })))
            .collect::<Vec<_>>(),
        })),
        "resources/read" => read_resource::<T>(params, session),
        "resources/subscribe" => with_uri(params, |uri| {
            subs::subscribe(session.id, uri);
            json!({})
        }),
        "resources/unsubscribe" => with_uri(params, |uri| {
            subs::unsubscribe(session.id, uri);
            json!({})
        }),

        // Nothing else is registered. prompts/* and completion/* land here too — they were never in our
        // `capabilities`, so answering them at all would only confuse a client.
        other => Err(Fault {
            code: METHOD_NOT_FOUND,
            message: format!("method not found: {other}"),
        }),
    };

    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(f) => fault(id, f.code, &f.message),
    })
}

struct Fault {
    code: i32,
    message: String,
}

/// Failure is data, not a fault. A failing tool comes back as a result whose `isError` is true, never
/// as a JSON-RPC error, so the model can read why and pick a different move — a transport-level refusal
/// would blind it. A *panicking* tool is treated the same way: `panic = "abort"` is deliberately not
/// set and the call is caught here, so one bad tool degrades into a failed call instead of taking the
/// connection — or the daemon — down with it.
fn call_tool(params: &Value, session: &Session) -> Result<Value, Fault> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = params.get("arguments").unwrap_or(&Value::Null);

    let tool = session
        .door
        .tools
        .iter()
        .find(|t| t.name == name)
        .ok_or_else(|| Fault {
            code: INVALID_PARAMS,
            // Deliberately the same answer whether the tool exists nowhere or merely lives on another
            // door. Not for secrecy — the doors are not a boundary, and everything here is one user —
            // but because "no such tool" is the honest truth from this connection's viewpoint, and
            // hinting at a tool it cannot call serves nobody.
            message: format!("no such tool: {name}"),
        })?;

    let ctx = Ctx { args };
    let outcome =
        panic::catch_unwind(AssertUnwindSafe(|| (tool.call)(&ctx))).unwrap_or_else(|_| {
            Err(format!(
                "`{name}` panicked; see the journal for the backtrace"
            ))
        });

    let (text, failed) = match outcome {
        Ok(text) => (text, false),
        Err(msg) => (msg, true),
    };
    Ok(json!({ "content": [{ "type": "text", "text": text }], "isError": failed }))
}

fn read_resource<T: Mcp>(params: &Value, session: &Session) -> Result<Value, Fault> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if uri == STATUS {
        return Ok(contents(STATUS, JSON, status_json::<T>().to_string()));
    }

    let res = session
        .door
        .resources
        .iter()
        .find(|r| r.uri == uri)
        .ok_or_else(|| Fault {
            code: INVALID_PARAMS,
            message: format!("no such resource: {uri}"),
        })?;

    let ctx = Ctx { args: &Value::Null };
    let text = panic::catch_unwind(AssertUnwindSafe(|| (res.read)(&ctx)))
        .unwrap_or_else(|_| Err(format!("reading `{uri}` panicked")))
        .map_err(|message| Fault {
            code: INVALID_PARAMS,
            message,
        })?;

    Ok(contents(res.uri, res.mime, text))
}

fn contents(uri: &str, mime: &str, text: String) -> Value {
    json!({ "contents": [{ "uri": uri, "mimeType": mime, "text": text }] })
}

fn with_uri(params: &Value, f: impl FnOnce(&str) -> Value) -> Result<Value, Fault> {
    match params.get("uri").and_then(Value::as_str) {
        Some(uri) => Ok(f(uri)),
        None => Err(Fault {
            code: INVALID_PARAMS,
            message: "`uri` is required".to_owned(),
        }),
    }
}

/// Adds what only the spine can compute to the backend's own status: name, version, and the live
/// session count.
fn status_json<T: Mcp>() -> Value {
    let mut v = T::status();
    if let Some(obj) = v.as_object_mut() {
        obj.insert("name".into(), json!(T::NAME));
        obj.insert("version".into(), json!(T::VERSION));
        obj.insert("sessions".into(), json!(subs::attached()));
    }
    v
}

fn negotiate(params: &Value) -> &'static str {
    let asked = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or_default();
    PROTOCOLS
        .iter()
        .find(|v| **v == asked)
        .copied()
        .unwrap_or(PROTOCOLS[0])
}

pub(crate) fn fault(id: Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tool;

    fn ok(_: &Ctx) -> Result<String, String> {
        Ok("fine".to_owned())
    }
    fn boom(_: &Ctx) -> Result<String, String> {
        Err("could not".to_owned())
    }
    fn panics(_: &Ctx) -> Result<String, String> {
        panic!("on purpose")
    }

    const OPEN: &[Tool] = &[
        Tool::new("open", "Anyone may.", || json!({ "type": "object" }), ok),
        Tool::new("boom", "Fails.", || json!({ "type": "object" }), boom),
        Tool::new("panics", "Panics.", || json!({ "type": "object" }), panics),
    ];
    const SHUT: &[Tool] = &[Tool::new(
        "shut",
        "Lives on the other door.",
        || json!({ "type": "object" }),
        ok,
    )];

    const DOORS: &[Door] = &[Door::new(None, OPEN), Door::new(Some("admin"), SHUT)];

    struct Dummy;
    impl Mcp for Dummy {
        const NAME: &'static str = "dummy";
        const VERSION: &'static str = "9.9.9";
        fn doors() -> &'static [Door] {
            DOORS
        }
        fn status() -> Value {
            json!({ "mood": "fine" })
        }
    }

    fn door(suffix: Option<&str>) -> &'static Door {
        DOORS
            .iter()
            .find(|d| d.suffix == suffix)
            .unwrap_or_else(|| panic!("no door {suffix:?}"))
    }

    /// Exercise the dispatcher through the same entry a socket uses, so a passing test means the real
    /// request path works.
    fn ask(method: &str, params: Value, suffix: Option<&str>) -> Value {
        let req = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        answer::<Dummy>(
            &req,
            &Session {
                door: door(suffix),
                id: 7,
            },
        )
        .expect("a request must be answered")
    }

    fn tool_names(suffix: Option<&str>) -> Vec<String> {
        ask("tools/list", json!({}), suffix)["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn a_notification_is_not_answered() {
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(
            answer::<Dummy>(
                &note,
                &Session {
                    door: door(None),
                    id: 1
                }
            )
            .is_none()
        );
    }

    #[test]
    fn initialize_echoes_a_version_we_know_and_falls_back_to_ours() {
        let known = ask(
            "initialize",
            json!({ "protocolVersion": "2025-03-26" }),
            None,
        );
        assert_eq!(known["result"]["protocolVersion"], "2025-03-26");

        let unknown = ask(
            "initialize",
            json!({ "protocolVersion": "1999-01-01" }),
            None,
        );
        assert_eq!(unknown["result"]["protocolVersion"], PROTOCOLS[0]);
    }

    /// A backend that does have something to say, to prove the field still arrives when it should.
    struct Talkative;
    impl Mcp for Talkative {
        const NAME: &'static str = "talkative";
        const VERSION: &'static str = "1.0.0";
        fn doors() -> &'static [Door] {
            DOORS
        }
        fn instructions() -> Option<&'static str> {
            Some("mind the step")
        }
    }

    /// A silent backend must **omit** `instructions`, never send `null`.
    ///
    /// `instructions` is an optional string in the schema, so a null is a type error, and a strict
    /// client refuses the entire handshake over it — the server is simply dead, with no hint that one
    /// unset field did it. This shipped broken: `json!` renders `None` as `null` rather than dropping
    /// the key, so every backend that never set instructions was unusable.
    #[test]
    fn a_backend_with_nothing_to_say_omits_instructions_rather_than_nulling_it() {
        let quiet = ask("initialize", json!({}), None);
        assert_eq!(quiet["result"].get("instructions"), None, "{quiet}");

        let req = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} });
        let loud = answer::<Talkative>(
            &req,
            &Session {
                door: door(None),
                id: 7,
            },
        )
        .expect("a request must be answered");
        assert_eq!(loud["result"]["instructions"], "mind the step");
    }

    #[test]
    fn a_door_lists_its_own_tools_and_no_others() {
        let bare = tool_names(None);
        assert!(bare.contains(&"open".to_owned()), "{bare:?}");
        assert!(!bare.contains(&"shut".to_owned()), "{bare:?}");

        let other = tool_names(Some("admin"));
        assert!(other.contains(&"shut".to_owned()), "{other:?}");
        assert!(!other.contains(&"open".to_owned()), "{other:?}");
    }

    #[test]
    fn calling_a_tool_from_another_door_is_refused_exactly_like_one_that_does_not_exist() {
        let elsewhere = ask("tools/call", json!({ "name": "shut" }), None);
        let absent = ask("tools/call", json!({ "name": "nope" }), None);
        assert_eq!(elsewhere["error"]["code"], INVALID_PARAMS);
        assert_eq!(elsewhere["error"]["message"], "no such tool: shut");
        assert_eq!(absent["error"]["code"], INVALID_PARAMS);

        // The same tool, through the door that serves it, is simply callable.
        let allowed = ask("tools/call", json!({ "name": "shut" }), Some("admin"));
        assert_eq!(allowed["result"]["isError"], false);
    }

    #[test]
    fn a_failing_tool_answers_the_model_rather_than_breaking_the_call() {
        let reply = ask("tools/call", json!({ "name": "boom" }), None);
        assert!(reply.get("error").is_none(), "{reply}");
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(reply["result"]["content"][0]["text"], "could not");
    }

    #[test]
    fn a_panicking_tool_is_a_failed_call_and_nothing_worse() {
        let reply = ask("tools/call", json!({ "name": "panics" }), None);
        assert_eq!(reply["result"]["isError"], true);
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("panicked")
        );
    }

    #[test]
    fn an_unknown_method_is_refused_not_ignored() {
        let reply = ask("prompts/list", json!({}), None);
        assert_eq!(reply["error"]["code"], METHOD_NOT_FOUND);
    }

    #[test]
    fn every_door_carries_the_status_resource_with_what_only_the_spine_knows() {
        for suffix in [None, Some("admin")] {
            let listed = ask("resources/list", json!({}), suffix);
            let uris: Vec<_> = listed["result"]["resources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["uri"].as_str().unwrap().to_owned())
                .collect();
            assert!(uris.contains(&STATUS.to_owned()), "{suffix:?}: {uris:?}");

            let read = ask("resources/read", json!({ "uri": STATUS }), suffix);
            let text = read["result"]["contents"][0]["text"].as_str().unwrap();
            let status: Value = serde_json::from_str(text).unwrap();
            assert_eq!(status["mood"], "fine");
            assert_eq!(status["name"], "dummy");
            assert_eq!(status["version"], "9.9.9");
            assert!(status["sessions"].is_number());
        }
    }

    #[test]
    fn reading_a_resource_that_is_not_there_says_so() {
        let reply = ask("resources/read", json!({ "uri": "mcp://nope" }), None);
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn subscribing_needs_a_uri() {
        let reply = ask("resources/subscribe", json!({}), None);
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
    }
}
