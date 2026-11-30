//! The two Google APIs this backend speaks: Drive v3 for files, Sheets v4 for cells.
//!
//! Both are JSON over HTTPS with a bearer token, so there is no client library here and nothing is
//! generated. Each method below is one request and one answer. `googleapis`, the library the
//! TypeScript version used for exactly this, is 400 kB of generated code for every Google API there
//! is; we call a few paths of one of them.
//!
//! One [`Google`] holds the access token and a kept connection to each host. The token lasts an hour,
//! so it is refreshed a minute early, in place, and the connections are unaffected: the token changed,
//! the host did not.

use std::time::{Duration, Instant};

use mcp::{Value, json};
use net::http::{Client, Response, Url, encode};

use crate::config::Creds;
use crate::oauth;

const DRIVE: &str = "https://www.googleapis.com";
const SHEETS: &str = "https://sheets.googleapis.com";

/// How long before Google would stop accepting the access token we replace it. A call that starts just
/// inside the hour would otherwise fail on a token that expired while it was in flight.
const EARLY: Duration = Duration::from_secs(60);

/// A signed-in connection to Drive and Sheets.
pub struct Google {
    creds: Creds,
    drive: Client,
    sheets: Client,
    /// When the current access token stops being accepted.
    expires: Instant,
}

impl Google {
    /// Sign in: exchange the refresh token for an access token and build a client for each host.
    pub fn open(creds: Creds) -> Result<Google, String> {
        let token = oauth::refresh(&creds.client_id, &creds.client_secret, &creds.refresh_token)?;
        let bearer = format!("Bearer {}", token.value);
        Ok(Google {
            drive: Client::with_auth(&Url::parse(DRIVE)?, &bearer),
            sheets: Client::with_auth(&Url::parse(SHEETS)?, &bearer),
            expires: Instant::now() + Duration::from_secs(token.lasts),
            creds,
        })
    }

    /// Replace the access token if this one is close to running out.
    fn fresh(&mut self) -> Result<(), String> {
        if Instant::now() + EARLY < self.expires {
            return Ok(());
        }
        let token = oauth::refresh(
            &self.creds.client_id,
            &self.creds.client_secret,
            &self.creds.refresh_token,
        )?;
        let bearer = format!("Bearer {}", token.value);
        self.drive.set_auth(&bearer);
        self.sheets.set_auth(&bearer);
        self.expires = Instant::now() + Duration::from_secs(token.lasts);
        Ok(())
    }

    fn get(&mut self, host: &str, path: &str) -> Result<Response, String> {
        self.fresh()?;
        let url = Url::parse(&format!("{host}{path}"))?;
        let client = if host == DRIVE {
            &mut self.drive
        } else {
            &mut self.sheets
        };
        Ok(client.request("GET", &url, &[], None)?)
    }

    // ---- Drive ------------------------------------------------------------------------------------

    /// Who the token belongs to, and how full their drive is. The one call that proves the client, the
    /// account, and the refresh token all work together.
    pub fn about(&mut self) -> Result<Value, String> {
        let response = self.get(DRIVE, "/drive/v3/about?fields=user,storageQuota")?;
        answer(&response)
    }

    /// Files matching a Drive query, newest change first.
    ///
    /// `query` is Drive's own search syntax, which [`crate::tools`] builds; this passes it through.
    pub fn search(&mut self, query: &str, limit: i64, page: Option<&str>) -> Result<Value, String> {
        let mut path = format!(
            "/drive/v3/files?q={}&pageSize={limit}&orderBy=modifiedTime%20desc\
             &fields=nextPageToken,files(id,name,mimeType,modifiedTime,size,webViewLink)",
            encode(query),
        );
        if let Some(token) = page {
            path.push_str(&format!("&pageToken={}", encode(token)));
        }
        let response = self.get(DRIVE, &path)?;
        answer(&response)
    }

