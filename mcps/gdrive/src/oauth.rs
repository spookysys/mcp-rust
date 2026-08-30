//! Turning the refresh token into an access token Google will accept.
//!
//! Google's APIs want `Authorization: Bearer <access token>`, and an access token lasts about an hour.
//! The lasting credential is the refresh token, which the person authorised once and which we keep in
//! the keyring. This module is the one exchange between the two: one POST, one JSON answer.
//!
//! There is no consent flow here. Getting a refresh token the first time needs a browser, a redirect
//! back to this machine, and a person clicking "allow", and that is a second HTTP server inside a
//! daemon that exists to read files. So the person brings a refresh token to the admin door, and the
//! Cockpit page walks them through getting one, because that is where they are standing when they need
//! it. If it becomes the thing people trip over, the flow belongs here, beside this function.

use mcp::Value;
use net::http::{Client, Url, encode};

/// Where Google exchanges a refresh token for an access token.
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// An access token, and how many seconds Google says it is good for.
pub struct Token {
    pub value: String,
    pub lasts: u64,
}

/// Exchange the refresh token for an access token.
///
/// The three credentials go in the body, never in the URL: a query string reaches the server's access
/// log, and this one carries the client secret on every call.
pub fn refresh(client_id: &str, client_secret: &str, refresh_token: &str) -> Result<Token, String> {
    let url = Url::parse(TOKEN_URL)?;
    let body = format!(
        "grant_type=refresh_token&client_id={}&client_secret={}&refresh_token={}",
        encode(client_id),
        encode(client_secret),
        encode(refresh_token),
    );
    let mut client = Client::with_auth(&url, "");
    let response = client.request(
        "POST",
        &url,
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(&body),
    )?;

    let said: Value = serde_json::from_str(&response.text())
        .map_err(|e| format!("Google's answer to the token request is not JSON: {e}"))?;
    if !response.ok() {
        return Err(explain(&said, response.status));
    }

    let value = said
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or("Google's token answer carries no `access_token`")?;
    Ok(Token {
        value: value.to_owned(),
        // Google has always sent `expires_in`. If it ever stops, an hour is its documented lifetime,
        // and the worst a wrong guess costs is one refused request and one refresh.
        lasts: said
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(3600),
    })
}

/// What to tell the person about a refusal.
///
/// `invalid_grant` is the one that will actually happen: a refresh token stops working when the person
/// revokes this app's access, changes their password, or leaves it unused for six months. Google's own
/// wording for it is "Token has been expired or revoked", which does not say what to do about it, so we
/// say that part.
fn explain(said: &Value, status: u16) -> String {
    let code = said.get("error").and_then(Value::as_str).unwrap_or("");
    let detail = said
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or("Google gave no reason");
    match code {
        "invalid_grant" => format!(
            "Google will not accept the refresh token: {detail}. Authorise this app again and give \
             the new refresh token to `set_account` on the admin door."
        ),
        "invalid_client" => format!(
            "Google will not accept the OAuth client: {detail}. Check the client id and secret with \
             `set_client` on the admin door; they come from the same project as the refresh token."
        ),
        "" => format!("Google refused the token request with {status}: {detail}"),
        other => format!("Google refused the token request: {other}, {detail}"),
    }
}
