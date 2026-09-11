//! The gemini dialect: JSON in the shapes the REST reference gives, and nothing else.
//!
//! Checked against https://ai.google.dev/api/batch-mode and the batch guide on 2026-08-24. The
//! create body is wrapped in `batch` with snake_case fields and a `metadata.key` per request; a
//! batch is a long-running operation whose `done` decides, with `metadata.state` read for the
//! word only; the finished operation carries the answers at `response.inlinedResponses`.

use mcp::{Value, json};

use crate::dialect::{Answer, Collected, Failure, ItemResult, News, Wire, ask_timeout, base64_of};
use crate::prepare::Part;

/// One item's request body, and the same body with each media part replaced by `{"part": name}`
/// for the record. The model gets the parts first and the prompt last.
pub fn request(
    dir: &std::path::Path,
    parts: &[Part],
    prompt: &str,
) -> Result<(Value, Value), Failure> {
    let mut wire = Vec::new();
    let mut scrubbed = Vec::new();
    for part in parts {
        if let Some(label) = &part.label {
            wire.push(json!({ "text": label }));
            scrubbed.push(json!({ "text": label }));
        }
        wire.push(json!({
            "inlineData": { "mimeType": part.mime, "data": base64_of(dir, part)? },
        }));
        scrubbed.push(json!({ "part": part.name }));
    }
    wire.push(json!({ "text": prompt }));
    scrubbed.push(json!({ "text": prompt }));
    Ok((
        json!({ "contents": [{ "parts": wire }] }),
        json!({ "contents": [{ "parts": scrubbed }] }),
    ))
}