    /// One file's name, type, and size.
    pub fn meta(&mut self, id: &str) -> Result<Value, String> {
        let response = self.get(
            DRIVE,
            &format!(
                "/drive/v3/files/{}?fields=id,name,mimeType,size,modifiedTime,webViewLink",
                encode(id)
            ),
        )?;
        answer(&response)
    }

    /// A Google-native file - a Doc, a Sheet, a Slide deck - converted to `mime` on the way out.
    pub fn export(&mut self, id: &str, mime: &str) -> Result<Vec<u8>, String> {
        let response = self.get(
            DRIVE,
            &format!(
                "/drive/v3/files/{}/export?mimeType={}",
                encode(id),
                encode(mime)
            ),
        )?;
        bytes(response)
    }

    /// The bytes of a file that was uploaded rather than made in Google's editors.
    pub fn download(&mut self, id: &str) -> Result<Vec<u8>, String> {
        let path = format!("/drive/v3/files/{}?alt=media", encode(id));
        let url = Url::parse(&format!("{DRIVE}{path}"))?;
        let response = self.get(DRIVE, &path)?;
        follow(response, url)
    }

    /// Put a local file into the person's Drive.
    ///
    /// `uploadType=multipart` carries the metadata and the bytes in one request: a JSON part naming the
    /// file, then the file itself. Google takes about 5 MB this way; a larger file needs a resumable
    /// session, which this does not open, and [`crate::tools`] refuses one before it gets here.
    pub fn upload(
        &mut self,
        name: &str,
        folder: Option<&str>,
        bytes: &[u8],
        mime: &str,
    ) -> Result<Value, String> {
        self.fresh()?;
        let mut metadata = json!({ "name": name });
        if let Some(folder) = folder {
            metadata["parents"] = json!([folder]);
        }
        let boundary = boundary_for(bytes);
        let body = multipart(&boundary, &metadata.to_string(), bytes, mime);
        let url = Url::parse(&format!(
            "{DRIVE}/upload/drive/v3/files?uploadType=multipart\
             &fields=id,name,mimeType,size,webViewLink"
        ))?;
        let content_type = format!("multipart/related; boundary={boundary}");
        let response = self.drive.request_bytes(
            "POST",
            &url,
            &[("Content-Type", content_type.as_str())],
            Some(&body),
        )?;
        answer(&response)
    }

    /// Put a file in the bin, or take it out again.
    ///
    /// Drive's bin, not a delete: the file stays recoverable for thirty days and Google removes it
    /// after that. There is no tool here that deletes for good, because that is the one Drive action
    /// with no way back.
    pub fn set_trashed(&mut self, id: &str, trashed: bool) -> Result<Value, String> {
        self.patch(id, &json!({ "trashed": trashed }))
    }

    /// Change a file's name.
    pub fn rename(&mut self, id: &str, name: &str) -> Result<Value, String> {
        self.patch(id, &json!({ "name": name }))
    }

    /// Move a file into another folder.
    ///
    /// Drive holds a file's folders as a list of parents rather than as one path, so a move is
    /// "add this parent, remove the ones it had". The current parents have to be read first, which is
    /// why this is two requests where the others are one.
    pub fn move_to(&mut self, id: &str, folder: &str) -> Result<Value, String> {
        let was = self.get(
            DRIVE,
            &format!("/drive/v3/files/{}?fields=parents", encode(id)),
        )?;
        let parents = answer(&was)?;
        let leaving = parents
            .get("parents")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();

        self.fresh()?;
        let mut path = format!(
            "/drive/v3/files/{}?addParents={}&fields=id,name,parents",
            encode(id),
            encode(folder)
        );
        if !leaving.is_empty() {
            path.push_str(&format!("&removeParents={}", encode(&leaving)));
        }
        let url = Url::parse(&format!("{DRIVE}{path}"))?;
        let response = self.drive.request(
            "PATCH",
            &url,
            &[("Content-Type", "application/json")],
            Some("{}"),
        )?;
        answer(&response)
    }

