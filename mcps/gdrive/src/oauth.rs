//! Getting an access token Google will accept, and the one flow that produces the token behind it.
//!
//! Google's APIs want `Authorization: Bearer <access token>`, and one lasts about an hour. The lasting
//! credential is a refresh token, which a person authorises once in a browser. [`refresh`] is the
//! exchange between the two: one POST, one JSON answer.
//!
//! **A refresh token here stops working after seven days, and nothing can be done about it.** Google
//! calls a Drive scope restricted, an app in testing gets a seven-day token, and leaving testing needs
//! verification and a third-party security assessment. That was measured rather than assumed: a silent
//! re-authorisation with `prompt=none` was tried against a fresh grant, with and without a login hint
//! and with and without offline access, and Google answered `interaction_required` every time. So the
//! person really does have to press a button each week, and the whole of [`authorise`] exists to make
//! that press as short as possible.
//!
//! A service account was the other way round: nothing to renew, but it reaches only what has been
//! shared with its address, and Google does not allow the root of a person's Drive to be shared. That
//! is why it is gone.

use std::io::Write;

use mcp::Value;
use net::http::{Client, Url, encode};

/// Where Google exchanges a code or a refresh token for an access token.
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// Where a person is sent to say yes.
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";

/// What this daemon asks for: Drive, and Sheets.
///
/// Drive in full rather than read-only, because the tools that move, rename or bin a file cannot work
/// without it. Both are what Google calls restricted, which is what puts the seven-day clock on the
/// token; asking for less would not lift it, because `drive.readonly` is restricted too.
pub const SCOPES: &str =
    "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/spreadsheets";

/// An access token, and how many seconds Google says it is good for.
pub struct Token {
    pub value: String,
    pub lasts: u64,
}

/// Where to send a person to say yes, for a listener waiting on `port`.
///
/// `prompt=consent` is not politeness: without it Google returns a code that exchanges to an access
/// token and no refresh token, because it only hands a refresh token over the first time. Asking every
/// time is what makes this work on the second week as well as the first.
pub fn consent_url(client_id: &str, port: u16) -> String {
    format!(
        "{AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&access_type=offline\
         &prompt=consent&scope={}",
        encode(client_id),
        encode(&format!("http://127.0.0.1:{port}")),
        encode(SCOPES),
    )
}

/// Turn the code a person's browser just handed back into a refresh token.
pub fn redeem(
    client_id: &str,
    client_secret: &str,
    code: &str,
    port: u16,
) -> Result<String, String> {
    let body = format!(
        "grant_type=authorization_code&code={}&client_id={}&client_secret={}&redirect_uri={}",
        encode(code),
        encode(client_id),
        encode(client_secret),
        encode(&format!("http://127.0.0.1:{port}")),
    );
    let said = post(&body)?;
    said.get("refresh_token")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            "Google gave a token without a refresh token. That happens when the consent screen is \
             skipped, so the daemon asks for it every time; if you see this, the authorisation was \
             started somewhere other than this daemon."
                .to_owned()
        })
}

/// Exchange the refresh token for an access token.
///
/// The three credentials go in the body, never in the URL: a query string reaches the server's access
/// log, and this one carries the client secret on every call.
pub fn refresh(client_id: &str, client_secret: &str, refresh_token: &str) -> Result<Token, String> {
    let body = format!(
        "grant_type=refresh_token&client_id={}&client_secret={}&refresh_token={}",
        encode(client_id),
        encode(client_secret),
        encode(refresh_token),
    );
    let said = post(&body)?;
    let value = said
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or("Google's token answer carries no `access_token`")?;
    Ok(Token {
        value: value.to_owned(),
        // Google has always sent `expires_in`. If it ever stops, an hour is its documented lifetime,
        // and a wrong guess costs one refused request and one refresh.
        lasts: said
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(3600),
    })
}

/// One form-encoded POST to Google's token endpoint, and what it said.
fn post(body: &str) -> Result<Value, String> {
    let url = Url::parse(TOKEN_URL)?;
    let response = Client::with_auth(&url, "").request(
        "POST",
        &url,
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(body),
    )?;
    let said: Value = serde_json::from_str(&response.text())
        .map_err(|e| format!("Google's answer to the token request is not JSON: {e}"))?;
    if response.ok() {
        return Ok(said);
    }
    Err(explain(&said, response.status))
}

/// What to tell the person about a refusal.
///
/// `invalid_grant` is the one that will actually happen, every seven days, so its message says what to
/// do rather than repeating Google's "Token has been expired or revoked", which does not.
fn explain(said: &Value, status: u16) -> String {
    let code = said.get("error").and_then(Value::as_str).unwrap_or("");
    let detail = said
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or("Google gave no reason");
    match code {
        "invalid_grant" => format!(
            "Google will not accept the saved token: {detail}. This is the seven-day expiry, and it \
             is expected rather than broken. Call `authorise` and open the address it answers with; \
             the person must say yes to Google there. It takes a few seconds."
        ),
        "invalid_client" => format!(
            "Google will not accept the OAuth client: {detail}. Check the id and secret with \
             `set_client` on the Drive page; both come from the same client in the Cloud console."
        ),
        "" => format!("Google refused the request with {status}: {detail}"),
        other => format!("Google refused the request: {other}, {detail}"),
    }
}

/// Write the small page a person's browser lands on once Google has redirected them back.
pub(crate) fn landing(stream: &mut impl Write, worked: bool) {
    let body = if worked {
        "<h1>Authorised</h1><p>You can close this tab. The Drive page in Cockpit is connected.</p>"
    } else {
        "<h1>Not authorised</h1><p>Nothing was granted. You can close this tab and try again.</p>"
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}
