//! The media type of a file, taken from the extension of its name.
//!
//! A receiver stores or shows a file under the type it is given. Google Drive keeps an upload under
//! that type, and a mail client picks the program that opens an attachment by it. A file sent as
//! `application/octet-stream` when its extension says more is awkward to open later, so the common
//! extensions are named here. Anything else stays `application/octet-stream`, and the receiver decides.

/// The media type for a file called `name`.
pub fn type_of(name: &str) -> &'static str {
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
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The common extensions get their own type, in any case, so a receiver can open the file.
    #[test]
    fn a_file_takes_its_type_from_the_extension() {
        assert_eq!(type_of("notes.md"), "text/markdown");
        assert_eq!(type_of("Report.PDF"), "application/pdf");
        assert_eq!(type_of("photo.jpeg"), "image/jpeg");
        assert_eq!(
            type_of("2027 - minimal.odt"),
            "application/vnd.oasis.opendocument.text"
        );
        // A name with no extension, or an unknown one, is left to the receiver.
        assert_eq!(type_of("no-extension"), "application/octet-stream");
        assert_eq!(type_of("archive.tar"), "application/octet-stream");
    }
}
