//! What the two doors do. Each function reads its arguments, asks Google, and answers.
//!
//! Nothing is kept here. Every read is a request, so what a tool reports is what is on Drive at that
//! moment, and a document somebody edited a second ago needs no sync to show up. The cost is that all
//! of these need the network, which is why the status card is built from settings alone.

use std::path::PathBuf;

use mcp::{Ctx, Out, Value, json};
use net::Stamp;
use net::tz;

use crate::config;

/// The most text `read_file` will put in a reply.
///
/// A tool result goes into a model's context, and a megabyte of text is most of one. A file bigger than
/// this is not refused, it is redirected: `download_file` puts it on disk, where reading part of it
/// costs nothing.
const MOST_TEXT: usize = 1 << 20;

// ---- searching ------------------------------------------------------------------------------------

/// Files matching a search, newest change first.
pub fn search_files(ctx: &Ctx) -> Result<Out, String> {
    let query = ctx.str("query")?.trim();
    let kind = ctx.opt_str("kind").unwrap_or("any");
    let limit = ctx
        .args
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(20)
        .clamp(1, 100);
    let page = ctx.opt_str("page");

    // The query is built before anything signs in, so a `kind` that is not one of ours comes back
    // saying so rather than saying there is no account.
    let query = drive_query(query, kind)?;
    let found = config::with_google(|google| google.search(&query, limit, page))?;
    let files: Vec<Value> = found
        .get("files")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(describe)
        .collect();

    let now = Stamp::now();
    let mut out = json!({
        // The clock, so a caller asked for "changed since yesterday" need not guess today's date or
        // the zone. Every time below is in the same form.
        "now": tz::format(now),
        "timezone": tz::here(now).0,
        "found": files.len(),
        "files": files,
    });
    if let Some(next) = found.get("nextPageToken").and_then(Value::as_str) {
        out["next_page"] = json!(next);
    }
    Ok(out.into())
}

/// One file in a search result.
fn describe(file: &Value) -> Value {
    let text = |key: &str| file.get(key).and_then(Value::as_str).unwrap_or_default();
    let mime = text("mimeType");
    let mut out = json!({
        "file_id": text("id"),
        "name": text("name"),
        "type": mime,
        // Whether `read_file` can return this as text. Saying so here saves the caller a failed call
        // on every PDF and photograph it finds.
        "readable": readable(mime).is_some(),
    });
    if !text("modifiedTime").is_empty() {
        out["modified"] = json!(google_time(text("modifiedTime")));
    }
    // Google sends the size as a string, and sends none at all for a file made in its own editors.
    if let Ok(bytes) = text("size").parse::<i64>() {
        out["bytes"] = json!(bytes);
    }
    if !text("webViewLink").is_empty() {
        out["link"] = json!(text("webViewLink"));
    }
    out
}

/// A time from Google, rewritten as the local wall clock with its offset.
///
/// Google sends UTC with a Z, as `2026-08-21T14:30:00.000Z`. Every time this backend puts on the wire
/// is the local wall clock instead, so a model reading one can say it to a person without converting,
/// and so a time it writes back needs no conversion either. A value we cannot read is passed through
/// rather than dropped: a modification date in a shape we did not expect is still worth showing.
fn google_time(text: &str) -> String {
    tz::parse(text).map_or_else(|_| text.to_owned(), tz::format)
}

/// Build a Drive query from a search term and a kind.
///
/// The term is matched against both the file name and the text inside the file, which is what a person
/// means by "find my notes about the roof". Matching only the name, which is what this backend replaces
/// did, misses every document whose title says nothing.
fn drive_query(query: &str, kind: &str) -> Result<String, String> {
    let mut clauses = vec!["trashed = false".to_owned()];
    if !query.is_empty() {
        let term = quoted(query);
        clauses.push(format!(
            "(name contains '{term}' or fullText contains '{term}')"
        ));
    }
    let of_kind = match kind {
        "any" => "",
        "document" => "mimeType = 'application/vnd.google-apps.document'",
        "spreadsheet" => "mimeType = 'application/vnd.google-apps.spreadsheet'",
        "presentation" => "mimeType = 'application/vnd.google-apps.presentation'",
        "folder" => "mimeType = 'application/vnd.google-apps.folder'",
        "pdf" => "mimeType = 'application/pdf'",
        "image" => "mimeType contains 'image/'",
        "video" => "mimeType contains 'video/'",
        other => {
            return Err(format!(
                "`{other}` is not a kind. Use any, document, spreadsheet, presentation, folder, pdf, \
                 image, or video."
            ));
        }
    };
    if !of_kind.is_empty() {
        clauses.push(of_kind.to_owned());
    }
    Ok(clauses.join(" and "))
}

