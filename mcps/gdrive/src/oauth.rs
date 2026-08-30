//! Getting an access token Google will accept, as a service account.
//!
//! Google's APIs want `Authorization: Bearer <access token>`, and one lasts about an hour. Behind it
//! is a key that does not expire and that nobody has to re-authorise, which is the whole reason this
//! backend acts as a service account and not as a person.
//!
//! A person's own account was the other way, and it is gone. Google calls a Drive scope restricted,
//! so an OAuth app in testing gets a refresh token that stops working after seven days, and leaving
//! testing needs verification and a security review. That is not a choice worth offering: it is a
//! trap with instructions attached. A service account has no consent screen, so none of that applies
//! to it, and it reaches exactly what has been shared with its address.
//!
//! This is the JWT bearer flow. We make a claim about who we are and what we want, sign it with the
//! account's private key, and Google hands back a token. There is nothing to renew.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Command, Stdio};

use mcp::Value;
use net::Stamp;
use net::b64;
use net::http::{Client, Url, encode};

/// Where Google exchanges a refresh token for an access token.
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// What this daemon asks for: Drive, and Sheets.
///
/// Drive in full rather than read-only, because the tools that move a file, rename one, or put one in
/// the bin cannot work without it. That is a restricted scope, and for a person's own account it
/// would mean verification; for a service account it means nothing, because there is no consent
/// screen to verify. The account still reaches only what has been shared with its address, so what
/// widens here is what it may do to those files, not which files it sees.
pub const SCOPES: &str =
    "https://www.googleapis.com/auth/drive https://www.googleapis.com/auth/spreadsheets";

/// An access token, and how many seconds Google says it is good for.
pub struct Token {
    pub value: String,
    pub lasts: u64,
}

/// Get an access token as a service account.
///
/// This is the JWT bearer flow: we make a claim about who we are and what we want, sign it with the
/// account's private key, and Google hands back an access token. There is no refresh token and nothing
/// to renew, because the key itself is the lasting credential.
pub fn service_token(email: &str, key: &str) -> Result<Token, String> {
    let now = Stamp::now().unix();
    let header = url64(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = url64(json_claims(email, now).as_bytes());
    let signed = format!("{header}.{claims}");
    let jwt = format!("{signed}.{}", url64(&sign(key, signed.as_bytes())?));

    let url = Url::parse(TOKEN_URL)?;
    let body = format!(
        "grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer&assertion={}",
        encode(&jwt)
    );
    let response = Client::with_auth(&url, "").request(
        "POST",
        &url,
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Some(&body),
    )?;

    let said: Value = serde_json::from_str(&response.text())
        .map_err(|e| format!("Google's answer to the token request is not JSON: {e}"))?;
    if !response.ok() {
        return Err(service_refusal(&said, response.status));
    }
    let value = said
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or("Google's token answer carries no `access_token`")?;
    Ok(Token {
        value: value.to_owned(),
        lasts: said
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(3600),
    })
}

/// What the signed claim says: who is asking, for what, of whom, and for how long.
fn json_claims(email: &str, now: i64) -> String {
    // An hour is Google's maximum for this claim, and the token it returns lasts about as long, so
    // asking for less would only mean signing more often.
    mcp::json!({
        "iss": email,
        "scope": SCOPES,
        "aud": TOKEN_URL,
        "iat": now,
        "exp": now + 3600,
    })
    .to_string()
}

/// Base64 as a JWT spells it: the URL alphabet, and no padding.
fn url64(bytes: &[u8]) -> String {
    b64::encode(bytes)
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_owned()
}

/// Sign `data` with the account's RSA key, through `openssl`.
///
/// RS256 needs an RSA signature, and this workspace builds no crypto library that exposes one:
/// `rustls` signs inside a handshake and does not lend the primitive out. `openssl` is on every
/// machine that has a Linux desktop, and this is the same trade `mcp::secret` makes when it reaches
/// the keyring through `secret-tool`.
///
/// The key is written to a file because `openssl` reads it from a path and standard input is carrying
/// the data. It goes in `$XDG_RUNTIME_DIR`, which is memory-backed and `0700` for this user alone,
/// with `0600` on the file, and it is removed as soon as `openssl` has finished with it. Handing the
/// key on a command line was never an option: `/proc` shows an argument list to every process of this
/// user.
fn sign(key: &str, data: &[u8]) -> Result<Vec<u8>, String> {
    let path = mcp::xdg::runtime()?.join(format!("mcp-gdrive-signing-{}.pem", std::process::id()));
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("cannot write the signing key to {}: {e}", path.display()))?;
        file.write_all(key.as_bytes())
            .map_err(|e| format!("cannot write the signing key: {e}"))?;
    }

    let signed = (|| -> Result<Vec<u8>, String> {
        let mut openssl = Command::new("openssl")
            .args(["dgst", "-sha256", "-sign"])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run openssl, which signs the request to Google: {e}"))?;
        openssl
            .stdin
            .take()
            .ok_or("openssl took no input")?
            .write_all(data)
            .map_err(|e| format!("cannot hand openssl what to sign: {e}"))?;
        let done = openssl
            .wait_with_output()
            .map_err(|e| format!("openssl did not finish: {e}"))?;
        if !done.status.success() {
            return Err(format!(
                "openssl could not sign with that key: {}",
                String::from_utf8_lossy(&done.stderr).trim()
            ));
        }
        Ok(done.stdout)
    })();

    // Removed whether the signing worked or not, so a failure never leaves the key behind.
    let _ = std::fs::remove_file(&path);
    signed
}

/// What to tell the person about a service account Google would not accept.
fn service_refusal(said: &Value, status: u16) -> String {
    let code = said.get("error").and_then(Value::as_str).unwrap_or("");
    let detail = said
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or("Google gave no reason");
    match code {
        "invalid_grant" => format!(
            "Google will not accept this service account: {detail}. The usual causes are a key that              has been deleted, or a clock on this machine that is minutes out, because the signed              claim carries the time."
        ),
        "invalid_client" => format!(
            "Google does not know this service account: {detail}. Check the address and the key came              from the same account."
        ),
        "" => format!("Google refused the service account with {status}: {detail}"),
        other => format!("Google refused the service account: {other}, {detail}"),
    }
}
