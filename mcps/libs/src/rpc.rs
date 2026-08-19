//! The one place every MCP message is answered — agent connections and page connections alike. Because
//! both go through this same code, a capability is implemented once or not at all, and the two can
//! never drift apart.

use std::panic::{self, AssertUnwindSafe};

use serde_json::{Value, json};

use crate::{Ctx, Mcp, Resource, STATUS, subs};

/// The versions we speak, newest first. Negotiation answers the client with its own version when that
/// version is here; an unknown one falls back to the first entry.
const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Key under which `tools/list` flags an admin tool. Namespaced with `mcp-rust/` because `_meta` keys
/// are expected to be implementation-prefixed.
const ADMIN_META: &str = "mcp-rust/admin";

const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;

/// Everything the dispatcher knows about one connection.
pub(crate) struct Session {
    /// Admin-ness comes from the door the connection arrived on, decided in `sock` and passed in here —
    /// never from a message, and nothing in this codebase reads a `$/mode` or similar. Gates which
    /// tools the connection may see.
    pub admin: bool,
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
        "initialize" => Ok(json!({
            "protocolVersion": negotiate(params),
            "capabilities": {
                "tools": {},
                "resources": { "subscribe": true, "listChanged": false },
            },
            "serverInfo": { "name": T::NAME, "version": T::VERSION },
            // Present only when the backend has instructions; never an empty string in the payload.
            "instructions": T::instructions(),
        })),
        "ping" => Ok(json!({})),

