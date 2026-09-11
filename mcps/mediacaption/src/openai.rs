//! The openai dialect: JSON in the shapes the reference gives, plus the multipart upload and the
//! JSONL that its batch API wants.
//!
//! Checked against https://developers.openai.com/api/docs/guides/batch on 2026-08-24. An input
//! file goes up as multipart with `purpose=batch`, one JSONL line per item keyed by `custom_id`;
//! the batch names the file and a `24h` window; the results come back as JSONL from the output
//! and error files, which an expired batch still has for what it finished.

use mcp::{Value, json};

use crate::dialect::{Answer, Collected, Failure, ItemResult, News, Wire, ask_timeout, base64_of};
use crate::prepare::Part;

/// One item's request body, and the same body with each media part replaced by `{"part": name}`.
/// The parts go first and the prompt last; the answer is capped so a runaway model is cut, and a
/// cut answer is then refused as no caption.
pub fn request(
    dir: &std::path::Path,
    parts: &[Part],
    prompt: &str,
    model: &str,
) -> Result<(Value, Value), Failure> {
    let mut wire = Vec::new();
    let mut scrubbed = Vec::new();
    for part in parts {
        if let Some(label) = &part.label {
            wire.push(json!({ "type": "text", "text": label }));
            scrubbed.push(json!({ "type": "text", "text": label }));
        }
        let data = base64_of(dir, part)?;
        wire.push(match part.mime {
            "audio/mpeg" => json!({
                "type": "input_audio",
                "input_audio": { "data": data, "format": "mp3" },
            }),
            "application/pdf" => json!({
                "type": "file",
                "file": {
                    "filename": part.name,
                    "file_data": format!("data:application/pdf;base64,{data}"),
                },
            }),
            _ => json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{};base64,{data}", part.mime) },
            }),
        });
        scrubbed.push(json!({ "part": part.name }));
    }
    wire.push(json!({ "type": "text", "text": prompt }));
    scrubbed.push(json!({ "type": "text", "text": prompt }));
    let body = |content: Vec<Value>| {
        json!({
            "model": model,
            "messages": [{ "role": "user", "content": content }],
            "max_completion_tokens": 16000,
        })
    };
    Ok((body(wire), body(scrubbed)))
}

