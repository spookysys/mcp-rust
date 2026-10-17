//! The Teamup API: JSON over HTTPS with an API key, addressed by calendar key.
//!
//! Every request carries the developer's key as a `Teamup-Token` header, and addresses one calendar by
//! its key or identifier in the path. There is no client library and nothing is generated: the calls
//! this backend makes are these five, and the answer bodies are read defensively where Teamup's schema
//! allows fields a key's permission level may leave out.
//!
//! One [`Teamup`] holds the API key and one kept connection. The key lasts as long as the person says
//! it does in Teamup's dashboard, so there is no refresh here: a refused key is an error that names
//! where to set a new one.

use mcp::Value;
use net::http::{Client, Response, Url, encode};

const ROOT: &str = "https://api.teamup.com";

/// A connection to Teamup, carrying the API key every request must show.
pub struct Teamup {
    client: Client,
    token: String,
}

impl Teamup {
    pub fn new(token: &str) -> Result<Teamup, String> {
        Ok(Teamup {
            client: Client::bare(&Url::parse(ROOT)?),
            token: token.to_owned(),
        })
    }

    /// One calendar's name, and the sub-calendars its events belong to.
    ///
    /// Teamup splits a calendar into named sub-calendars - the coloured rows of its web view - and an
    /// event names which of them it sits in, so a listing needs both halves.
    pub fn configuration(&mut self, key: &str) -> Result<Value, String> {
        self.call("GET", &format!("/{key}/configuration"), None)
    }

    /// The events between two days, which Teamup already puts in order, with every instance of a
    /// repeating event expanded.
    pub fn events(&mut self, key: &str, from: &str, to: &str, zone: &str) -> Result<Value, String> {
        self.call(
            "GET",
            &format!(
                "/{key}/events?startDate={from}&endDate={to}&tz={}",
                encode(zone)
            ),
            None,
        )
    }

    /// One event, by its id.
    pub fn event(&mut self, key: &str, id: &str) -> Result<Value, String> {
        self.call("GET", &format!("/{key}/events/{id}"), None)
    }

    /// Create one event. The body is what the tool built; `notes` is markdown, so the call says so.
    pub fn create(&mut self, key: &str, body: &Value) -> Result<Value, String> {
        self.call(
            "POST",
            &format!("/{key}/events?inputFormat=markdown"),
            Some(body),
        )
    }

    /// Replace one event. Teamup reads a PUT as the whole event, so a change is written by reading
    /// first and putting back what was there with the fields the caller named on top.
    pub fn update(&mut self, key: &str, id: &str, body: &Value) -> Result<Value, String> {
        self.call(
            "PUT",
            &format!("/{key}/events/{id}?inputFormat=markdown"),
            Some(body),
        )
    }

    /// Remove one event by its id.
    pub fn delete(&mut self, key: &str, id: &str) -> Result<Value, String> {
        self.call("DELETE", &format!("/{key}/events/{id}"), None)
    }

    fn call(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let url = Url::parse(&format!("{ROOT}{path}"))?;
        let mut headers = vec![("Teamup-Token", self.token.as_str())];
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        let body = body.map(|body| body.to_string());
        let response = self
            .client
            .request(method, &url, &headers, body.as_deref())?;
        answer(&response)
    }
}

/// A successful call's JSON body, or what Teamup said was wrong.
///
/// The messages name the fix rather than the status code, because the person who reads one is setting
/// the daemon up or reading a calendar, not debugging HTTP.
fn answer(response: &Response) -> Result<Value, String> {
    let text = response.text();
    let said = match serde_json::from_str::<Value>(&text) {
        Ok(value) => value,
        Err(_) => {
            return Err(format!(
                "Teamup answered {}: {}",
                response.status,
                first_line(&text)
            ));
        }
    };
    if response.ok() {
        return Ok(said);
    }
    let reason = |pointer: &str| {
        said.pointer(pointer)
            .and_then(Value::as_str)
            .unwrap_or("Teamup gave no reason")
            .to_owned()
    };
    Err(match response.status {
        400 => format!(
            "Teamup refused the request as it stands: {}",
            reason("/error/message")
        ),
        401 => format!(
            "Teamup rejected the API key: {}. Check it on the Teamup page in Cockpit; a key that was \
             removed there keeps failing here until a new one is set.",
            reason("/error/message")
        ),
        403 => format!(
            "Teamup refused, saying: {}. The calendar key's access level does not allow this; make a \
             link with a higher permission in Settings, then Sharing.",
            reason("/error/message")
        ),
        404 => format!(
            "Teamup found nothing there: {}. A calendar key comes from `list_calendars`, and an event \
             id from the tool that listed it.",
            reason("/error/message")
        ),
        429 => {
            "Teamup is limiting this API key: too many requests in a short time. Try again in a \
                minute."
                .to_owned()
        }
        status => format!("Teamup answered {status}: {}", reason("/error/message")),
    })
}

/// The start of a body that was supposed to be JSON, short enough to read in an error message.
fn first_line(text: &str) -> String {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A body that is not JSON is an error that names the status and shows a start of the body, never
    /// a panic and never an empty message.
    #[test]
    fn a_body_that_is_not_json_still_says_what_happened() {
        let response = Response {
            status: 500,
            headers: vec![],
            body: b"<html>oops</html>".to_vec(),
        };
        let said = answer(&response).expect_err("a refusal");
        assert!(said.contains("500"), "{said}");
        assert!(said.contains("<html>oops</html>"), "{said}");
    }
}