/// A search term put inside the single quotes of a Drive query.
///
/// A quote in the term would otherwise end the string early and the rest of it would be read as query
/// syntax, so an apostrophe in a file name would turn a search into an error or, worse, into a
/// different search.
fn quoted(text: &str) -> String {
    text.replace('\\', "\\\\").replace('\'', "\\'")
}

// ---- reading --------------------------------------------------------------------------------------

/// How `read_file` gets text out of a file, when it can at all.
enum Readable {
    /// A file made in Google's own editors, which has no bytes of its own. Google converts it on the
    /// way out, to this type.
    Export(&'static str),
    /// A file that was uploaded and is already text.
    Plain,
}

/// Which text form a file can be read as, or `None` when it has none.
fn readable(mime: &str) -> Option<Readable> {
    match mime {
        "application/vnd.google-apps.document" => Some(Readable::Export("text/markdown")),
        "application/vnd.google-apps.spreadsheet" => Some(Readable::Export("text/csv")),
        "application/vnd.google-apps.presentation" => Some(Readable::Export("text/plain")),
        "application/vnd.google-apps.script" => {
            Some(Readable::Export("application/vnd.google-apps.script+json"))
        }
        // A drawing is a picture, a folder holds no content, and a form cannot be exported at all.
        _ if mime.starts_with("application/vnd.google-apps.") => None,
        _ if mime.starts_with("text/") => Some(Readable::Plain),
        "application/json" | "application/xml" | "application/javascript" | "application/sql" => {
            Some(Readable::Plain)
        }
        _ if mime.ends_with("+json") || mime.ends_with("+xml") => Some(Readable::Plain),
        _ => None,
    }
}

/// A file's content as text.
pub fn read_file(ctx: &Ctx) -> Result<Out, String> {
    let id = ctx.str("file_id")?;
    config::with_google(|google| {
        let meta = google.meta(id)?;
        let name = meta.get("name").and_then(Value::as_str).unwrap_or(id);
        let mime = meta
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or_default();

        let how = readable(mime).ok_or_else(|| {
            format!("`{name}` is {mime}, which has no text form. `download_file` puts it on disk.")
        })?;
        // Google reports no size for a file made in its own editors, so this catches only the uploaded
        // ones. The check after the fetch catches the rest.
        if let Ok(bytes) = meta
            .get("size")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .parse::<usize>()
            && bytes > MOST_TEXT
        {
            return Err(too_big(name, bytes));
        }

        let content = match how {
            Readable::Export(to) => google.export(id, to)?,
            Readable::Plain => google.download(id)?,
        };
        if content.len() > MOST_TEXT {
            return Err(too_big(name, content.len()));
        }

        Ok(json!({
            "name": name,
            "type": mime,
            "text": String::from_utf8_lossy(&content),
        })
        .into())
    })
}

/// What to say about a file too big to put in a reply.
fn too_big(name: &str, bytes: usize) -> String {
    format!(
        "`{name}` is {bytes} bytes, and reading more than {MOST_TEXT} into a reply would fill the \
         conversation. Use `download_file` and read the file from disk."
    )
}

/// A file's bytes, written to disk.
pub fn download_file(ctx: &Ctx) -> Result<Out, String> {
    let id = ctx.str("file_id")?;
    let directory = match ctx.opt_str("directory") {
        Some(given) => PathBuf::from(given),
        None => default_directory()?,
    };

    config::with_google(|google| {
        let meta = google.meta(id)?;
        let name = meta.get("name").and_then(Value::as_str).unwrap_or(id);
        let mime = meta
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or_default();

        // A file made in Google's editors has no bytes to download, so it is converted on the way out.
        // A Doc becomes a PDF and a Sheet becomes a spreadsheet file, which is what a person asking for
        // one on disk wants.
        let (content, mime, extension) = match saved_as(mime) {
            Some((to, extension)) => (google.export(id, to)?, to, extension),
            None => (google.download(id)?, mime, ""),
        };

        let mut filename = safe_filename(name);
        if !extension.is_empty() && !filename.to_lowercase().ends_with(extension) {
            filename.push_str(extension);
        }
        std::fs::create_dir_all(&directory)
            .map_err(|e| format!("cannot make {}: {e}", directory.display()))?;
        let path = free_path(&directory, &filename);
        std::fs::write(&path, &content)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;

        Ok(json!({
            "path": path.display().to_string(),
            "name": path.file_name().unwrap_or_default().to_string_lossy(),
            "type": mime,
            "bytes": content.len(),
        })
        .into())
    })
}

/// A path in `directory` that no file has yet: `report.pdf`, then `report (2).pdf`, and so on.
///
/// Downloading the same file twice must not destroy the first copy. A counter costs the caller
/// nothing, where asking permission to overwrite would put a prompt in front of every repeat download
/// to protect against a case the caller usually did not mean.
fn free_path(directory: &std::path::Path, filename: &str) -> PathBuf {
    let taken = directory.join(filename);
    if !taken.exists() {
        return taken;
    }
    let (stem, extension) = match filename.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (filename, String::new()),
    };
    // A directory holding thousands of copies of one name is a bug somewhere else. Stop counting and
    // let the write overwrite, rather than loop.
    for n in 2..1000 {
        let next = directory.join(format!("{stem} ({n}){extension}"));
        if !next.exists() {
            return next;
        }
    }
    taken
}

