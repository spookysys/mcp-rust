//! What the two dialects share: the wire, the key header, the failure classes, and the retry rule.
//!
//! A dialect turns prepared parts into one provider's JSON and reads the answer back; `gemini.rs`
//! and `openai.rs` are shape and nothing else. This file owns the part they share: building the
//! URL from the provider's base, sending one request with the key header, classifying what went
//! wrong into the three classes of the README, and the narrow retry that never risks paying twice.

use std::time::{Duration, Instant};

use mcp::{Value, journal};
use net::http::{Client, Url};

use crate::prepare::Part;
use crate::settings::Provider;

/// The two wire formats a provider can speak.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dialect {
    Gemini,
    OpenAi,
}

impl Dialect {
    pub fn parse(name: &str) -> Result<Dialect, String> {
        match name {
            "gemini" => Ok(Dialect::Gemini),
            "openai" => Ok(Dialect::OpenAi),
            _ => Err(format!("`{name}` is not a dialect")),
        }
    }
}

/// Why a step against the provider failed: one of the three classes of the README, and the
/// provider's own words.
#[derive(Debug, Clone)]
pub struct Failure {
    /// `transient`, `blocked`, or `rejected`.
    pub class: &'static str,
    pub message: String,
    /// The provider's own answer, where there was one worth keeping. A refusal is the case that
    /// wants it: the message says what was made of the answer, and this is the answer itself, so
    /// `inspect` can show what a model actually sent when it declined. Kept on the failed row for
    /// the same reason a successful one keeps its response.
    pub body: Option<Value>,
}

impl Failure {
    pub fn transient(message: impl Into<String>) -> Failure {
        Failure {
            class: "transient",
            message: message.into(),
            body: None,
        }
    }

    pub fn rejected(message: impl Into<String>) -> Failure {
        Failure {
            class: "rejected",
            message: message.into(),
            body: None,
        }
    }

    /// The provider's answer, kept with the failure.
    pub fn about(mut self, body: Value) -> Failure {
        self.body = Some(body);
        self
    }
}

/// Classify an HTTP status the provider answered.
fn class_of(status: u16) -> &'static str {
    match status {
        408 | 429 | 500..=504 | 529 => "transient",
        401..=404 => "blocked",
        _ => "rejected",
    }
}

/// A finished caption from the provider: the text, who really ran it, and the raw answer for the
/// record.
#[derive(Debug)]
pub struct Answer {
    pub caption: String,
    pub model_version: Option<String>,
    pub response: Value,
}

/// What a model is told to answer when it will not describe a file, and what this looks for.
///
/// A model that declines on policy usually says so in prose, with `finish_reason: stop` and no
/// field anywhere to say what happened - a real refusal here read "I can't fulfill this request, as
/// this image depicts explicit adult content", carrying nothing a machine could act on. Stored as a
/// caption, that sentence becomes the file's permanent record, is served as a hit ever after, and
/// counts as a successful ask.
///
/// Matching such prose is not the answer: refusals are phrased a thousand ways, and content that
/// merely looks like one would be thrown away. So the prompt gives the refusal a place to declare
/// itself, and this matches only that token. A provider with a typed signal - `content_filter`, a
/// `refusal` field, Gemini's `SAFETY` - is caught by the dialect instead, and needs no cooperation
/// from the model at all.
pub const CANNOT: &str = "CANNOT_DESCRIBE:";

/// The refusal in an answer's text, if the model declared one. The reason is whatever follows the
/// token, or the whole line when it said nothing more.
pub fn declared_refusal(caption: &str) -> Option<String> {
    let rest = caption.trim_start().strip_prefix(CANNOT)?.trim();
    Some(if rest.is_empty() {
        "the model would not describe this file and gave no reason".to_owned()
    } else {
        rest.to_owned()
    })
}

/// What one listing says about one of our batches.
#[derive(Debug, PartialEq, Eq)]
pub enum News {
    Running,
    Ended,
    /// In none of the listing's pages: the provider no longer knows it.
    Gone,
    /// A status word the documentation does not have. Treated as still running, and carried so a
    /// person can see the word.
    Puzzling(String),
}

/// One item's outcome inside a collected batch, keyed as it was submitted (`<kind>/<sha256>`).
pub struct ItemResult {
    pub key: String,
    pub outcome: Result<Answer, Failure>,
}

/// What fetching one ended batch gives: its items, or the provider's refusal of the whole batch.
pub enum Collected {
    Items(Vec<ItemResult>),
    Refused(String),
}

/// The provider to talk to: its settings row and its key, read once per call.
pub struct Wire {
    pub provider: Provider,
    pub dialect: Dialect,
    key: Option<String>,
}

impl Wire {
    /// Ready the wire: parse the dialect and fetch the key from the keyring. A keyring that will
    /// not answer is `blocked`, with its own words.
    pub fn open(provider: &Provider) -> Result<Wire, Failure> {
        let dialect = Dialect::parse(&provider.dialect).map_err(|e| Failure {
            class: "blocked",
            message: e,
            body: None,
        })?;
        let key =
            mcp::secret::lookup(crate::settings::SERVICE, &provider.provider).map_err(|e| {
                Failure {
                    class: "blocked",
                    message: format!("the keyring could not be asked: {e}"),
                    body: None,
                }
            })?;
        Ok(Wire {
            provider: provider.clone(),
            dialect,
            key,
        })
    }

    /// The dialect's key header, or none for a provider without a key.
    fn key_header(&self) -> Option<(&'static str, String)> {
        let key = self.key.as_ref()?;
        Some(match self.dialect {
            Dialect::Gemini => ("x-goog-api-key", key.clone()),
            Dialect::OpenAi => ("Authorization", format!("Bearer {key}")),
        })
    }