        "tools/list" => Ok(json!({
            "tools": T::tools()
                .iter()
                .filter(|t| session.admin || !t.admin)
                .map(|t| {
                    let mut listed = json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": (t.schema)(),
                    });
                    // A page needs to know which tools are admin so it can offer them as settings, and
                    // the spec's `_meta` slot is the sanctioned place for that. The key appears only on
                    // admin connections — where some tool actually is admin — because on the everyday
                    // socket every listed tool is non-admin by construction, so the field would be pure
                    // noise: ~30 wasted bytes per tool in every context window that lists tools, plus a
                    // quiet hint that an admin surface is waiting to be found.
                    if t.admin {
                        listed["_meta"] = json!({ ADMIN_META: true });
                    }
                    listed
                })
                .collect::<Vec<_>>(),
        })),
        "tools/call" => call_tool::<T>(params, session),

        "resources/list" => Ok(json!({
            "resources": resources::<T>()
                .into_iter()
                .filter(|r| session.admin || !r.admin)
                .map(|r| json!({
                    "uri": r.uri,
                    "name": r.name,
                    "description": r.description,
                    "mimeType": r.mime,
                }))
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
fn call_tool<T: Mcp>(params: &Value, session: &Session) -> Result<Value, Fault> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = params.get("arguments").unwrap_or(&Value::Null);

    let tool = T::tools()
        .iter()
        .filter(|t| session.admin || !t.admin)
        .find(|t| t.name == name)
        .ok_or_else(|| Fault {
            code: INVALID_PARAMS,
            // Deliberately the same answer whether the tool never existed or is merely admin-only. Not
            // for secrecy — the admin mode is a permission, not a boundary — but because "no such tool"
            // is the honest truth from this connection's viewpoint, and hinting at a tool it may never
            // call serves nobody.
            message: format!("no such tool: {name}"),
        })?;

    let ctx = Ctx {
        args,
        admin: session.admin,
    };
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
    let all = resources::<T>();
    let res = all
        .iter()
        .filter(|r| session.admin || !r.admin)
        .find(|r| r.uri == uri)
        .ok_or_else(|| Fault {
            code: INVALID_PARAMS,
            message: format!("no such resource: {uri}"),
        })?;

    let ctx = Ctx {
        args: &Value::Null,
        admin: session.admin,
    };
    let text = panic::catch_unwind(AssertUnwindSafe(|| (res.read)(&ctx)))
        .unwrap_or_else(|_| Err(format!("reading `{uri}` panicked")))
        .map_err(|message| Fault {
            code: INVALID_PARAMS,
            message,
        })?;

    Ok(json!({
        "contents": [{ "uri": res.uri, "mimeType": res.mime, "text": text }],
    }))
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

/// The backend's declared resources, plus the mandatory status resource that every backend shares.
fn resources<T: Mcp>() -> Vec<Resource> {
    let status = Resource {
        uri: STATUS,
        name: "status",
        description: "This backend's state, as a status card would show it.",
        mime: "application/json",
        read: |_| Ok(status_json::<T>().to_string()),
        admin: false,
    };
    let mut all = vec![status];
    for r in T::resources() {
        all.push(Resource {
            uri: r.uri,
            name: r.name,
            description: r.description,
            mime: r.mime,
            read: r.read,
            admin: r.admin,
        });
    }
    all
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

    const TOOLS: &[Tool] = &[
        Tool::new("open", "Anyone may.", || json!({ "type": "object" }), ok),
        Tool::new("shut", "Admins only.", || json!({ "type": "object" }), ok).admin(),
        Tool::new("boom", "Fails.", || json!({ "type": "object" }), boom),
        Tool::new("panics", "Panics.", || json!({ "type": "object" }), panics),
    ];

    struct Dummy;
    impl Mcp for Dummy {
        const NAME: &'static str = "dummy";
        const VERSION: &'static str = "9.9.9";
        fn tools() -> &'static [Tool] {
            TOOLS
        }
        fn status() -> Value {
            json!({ "mood": "fine" })
        }
    }

    /// Exercise the dispatcher through the same entry a socket uses, so a passing test means the real
    /// request path works.
    fn ask(method: &str, params: Value, admin: bool) -> Value {
        let req = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        answer::<Dummy>(&req, &Session { admin, id: 7 }).expect("a request must be answered")
    }

    fn tool_names(admin: bool) -> Vec<String> {
        ask("tools/list", json!({}), admin)["result"]["tools"]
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
                    admin: false,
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
            false,
        );
        assert_eq!(known["result"]["protocolVersion"], "2025-03-26");

        let unknown = ask(
            "initialize",
            json!({ "protocolVersion": "1999-01-01" }),
            false,
        );
        assert_eq!(unknown["result"]["protocolVersion"], PROTOCOLS[0]);
    }

    #[test]
    fn an_agent_never_sees_an_admin_tool_and_an_admin_sees_everything() {
        let agent = tool_names(false);
        assert!(agent.contains(&"open".to_owned()));
        assert!(!agent.contains(&"shut".to_owned()), "{agent:?}");
        assert!(tool_names(true).contains(&"shut".to_owned()));
    }

    #[test]
    fn tools_list_says_which_tools_are_admin_so_a_page_need_not_guess() {
        let listed = ask("tools/list", json!({}), true);
        let tools = listed["result"]["tools"].as_array().unwrap();
        let listed = |name: &str| {
            tools
                .iter()
                .find(|t| t["name"] == name)
                .unwrap_or_else(|| panic!("{name} missing"))
                .clone()
        };
        assert_eq!(listed("shut")["_meta"][super::ADMIN_META], json!(true));
        // The contract is absent, not false: on an agent connection no tool is admin, so emitting
        // `false` would litter every tools/list with noise. A page reads `_meta` as `=== true`, which
        // an omission answers correctly.
        assert_eq!(listed("open").get("_meta"), None);
    }

    #[test]
    fn calling_a_hidden_tool_is_refused_exactly_like_one_that_does_not_exist() {
        let hidden = ask("tools/call", json!({ "name": "shut" }), false);
        let absent = ask("tools/call", json!({ "name": "nope" }), false);
        assert_eq!(hidden["error"]["code"], INVALID_PARAMS);
        assert_eq!(hidden["error"]["message"], "no such tool: shut");
        assert_eq!(absent["error"]["code"], INVALID_PARAMS);

        // The same tool, through the admin door, is simply callable.
        let allowed = ask("tools/call", json!({ "name": "shut" }), true);
        assert_eq!(allowed["result"]["isError"], false);
    }

    #[test]
    fn a_failing_tool_answers_the_model_rather_than_breaking_the_call() {
        let reply = ask("tools/call", json!({ "name": "boom" }), false);
        assert!(reply.get("error").is_none(), "{reply}");
        assert_eq!(reply["result"]["isError"], true);
        assert_eq!(reply["result"]["content"][0]["text"], "could not");
    }

    #[test]
    fn a_panicking_tool_is_a_failed_call_and_nothing_worse() {
        let reply = ask("tools/call", json!({ "name": "panics" }), false);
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
        let reply = ask("prompts/list", json!({}), false);
        assert_eq!(reply["error"]["code"], METHOD_NOT_FOUND);
    }

    #[test]
    fn every_backend_has_a_status_resource_carrying_what_only_the_spine_knows() {
        let listed = ask("resources/list", json!({}), false);
        let uris: Vec<_> = listed["result"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["uri"].as_str().unwrap().to_owned())
            .collect();
        assert!(uris.contains(&STATUS.to_owned()), "{uris:?}");

        let read = ask("resources/read", json!({ "uri": STATUS }), false);
        let text = read["result"]["contents"][0]["text"].as_str().unwrap();
        let status: Value = serde_json::from_str(text).unwrap();
        assert_eq!(status["mood"], "fine");
        assert_eq!(status["name"], "dummy");
        assert_eq!(status["version"], "9.9.9");
        assert!(status["sessions"].is_number());
    }

    #[test]
    fn reading_a_resource_that_is_not_there_says_so() {
        let reply = ask("resources/read", json!({ "uri": "mcp://nope" }), false);
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn subscribing_needs_a_uri() {
        let reply = ask("resources/subscribe", json!({}), false);
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);
    }
}