/// Read one GenerateContentResponse into an answer. An empty answer is not a caption, and neither
/// is a refusal, whether this dialect's own fields carry it or the model declared it in the text.
fn answer_of(response: Value) -> Result<Answer, Failure> {
    // The prompt was refused before anything was generated: the reason is on the feedback.
    if let Some(why) = response["promptFeedback"]["blockReason"].as_str() {
        let said = format!("refused by the provider before it answered: {why}");
        return Err(Failure::rejected(said).about(response));
    }
    // Or the answer was stopped part-way. `STOP` and `MAX_TOKENS` are the ordinary endings; every
    // other word here is a refusal of some kind, and naming it beats guessing at a shorter list.
    if let Some(why) = response["candidates"][0]["finishReason"].as_str()
        && !matches!(why, "STOP" | "MAX_TOKENS" | "FINISH_REASON_UNSPECIFIED")
    {
        let said = format!("refused by the provider, which stopped the answer: {why}");
        return Err(Failure::rejected(said).about(response));
    }
    let caption: String = response["candidates"][0]["content"]["parts"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect();
    if caption.trim().is_empty() {
        return Err(Failure::rejected("the model answered nothing"));
    }
    if let Some(why) = crate::dialect::declared_refusal(&caption) {
        let said = format!("refused by the model, which said so with `CANNOT_DESCRIBE:`: {why}");
        return Err(Failure::rejected(said).about(response));
    }
    Ok(Answer {
        caption,
        model_version: response["modelVersion"].as_str().map(str::to_owned),
        response,
    })
}

/// Ask the interactive model for one item, now.
pub fn ask(
    wire: &Wire,
    model: &str,
    dir: &std::path::Path,
    parts: &[Part],
    prompt: &str,
) -> Result<(Answer, Value), Failure> {
    let (body, scrubbed) = request(dir, parts, prompt)?;
    let answered = wire.send(
        "POST",
        &format!("/models/{model}:generateContent"),
        &[("Content-Type", "application/json")],
        Some(&body.to_string()),
        ask_timeout(),
    )?;
    Ok((answer_of(answered)?, scrubbed))
}

/// Submit one provider batch: the wrapped snake_case body the guide shows, each request keyed.
/// The reply is a long-running operation, and its `name` is the batch id.
pub fn submit(wire: &Wire, model: &str, items: &[(String, Value)]) -> Result<String, Failure> {
    let requests: Vec<Value> = items
        .iter()
        .map(|(key, body)| json!({ "request": body, "metadata": { "key": key } }))
        .collect();
    let body = json!({
        "batch": {
            "display_name": format!("mediacaption-{}", crate::db::now()),
            "input_config": { "requests": { "requests": requests } },
        },
    });
    let answered = wire.send(
        "POST",
        &format!("/models/{model}:batchGenerateContent"),
        &[("Content-Type", "application/json")],
        Some(&body.to_string()),
        crate::dialect::WIRE_TIMEOUT,
    )?;
    answered["name"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Failure::transient(format!("the batch reply carries no name: {answered}")))
}

/// One listing of the provider's batches, paged until every id in `ours` was seen or the pages
/// run out. The operation contract decides: `done` false is running, `done` true has ended, and a
/// batch in no page is gone. `metadata.state` is never depended on.
pub fn list(wire: &Wire, ours: &[String]) -> Result<Vec<(String, News)>, Failure> {
    let mut news: Vec<(String, News)> = Vec::new();
    let mut token = String::new();
    loop {
        let path = if token.is_empty() {
            "/batches?pageSize=100".to_owned()
        } else {
            format!("/batches?pageSize=100&pageToken={token}")
        };
        let page = wire.send("GET", &path, &[], None, crate::dialect::WIRE_TIMEOUT)?;
        for op in page["operations"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let Some(name) = op["name"].as_str() else {
                continue;
            };
            if !ours.iter().any(|id| id == name) {
                continue;
            }
            let ended = op["done"].as_bool().unwrap_or(false);
            news.push((
                name.to_owned(),
                if ended { News::Ended } else { News::Running },
            ));
        }
        if news.len() == ours.len() {
            break;
        }
        match page["nextPageToken"].as_str() {
            Some(next) if !next.is_empty() => token = next.to_owned(),
            _ => break,
        }
    }
    for id in ours {
        if !news.iter().any(|(name, _)| name == id) {
            news.push((id.clone(), News::Gone));
        }
    }
    Ok(news)
}

/// Fetch one ended batch's results: read the operation, and match each inlined response to its
/// request's key.
pub fn results(wire: &Wire, id: &str) -> Result<Collected, Failure> {
    let op = wire.send(
        "GET",
        &format!("/{id}"),
        &[],
        None,
        crate::dialect::WIRE_TIMEOUT,
    )?;
    if !op["done"].as_bool().unwrap_or(false) {
        return Err(Failure::transient("the batch has not ended after all"));
    }
    if let Some(error) = op.get("error").filter(|e| !e.is_null()) {
        let said = error["message"].as_str().unwrap_or("no message");
        return Ok(Collected::Refused(said.to_owned()));
    }
    // The reference nests the entries under `response.inlinedResponses.inlinedResponses`; the
    // guide abbreviates one level. Read whichever is the array.
    let entries = [
        &op["response"]["inlinedResponses"]["inlinedResponses"],
        &op["response"]["inlinedResponses"],
        &op["response"]["output"]["inlinedResponses"]["inlinedResponses"],
    ]
    .into_iter()
    .find_map(Value::as_array)
    .cloned()
    .unwrap_or_default();

    let mut items = Vec::new();
    for entry in entries {
        let Some(key) = entry["metadata"]["key"].as_str().map(str::to_owned) else {
            continue;
        };
        let outcome = if let Some(error) = entry.get("error").filter(|e| !e.is_null()) {
            // A google.rpc.Status: RESOURCE_EXHAUSTED (8), INTERNAL (13) and UNAVAILABLE (14) are
            // worth another try; the rest is this item, with this model.
            let code = error["code"].as_i64().unwrap_or(0);
            let said = error["message"].as_str().unwrap_or("no message").to_owned();
            Err(Failure {
                class: if matches!(code, 8 | 13 | 14) {
                    "transient"
                } else {
                    "rejected"
                },
                message: said,
                body: None,
            })
        } else if entry.get("response").is_some_and(|r| !r.is_null()) {
            answer_of(entry["response"].clone())
        } else {
            Err(Failure::transient("the provider did not answer this item"))
        };
        items.push(ItemResult { key, outcome });
    }
    Ok(Collected::Items(items))
}