/// What a Google-native file is converted to when it has to land on disk, and the extension that
/// belongs on it. `None` for a file that has bytes of its own and needs no conversion.
fn saved_as(mime: &str) -> Option<(&'static str, &'static str)> {
    match mime {
        "application/vnd.google-apps.document" => Some(("application/pdf", ".pdf")),
        "application/vnd.google-apps.presentation" => Some(("application/pdf", ".pdf")),
        "application/vnd.google-apps.drawing" => Some(("image/png", ".png")),
        "application/vnd.google-apps.spreadsheet" => Some((
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ".xlsx",
        )),
        _ => None,
    }
}

/// Where a download goes when the caller names no directory.
fn default_directory() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or("HOME is not set, so there is nowhere to put the file")?;
    Ok(PathBuf::from(home).join("Downloads/drive"))
}

/// A name from Drive reduced to something safe to write.
///
/// The name is chosen by whoever made the file, which for a file shared with this account is not the
/// person running this. Taking the last segment first is what stops `../../.bashrc`: the directory
/// parts go, and the leading dots go with them, so what is left is a plain name in the directory the
/// caller chose. `mcps/imap` reduces an attachment's name the same way, for the same reason.
fn safe_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim_start_matches('.').trim();
    if cleaned.is_empty() {
        "download".to_owned()
    } else {
        cleaned.to_owned()
    }
}

// ---- uploading ------------------------------------------------------------------------------------

/// The most one upload may carry.
///
/// Google's `uploadType=multipart` takes about 5 MB in a single request. A larger file needs a
/// resumable session, which this daemon does not open yet, so a bigger file is refused by name rather
/// than sent and half-accepted.
const MOST_UPLOAD: usize = 5 * 1024 * 1024;