    /// Make a folder, at the top of the drive or inside another.
    pub fn create_folder(&mut self, name: &str, parent: Option<&str>) -> Result<Value, String> {
        self.fresh()?;
        let mut body = json!({ "name": name, "mimeType": "application/vnd.google-apps.folder" });
        if let Some(parent) = parent {
            body["parents"] = json!([parent]);
        }
        let url = Url::parse(&format!(
            "{DRIVE}/drive/v3/files?fields=id,name,webViewLink"
        ))?;
        let response = self.drive.request(
            "POST",
            &url,
            &[("Content-Type", "application/json")],
            Some(&body.to_string()),
        )?;
        answer(&response)
    }

    /// Change some of a file's fields, leaving the rest alone.
    fn patch(&mut self, id: &str, change: &Value) -> Result<Value, String> {
        self.fresh()?;
        let url = Url::parse(&format!(
            "{DRIVE}/drive/v3/files/{}?fields=id,name,trashed,webViewLink",
            encode(id)
        ))?;
        let response = self.drive.request(
            "PATCH",
            &url,
            &[("Content-Type", "application/json")],
            Some(&change.to_string()),
        )?;
        answer(&response)
    }

    // ---- Sheets -----------------------------------------------------------------------------------

    /// The tabs in a spreadsheet, in the order they appear along the bottom.
    pub fn sheet_names(&mut self, id: &str) -> Result<Vec<String>, String> {
        let response = self.get(
            SHEETS,
            &format!(
                "/v4/spreadsheets/{}?fields=sheets.properties.title",
                encode(id)
            ),
        )?;
        let said = answer(&response)?;
        Ok(said
            .get("sheets")
            .and_then(Value::as_array)
            .map(|sheets| {
                sheets
                    .iter()
                    .filter_map(|sheet| {
                        sheet
                            .pointer("/properties/title")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// The cells in an A1 range, as rows.
    pub fn values(&mut self, id: &str, range: &str) -> Result<Value, String> {
        let response = self.get(
            SHEETS,
            &format!("/v4/spreadsheets/{}/values/{}", encode(id), encode(range)),
        )?;
        answer(&response)
    }

    /// Write one cell.
    ///
    /// `raw` stores the text exactly as given. Without it Google reads the value the way it reads
    /// something a person types into the cell, so `1,5` becomes a number and `=SUM(A1:A9)` becomes a
    /// formula.
    pub fn set_value(
        &mut self,
        id: &str,
        cell: &str,
        value: &str,
        raw: bool,
    ) -> Result<(), String> {
        self.fresh()?;
        let how = if raw { "RAW" } else { "USER_ENTERED" };
        let url = Url::parse(&format!(
            "{SHEETS}/v4/spreadsheets/{}/values/{}?valueInputOption={how}",
            encode(id),
            encode(cell),
        ))?;
        let body = json!({ "values": [[value]] }).to_string();
        let response = self.sheets.request(
            "PUT",
            &url,
            &[("Content-Type", "application/json")],
            Some(&body),
        )?;
        answer(&response).map(|_| ())
    }
}

/// A multipart boundary that does not occur inside the file it separates.
///
/// A multipart body is split on the boundary string, so a boundary that appears in the file would cut
/// it in two and Google would store a broken file. The file is arbitrary bytes, so the candidate is
/// checked against them and nudged until it cannot occur.
fn boundary_for(bytes: &[u8]) -> String {
    let mut n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    loop {
        let candidate = format!("mcpGdriveBoundary{n:x}");
        let occurs = candidate.len() <= bytes.len()
            && bytes
                .windows(candidate.len())
                .any(|window| window == candidate.as_bytes());
        if !occurs {
            return candidate;
        }
        n = n.wrapping_add(1);
    }
}

/// One `multipart/related` body: a JSON part with the file's metadata, then the file's own bytes.
fn multipart(boundary: &str, metadata: &str, bytes: &[u8], mime: &str) -> Vec<u8> {
    let mut body = Vec::with_capacity(bytes.len() + metadata.len() + 256);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n\
             --{boundary}\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// Google may answer a download with a redirect to a storage host.
///
/// The token is dropped at the first hop and never sent again. The redirect target is chosen by the
/// host we asked, so sending the account's token there would hand it to whoever that host named, and
/// the URL does not need it: the permission to read those bytes is signed into its query.
fn follow(mut response: Response, from: Url) -> Result<Vec<u8>, String> {
    let mut at = from;
    for _ in 0..5 {
        if !(300..400).contains(&response.status) {
            return bytes(response);
        }
        let location = response.header("location").ok_or_else(|| {
            format!(
                "Google answered the download with {} and no `location` to follow",
                response.status
            )
        })?;
        at = at.join(location)?;
        response = Client::with_auth(&at, "").request("GET", &at, &[], None)?;
    }
    Err("the download redirected more than five times, so something is wrong at Google".to_owned())
}

/// A successful call's JSON body, or what Google said was wrong.
fn answer(response: &Response) -> Result<Value, String> {
    let text = response.text();
    match (response.ok(), serde_json::from_str::<Value>(&text)) {
        (true, Ok(value)) => Ok(value),
        (true, Err(e)) => Err(format!("Google's answer is not JSON: {e}")),
        (false, Ok(value)) => Err(refusal(&value, response.status)),
        (false, Err(_)) => Err(format!(
            "Google answered {}: {}",
            response.status,
            first_line(&text)
        )),
    }
}

/// The bytes of a body, or the JSON error that came instead of them.
fn bytes(response: Response) -> Result<Vec<u8>, String> {
    if response.ok() {
        return Ok(response.body);
    }
    // A refused download answers with JSON even though the file would not have been JSON.
    Err(answer(&response)
        .err()
        .unwrap_or_else(|| format!("Google answered the download with {}", response.status)))
}

/// What to tell the person about a refusal, with the part Google leaves out.
fn refusal(said: &Value, status: u16) -> String {
    let message = said
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("Google gave no reason");
    match status {
        401 => format!(
            "Google rejected the access token: {message}. The refresh token may have been revoked; \
             call `test_connection` on the admin door to see."
        ),
        403 => format!(
            "Google refused: {message}. The account was authorised for Drive and for Sheets, so \
             this is usually the file: your account does not have the permission that this \
             action needs on it."
        ),
        404 => format!(
            "Google found nothing: {message}. A file id comes from `search_files`, and a file shared \
             with a link is not visible to this account until it opens it once."
        ),
        429 => format!("Google is rate limiting this account: {message}. Try again in a minute."),
        _ => format!("Google answered {status}: {message}"),
    }
}

/// The start of a body that was supposed to be JSON, short enough to read in an error message.
fn first_line(text: &str) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    line.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The metadata part, the file part, and the closing boundary all arrive in that order, which is
    /// the whole shape Google expects of a multipart upload.
    #[test]
    fn a_multipart_body_carries_the_metadata_then_the_file() {
        let body = multipart("BOUND", r#"{"name":"x"}"#, b"hello", "text/plain");
        let text = String::from_utf8(body).expect("this body is text");
        assert!(
            text.starts_with(
                "--BOUND\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{\"name\":\"x\"}\r\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("--BOUND\r\nContent-Type: text/plain\r\n\r\nhello\r\n"),
            "{text}"
        );
        assert!(text.ends_with("\r\n--BOUND--\r\n"), "{text}");
    }

    /// A boundary that occurred in the file would split it, so the one chosen must never appear there.
    #[test]
    fn the_boundary_is_never_found_in_the_file() {
        let bytes: Vec<u8> = (0..=255u8).cycle().take(10_000).collect();
        let boundary = boundary_for(&bytes);
        assert!(
            !bytes
                .windows(boundary.len())
                .any(|window| window == boundary.as_bytes())
        );
    }

    /// A file shorter than any candidate boundary still gets one, rather than panicking on a window
    /// longer than the file.
    #[test]
    fn a_short_file_still_gets_a_boundary() {
        assert!(!boundary_for(b"x").is_empty());
    }
}