    /// The provider's base with the dialect's path appended. Never `Url::join`, which would drop
    /// a base path such as `/v1beta`.
    pub fn url(&self, path: &str) -> Result<Url, Failure> {
        let mut base = Url::parse(&self.provider.url).map_err(|e| Failure {
            class: "blocked",
            message: format!("the provider's URL does not parse: {e}"),
            body: None,
        })?;
        let mut whole = base.path.trim_end_matches('/').to_owned();
        whole.push_str(path);
        base.path = whole;
        Ok(base)
    }

    /// Send one request and read the whole answer as JSON.
    pub fn send(
        &self,
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: Option<&str>,
        read: Duration,
    ) -> Result<Value, Failure> {
        let answered = self.exchange(method, path, extra, body, read)?;
        mcp::serde_json::from_str(&answered).map_err(|e| Failure {
            class: "transient",
            message: format!("the provider answered something that is not JSON: {e}"),
            body: None,
        })
    }

    /// Send one request and read the whole answer as text, for the JSONL files.
    pub fn send_text(
        &self,
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: Option<&str>,
        read: Duration,
    ) -> Result<String, Failure> {
        self.exchange(method, path, extra, body, read)
    }

    /// One exchange, with the retry rule of the README: up to three attempts with waits of 2 s
    /// and 8 s, and only for a failure before the body was written or a 429/5xx that arrived
    /// within 30 s. Anything else is reported at once, because the provider may already have the
    /// request. A 2xx comes back as its body.
    fn exchange(
        &self,
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: Option<&str>,
        read: Duration,
    ) -> Result<String, Failure> {
        let url = self.url(path)?;
        let key = self.key_header();
        let mut waits = [Duration::from_secs(2), Duration::from_secs(8)].into_iter();
        loop {
            let mut client = Client::bare(&url).patient(read);
            let mut headers: Vec<(&str, &str)> = extra.to_vec();
            if let Some((name, value)) = &key {
                headers.push((name, value));
            }
            let began = Instant::now();
            journal::trace!("{method} {} timeout={}s", url.text(), read.as_secs());
            let outcome = client.request(method, &url, &headers, body);
            let quick = began.elapsed() < Duration::from_secs(30);

            let failure = match outcome {
                Ok(response) if response.ok() => return Ok(response.text().into_owned()),
                Ok(response) => {
                    let said: Value =
                        mcp::serde_json::from_str(&response.text()).unwrap_or(Value::Null);
                    let their_words = said["error"]["message"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            let body = response.text();
                            let text = body.trim();
                            let mut short = text.chars().take(200).collect::<String>();
                            if short.is_empty() {
                                short = "no body".to_owned();
                            }
                            short
                        });
                    let retryable = matches!(response.status, 429 | 500..=599) && quick;
                    (
                        Failure {
                            class: class_of(response.status),
                            message: format!("HTTP {}: {their_words}", response.status),
                            body: None,
                        },
                        retryable,
                    )
                        .into()
                }
                Err(e) => (Failure::transient(e.message.clone()), !e.sent).into(),
            };
            let Wrapped(failure, retryable) = failure;
            match waits.next() {
                Some(wait) if retryable => {
                    journal::debug!(
                        "retry {method} {path} in {}s after: {}",
                        wait.as_secs(),
                        failure.message
                    );
                    std::thread::sleep(wait);
                }
                _ => return Err(failure),
            }
        }
    }
}

/// A failure and whether the retry rule allows another attempt, so the `match` above stays flat.
struct Wrapped(Failure, bool);

impl From<(Failure, bool)> for Wrapped {
    fn from((failure, retryable): (Failure, bool)) -> Wrapped {
        Wrapped(failure, retryable)
    }
}

/// The wire parts and the scrubbed record: each media part as the dialect sends it, and the same
/// request with every `data` replaced by `{"part": "<name>"}`, so the stored record is kilobytes.
pub fn base64_of(dir: &std::path::Path, part: &Part) -> Result<String, Failure> {
    let bytes = std::fs::read(dir.join(&part.name)).map_err(|e| Failure {
        class: "transient",
        message: format!("cannot read the prepared part {}: {e}", part.name),
        body: None,
    })?;
    Ok(net::b64::encode(&bytes))
}

/// How long an interactive ask may take: a long recording takes the model a while. The environment
/// override exists for the tests, which hold a fake provider's answer without waiting ten minutes.
pub fn ask_timeout() -> Duration {
    std::env::var("MEDIACAPTION_ASK_TIMEOUT_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(600))
}

/// How long a submit, a poll, or a collect may take after its body is sent.
pub const WIRE_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(test)]
mod tests {
    use super::*;

    /// The one URL mistake the spec calls out: a join must not drop `/v1beta`.
    #[test]
    fn the_dialect_path_lands_after_the_base_path() {
        let wire = Wire {
            provider: Provider {
                provider: "G".to_owned(),
                dialect: "gemini".to_owned(),
                url: "https://generativelanguage.googleapis.com/v1beta".to_owned(),
                synchronous_models: vec![],
                batch_models: vec![],
            },
            dialect: Dialect::Gemini,
            key: None,
        };
        assert_eq!(
            wire.url("/models/m:generateContent").expect("a url").text(),
            "https://generativelanguage.googleapis.com/v1beta/models/m:generateContent"
        );
    }

    #[test]
    fn statuses_fall_into_the_three_classes() {
        assert_eq!(class_of(503), "transient");
        assert_eq!(class_of(429), "transient");
        assert_eq!(class_of(401), "blocked");
        assert_eq!(class_of(404), "blocked");
        assert_eq!(class_of(400), "rejected");
        assert_eq!(class_of(413), "rejected");
    }
}