/// Read one chat completion into an answer. `length` means the answer was cut short, and a cut
/// answer is not a caption; a refusal is not one either, however it arrives.
fn answer_of(response: Value) -> Result<Answer, Failure> {
    let choice = &response["choices"][0];
    if choice["finish_reason"] == "length" {
        return Err(Failure::rejected("the answer was cut at 16000 tokens"));
    }
    // The two typed refusals this dialect has: the filter stopped the answer, or the model
    // declined in the field made for it. Neither needs the model to have been told anything.
    if choice["finish_reason"] == "content_filter" {
        return Err(Failure::rejected("refused by the provider's content filter").about(response));
    }
    if let Some(refused) = choice["message"]["refusal"].as_str()
        && !refused.trim().is_empty()
    {
        let why = format!("refused in the model's `refusal` field: {refused}");
        return Err(Failure::rejected(why).about(response));
    }
    let caption = choice["message"]["content"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    if caption.trim().is_empty() {
        return Err(Failure::rejected("the model answered nothing"));
    }
    // And the untyped one, which only the prompt can arrange.
    if let Some(why) = crate::dialect::declared_refusal(&caption) {
        let said = format!("refused by the model, which said so with `CANNOT_DESCRIBE:`: {why}");
        return Err(Failure::rejected(said).about(response));
    }
    Ok(Answer {
        caption,
        model_version: response["model"].as_str().map(str::to_owned),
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
    let (body, scrubbed) = request(dir, parts, prompt, model)?;
    let answered = wire.send(
        "POST",
        "/chat/completions",
        &[("Content-Type", "application/json")],
        Some(&body.to_string()),
        ask_timeout(),
    )?;
    Ok((answer_of(answered)?, scrubbed))
}

/// Submit one provider batch: upload the JSONL as a file with `purpose=batch`, then open the
/// batch over it. The reply's `id` is the batch id.
pub fn submit(wire: &Wire, items: &[(String, Value)]) -> Result<String, Failure> {
    let mut lines = String::new();
    for (key, body) in items {
        lines.push_str(
            &json!({
                "custom_id": key,
                "method": "POST",
                "url": "/v1/chat/completions",
                "body": body,
            })
            .to_string(),
        );
        lines.push('\n');
    }
    // Multipart is a string body with its boundary header; JSONL and base64 are ASCII, so no
    // escaping is needed, only a boundary that cannot appear in JSON.
    let boundary = "mcp-mediacaption-4f9a1c";
    let upload = format!(
        "--{boundary}\r\n\
         Content-Disposition: form-data; name=\"purpose\"\r\n\r\n\
         batch\r\n\
         --{boundary}\r\n\
         Content-Disposition: form-data; name=\"file\"; filename=\"batch.jsonl\"\r\n\
         Content-Type: application/jsonl\r\n\r\n\
         {lines}\r\n\
         --{boundary}--\r\n"
    );
    let filed = wire.send(
        "POST",
        "/files",
        &[(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        )],
        Some(&upload),
        crate::dialect::WIRE_TIMEOUT,
    )?;
    let file = filed["id"]
        .as_str()
        .ok_or_else(|| Failure::transient(format!("the upload reply carries no id: {filed}")))?;

    let opened = wire.send(
        "POST",
        "/batches",
        &[("Content-Type", "application/json")],
        Some(
            &json!({
                "input_file_id": file,
                "endpoint": "/v1/chat/completions",
                "completion_window": "24h",
            })
            .to_string(),
        ),
        crate::dialect::WIRE_TIMEOUT,
    )?;
    opened["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| Failure::transient(format!("the batch reply carries no id: {opened}")))
}

/// The statuses that mean a batch has ended. Anything else keeps it open; a word not in the
/// documentation is reported so a person can see it, and treated as still running.
const ENDED: &[&str] = &["completed", "expired", "cancelled", "failed"];
const RUNNING: &[&str] = &["validating", "in_progress", "finalizing", "cancelling"];

/// One listing of the provider's batches, 100 per page, newest first, until every id in `ours`
/// was seen or the pages run out. A batch in no page is gone.
pub fn list(wire: &Wire, ours: &[String]) -> Result<Vec<(String, News)>, Failure> {
    let mut news: Vec<(String, News)> = Vec::new();
    let mut after = String::new();
    loop {
        let path = if after.is_empty() {
            "/batches?limit=100".to_owned()
        } else {
            format!("/batches?limit=100&after={after}")
        };
        let page = wire.send("GET", &path, &[], None, crate::dialect::WIRE_TIMEOUT)?;
        let entries = page["data"].as_array().cloned().unwrap_or_default();
        for batch in &entries {
            let Some(id) = batch["id"].as_str() else {
                continue;
            };
            if !ours.iter().any(|ours| ours == id) {
                continue;
            }
            let status = batch["status"].as_str().unwrap_or("");
            let word = if ENDED.contains(&status) {
                News::Ended
            } else if RUNNING.contains(&status) {
                News::Running
            } else {
                News::Puzzling(status.to_owned())
            };
            news.push((id.to_owned(), word));
        }
        if news.len() == ours.len() || !page["has_more"].as_bool().unwrap_or(false) {
            break;
        }
        match entries.last().and_then(|batch| batch["id"].as_str()) {
            Some(last) => after = last.to_owned(),
            None => break,
        }
    }
    for id in ours {
        if !news.iter().any(|(seen, _)| seen == id) {
            news.push((id.clone(), News::Gone));
        }
    }
    Ok(news)
}

/// Fetch one ended batch's results: the batch object names the output and error files, and each
/// is JSONL keyed by `custom_id`. A file id that is absent means that file has nothing in it,
/// and an expired batch is still read for what it finished.
pub fn results(wire: &Wire, id: &str) -> Result<Collected, Failure> {
    let batch = wire.send(
        "GET",
        &format!("/batches/{id}"),
        &[],
        None,
        crate::dialect::WIRE_TIMEOUT,
    )?;
    if batch["status"] == "failed" {
        let said = batch["errors"]["data"][0]["message"]
            .as_str()
            .unwrap_or("the provider refused the batch");
        return Ok(Collected::Refused(said.to_owned()));
    }

    let mut items = Vec::new();
    if let Some(output) = batch["output_file_id"].as_str() {
        let lines = wire.send_text(
            "GET",
            &format!("/files/{output}/content"),
            &[],
            None,
            crate::dialect::WIRE_TIMEOUT,
        )?;
        for line in lines.lines().filter(|line| !line.trim().is_empty()) {
            let Ok(entry) = mcp::serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(key) = entry["custom_id"].as_str().map(str::to_owned) else {
                continue;
            };
            let status = entry["response"]["status_code"].as_u64().unwrap_or(200);
            let outcome = if status == 200 {
                answer_of(entry["response"]["body"].clone())
            } else {
                let said = entry["response"]["body"]["error"]["message"]
                    .as_str()
                    .unwrap_or("no message");
                Err(Failure {
                    class: if matches!(status, 429 | 500..=599) {
                        "transient"
                    } else {
                        "rejected"
                    },
                    message: format!("HTTP {status}: {said}"),
                    body: None,
                })
            };
            items.push(ItemResult { key, outcome });
        }
    }
    if let Some(errors) = batch["error_file_id"].as_str() {
        let lines = wire.send_text(
            "GET",
            &format!("/files/{errors}/content"),
            &[],
            None,
            crate::dialect::WIRE_TIMEOUT,
        )?;
        for line in lines.lines().filter(|line| !line.trim().is_empty()) {
            let Ok(entry) = mcp::serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(key) = entry["custom_id"].as_str().map(str::to_owned) else {
                continue;
            };
            let said = entry["error"]["message"]
                .as_str()
                .or(entry["response"]["body"]["error"]["message"].as_str())
                .unwrap_or("no message");
            items.push(ItemResult {
                key,
                outcome: Err(Failure::rejected(said.to_owned())),
            });
        }
    }
    Ok(Collected::Items(items))
}