/// Put a file from this machine into Drive.
pub fn upload_file(ctx: &Ctx) -> Result<Out, String> {
    let path = PathBuf::from(ctx.str("path")?);
    let meta =
        std::fs::metadata(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if bytes.len() > MOST_UPLOAD {
        return Err(format!(
            "{} is {} bytes, and one upload may carry {MOST_UPLOAD}. A larger file needs a resumable \
             session, which this daemon does not open yet.",
            path.display(),
            bytes.len()
        ));
    }

    let name = match ctx.opt_str("name") {
        Some(given) if !given.trim().is_empty() => given.trim().to_owned(),
        _ => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(|| format!("{} names no file", path.display()))?,
    };
    let folder = ctx.opt_str("folder_id");
    let mime = guess_type(&name);

    let done = config::with_google(|google| google.upload(&name, folder, &bytes, mime))?;
    let said = |key: &str| done.get(key).and_then(Value::as_str).unwrap_or_default();
    let mut out = json!({
        "file_id": said("id"),
        "name": said("name"),
        "type": said("mimeType"),
        "bytes": bytes.len(),
    });
    if !said("webViewLink").is_empty() {
        out["link"] = json!(said("webViewLink"));
    }
    // The folder the caller named, so the answer says where the file landed and not only what it is.
    if let Some(folder) = folder {
        out["folder_id"] = json!(folder);
    }
    Ok(out.into())
}

/// The type Drive records for a file, taken from its extension.
///
/// Google stores an upload under the type it is given. Sending `application/octet-stream` for a file
/// whose extension says otherwise makes it awkward to open later, so the common ones are named and
/// anything else is left to Drive.
fn guess_type(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "md" | "markdown" => "text/markdown",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        "ics" => "text/calendar",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "zip" => "application/zip",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
}

// ---- spreadsheets ---------------------------------------------------------------------------------

/// The cells of one sheet in a spreadsheet.
pub fn read_sheet(ctx: &Ctx) -> Result<Out, String> {
    let id = ctx.str("spreadsheet_id")?;
    let wanted = ctx.opt_str("range");

    config::with_google(|google| {
        // Always asked for, even when the caller named a range, so every answer says what else is in
        // the spreadsheet and a second call needs no guess about the tab names.
        let sheets = google.sheet_names(id)?;
        let range = match wanted {
            Some(range) => range.to_owned(),
            None => sheets
                .first()
                .cloned()
                .ok_or("that spreadsheet has no sheets in it")?,
        };

        let read = google.values(id, &range)?;
        Ok(json!({
            "sheets": sheets,
            // What Google says it actually returned, which is the whole used area when the range was
            // a bare sheet name. Row 1 below is the first row of this range.
            "range": read.get("range").and_then(Value::as_str).unwrap_or(&range),
            "rows": read.get("values").cloned().unwrap_or_else(|| json!([])),
        })
        .into())
    })
}

/// Write one cell.
pub fn update_cell(ctx: &Ctx) -> Result<Out, String> {
    let id = ctx.str("spreadsheet_id")?;
    let cell = ctx.str("cell")?;
    let value = ctx.str("value")?;
    let raw = ctx
        .args
        .get("raw")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    config::with_google(|google| google.set_value(id, cell, value, raw))?;
    Ok(
        json!({ "cell": cell, "value": value, "stored_as": if raw { "text" } else { "typed" } })
            .into(),
    )
}

// ---- changing what is on the drive ------------------------------------------------------------------

/// Put a file in the bin, or take it back out.
pub fn trash_file(ctx: &Ctx) -> Result<Out, String> {
    let id = ctx.str("file_id")?;
    let done = config::with_google(|google| google.set_trashed(id, true))?;
    Ok(named(
        &done,
        "is in the bin, and Drive keeps it there for thirty days",
    ))
}

/// Take a file back out of the bin.
pub fn restore_file(ctx: &Ctx) -> Result<Out, String> {
    let id = ctx.str("file_id")?;
    let done = config::with_google(|google| google.set_trashed(id, false))?;
    Ok(named(&done, "is out of the bin"))
}

/// Give a file another name.
pub fn rename_file(ctx: &Ctx) -> Result<Out, String> {
    let id = ctx.str("file_id")?;
    let name = ctx.str("name")?.trim();
    if name.is_empty() {
        return Err("a file needs a name".to_owned());
    }
    let done = config::with_google(|google| google.rename(id, name))?;
    Ok(named(&done, "is renamed"))
}

/// Move a file into another folder.
pub fn move_file(ctx: &Ctx) -> Result<Out, String> {
    let id = ctx.str("file_id")?;
    let folder = ctx.str("folder_id")?;
    let done = config::with_google(|google| google.move_to(id, folder))?;
    Ok(named(&done, "has moved"))
}

/// Make a folder.
pub fn create_folder(ctx: &Ctx) -> Result<Out, String> {
    let name = ctx.str("name")?.trim();
    if name.is_empty() {
        return Err("a folder needs a name".to_owned());
    }
    let parent = ctx.opt_str("parent_id");
    let done = config::with_google(|google| google.create_folder(name, parent))?;
    Ok(named(&done, "is made"))
}

/// What Drive said about the file, and what happened to it.
///
/// Drive answers a change with the file it changed, so the answer names what was touched rather than
/// only saying it worked. A caller that addressed the wrong id finds out here.
fn named(done: &Value, what: &str) -> Out {
    let text = |key: &str| done.get(key).and_then(Value::as_str).unwrap_or_default();
    let mut out = json!({
        "file_id": text("id"),
        "name": text("name"),
        "did": format!("`{}` {what}.", text("name")),
    });
    if !text("webViewLink").is_empty() {
        out["link"] = json!(text("webViewLink"));
    }
    out.into()
}

// ---- the admin door -------------------------------------------------------------------------------

/// Change the switches for the Drive tools that change something. The lib announces the changed tool
/// list to the drive door's connections on its own.
pub fn offer_tools(ctx: &Ctx) -> Result<Out, String> {
    let now = crate::offered::set(ctx.args)?;
    mcp::changed(mcp::STATUS);
    Ok(crate::offered::describe(now).into())
}

/// Set the OAuth client this daemon identifies itself to Google as.
pub fn set_client(ctx: &Ctx) -> Result<Out, String> {
    config::set_client(ctx.str("client_id")?, ctx.str("client_secret")?)?;
    mcp::changed(mcp::STATUS);
    Ok("the OAuth client is set. Now press Authorise and say yes to Google.".into())
}

/// Open the door for a person to say yes to Google.
pub fn authorise(_: &Ctx) -> Result<Out, String> {
    let url = crate::authorise::begin()?;
    mcp::changed(mcp::STATUS);
    Ok(json!({
        "open": url,
        "note": "Open that address, choose your Google account, and say yes. This daemon is \
                 listening on a loopback port for Google's answer and stores the token itself; \
                 nothing has to be copied. The card says `authorised` when it has landed.",
    })
    .into())
}

/// Ask Google who we are. The one call that proves the client, the account, and the refresh token all
/// work together.
pub fn test_connection(_: &Ctx) -> Result<Out, String> {
    let about = config::with_google(|google| google.about())?;
    let said = |path: &str| {
        about
            .pointer(path)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let number = |path: &str| {
        about
            .pointer(path)
            .and_then(Value::as_str)?
            .parse::<i64>()
            .ok()
    };

    let mut out = json!({
        "works": true,
        "account": said("/user/emailAddress"),
        "name": said("/user/displayName"),
        // The one thing a person will want to know next, because the answer is always "about a week".
        "note": "This works now. Google stops accepting the token seven days after it was issued, \
                 and will not renew one without being asked; when that happens, press Authorise \
                 again.",
    });
    if let Some(used) = number("/storageQuota/usage") {
        out["used_bytes"] = json!(used);
    }
    // A free account has a limit; one on an unlimited plan sends no `limit` at all.
    if let Some(limit) = number("/storageQuota/limit") {
        out["limit_bytes"] = json!(limit);
    }
    Ok(out.into())
}

/// Forget the account and the client, and delete both secrets.
pub fn forget(_: &Ctx) -> Result<Out, String> {
    config::forget()?;
    mcp::changed(mcp::STATUS);
    Ok("the account and the OAuth client are gone from this machine, and both secrets are out of the \
        keyring. Nothing on Drive changed."
        .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An apostrophe in a search term must not end the quoted string in Drive's query language. Left
    /// alone, "Ola's roof" would be sent as a query that stops after `Ola` and reads `s roof` as
    /// syntax, so a person searching for their own file gets an error or, worse, other files.
    #[test]
    fn an_apostrophe_in_a_search_term_stays_inside_the_quotes() {
        let query = drive_query("Ola's roof", "any").expect("a query");
        assert!(query.contains("name contains 'Ola\\'s roof'"), "{query}");
        assert!(
            query.contains("fullText contains 'Ola\\'s roof'"),
            "{query}"
        );
    }

    /// The term is matched against the text inside a file as well as its name. The backend this
    /// replaces matched only the name, so every document whose title said nothing was unfindable.
    #[test]
    fn a_search_looks_inside_files_and_leaves_out_the_bin() {
        let query = drive_query("roof", "spreadsheet").expect("a query");
        assert!(query.contains("fullText contains"), "{query}");
        assert!(query.contains("trashed = false"), "{query}");
        assert!(
            query.contains("mimeType = 'application/vnd.google-apps.spreadsheet'"),
            "{query}"
        );
    }

    /// An empty term lists everything rather than searching for nothing.
    #[test]
    fn an_empty_search_term_asks_for_every_file() {
        assert_eq!(drive_query("", "any").expect("a query"), "trashed = false");
    }

    /// A kind that is not one of ours is refused where it is read, and the message lists the ones that
    /// work, so the caller can fix it without guessing.
    #[test]
    fn an_unknown_kind_is_refused_by_name() {
        let refused = drive_query("x", "movies").expect_err("a refusal");
        assert!(refused.contains("`movies`"), "{refused}");
        assert!(refused.contains("presentation"), "{refused}");
    }

    /// `read_file` has to know which files have text before it fetches one, because that is what tells
    /// a caller to use `download_file` instead of failing.
    #[test]
    fn a_file_with_text_is_told_apart_from_one_without() {
        let text = |mime| readable(mime).is_some();
        assert!(text("application/vnd.google-apps.document"));
        assert!(text("application/vnd.google-apps.spreadsheet"));
        assert!(text("text/csv"));
        assert!(text("application/json"));
        assert!(text("image/svg+xml"));

        assert!(!text("application/pdf"));
        assert!(!text("image/jpeg"));
        // A drawing is a picture and a folder holds nothing, although both are Google's own types.
        assert!(!text("application/vnd.google-apps.drawing"));
        assert!(!text("application/vnd.google-apps.folder"));
    }

    /// The name comes from whoever made the file, which for a shared file is not the person running
    /// this. A name holding a path would otherwise write outside the directory the caller chose.
    #[test]
    fn a_name_from_drive_cannot_write_outside_the_directory() {
        assert_eq!(safe_filename("../../.bashrc"), "bashrc");
        assert_eq!(safe_filename("a/b/c.txt"), "c.txt");
        assert_eq!(safe_filename("   "), "download");
        assert_eq!(safe_filename("Roof plan.pdf"), "Roof plan.pdf");
    }

    /// Downloading the same file twice must not destroy the first copy.
    #[test]
    fn a_second_download_of_one_name_gets_a_number_instead_of_overwriting() {
        let dir = std::env::temp_dir().join(format!("gdrive-free-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a temp dir");

        let first = free_path(&dir, "report.pdf");
        assert_eq!(first.file_name().expect("a name"), "report.pdf");
        std::fs::write(&first, b"one").expect("the first copy");

        let second = free_path(&dir, "report.pdf");
        assert_eq!(second.file_name().expect("a name"), "report (2).pdf");
        std::fs::write(&second, b"two").expect("the second copy");

        assert_eq!(
            free_path(&dir, "report.pdf").file_name().expect("a name"),
            "report (3).pdf"
        );
        // A name with no extension keeps the counter at the end, where it belongs.
        std::fs::write(dir.join("notes"), b"x").expect("a file with no extension");
        assert_eq!(
            free_path(&dir, "notes").file_name().expect("a name"),
            "notes (2)"
        );

        std::fs::remove_dir_all(&dir).expect("the temp dir goes");
    }

    /// Google sends UTC. Everything this backend puts on the wire is the local wall clock with its
    /// offset, so a model can read a time to a person without converting it.
    #[test]
    fn a_time_from_google_comes_back_as_a_local_wall_clock() {
        let written = google_time("2026-08-21T14:30:00.000Z");
        assert!(!written.ends_with('Z'), "{written}");
        // Whatever this machine's zone is, the value must name its offset and read back as the same
        // instant.
        let read = tz::parse(&written).expect("the written time parses");
        assert_eq!(read.instant().iso(), "2026-08-21T14:30:00Z");
    }

    /// A modification date in a shape we did not expect is still worth showing, so it is passed
    /// through rather than dropped or turned into an error.
    #[test]
    fn a_time_google_writes_differently_is_passed_through_untouched() {
        assert_eq!(google_time("whenever"), "whenever");
    }

    /// Google records the type an upload is given, so the common extensions are named rather than every
    /// file arriving as `application/octet-stream`.
    #[test]
    fn an_upload_takes_its_type_from_the_extension() {
        assert_eq!(guess_type("notes.md"), "text/markdown");
        assert_eq!(guess_type("Report.PDF"), "application/pdf");
        assert_eq!(guess_type("photo.jpeg"), "image/jpeg");
        // A name with no extension, or an unknown one, is left to Drive.
        assert_eq!(guess_type("no-extension"), "application/octet-stream");
        assert_eq!(guess_type("archive.tar"), "application/octet-stream");
    }
}
