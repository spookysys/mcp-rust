//! Just enough XML to read a WebDAV multistatus, and to write an href into a request.
//!
//! A DAV response is a fixed handful of shapes: `multistatus`, `response`, `propstat`, `prop`, and
//! whatever properties were asked for. So this reads a document into a tree of [`Node`] and offers
//! three ways to walk it. It is not a general XML parser: there is no schema, no validation, no
//! namespace resolution, and no entity a document defines for itself.
//!
//! Namespace prefixes are dropped, so `<D:href>` and `<d:href>` and `<href>` are all `href`. That is
//! what makes one reader work against Nextcloud, Baikal, and Radicale, which use different prefixes
//! for the same namespaces. It would be wrong for a document that used one local name in two
//! namespaces; no CalDAV server does.

/// One element: its local name, its attributes, the text directly inside it, and its children.
#[derive(Debug, Default, Clone)]
pub struct Node {
    pub name: String,
    pub attributes: Vec<(String, String)>,
    /// The text inside this element, with the text of its children left out.
    pub text: String,
    pub children: Vec<Node>,
}

impl Node {
    /// The first child with this local name.
    pub fn find(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|child| child.name == name)
    }

    /// Every child with this local name.
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> {
        self.children.iter().filter(move |child| child.name == name)
    }

    /// The text of the first child with this local name, trimmed.
    pub fn text_of(&self, name: &str) -> Option<&str> {
        self.find(name)
            .map(|child| child.text.trim())
            .filter(|text| !text.is_empty())
    }

    /// One attribute, by name.
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Every descendant with this local name, at any depth. What finds the `href` inside a property
    /// whose exact nesting differs between servers.
    pub fn descendants<'a>(&'a self, name: &'a str, found: &mut Vec<&'a Node>) {
        for child in &self.children {
            if child.name == name {
                found.push(child);
            }
            child.descendants(name, found);
        }
    }
}

/// Read a document and return its root element.
pub fn parse(xml: &str) -> Result<Node, String> {
    let bytes = xml.as_bytes();
    let mut at = 0;
    // A document with no element at all - an empty body, or an error page that was not XML - would
    // otherwise come back as a nameless root and read as "the server said nothing", which is a
    // confusing way to report a server that answered with HTML.
    let mut root: Option<Node> = None;
    let mut stack: Vec<Node> = Vec::new();

    while at < bytes.len() {
        let Some(open) = find(bytes, at, b'<') else {
            break;
        };
        // Text between the previous tag and this one belongs to the element that is open.
        if open > at
            && let Some(node) = stack.last_mut()
        {
            node.text.push_str(&unescape(&xml[at..open]));
        }

        if xml[open..].starts_with("<!--") {
            at = skip_to(xml, open, "-->")?;
        } else if xml[open..].starts_with("<![CDATA[") {
            let end = xml[open..]
                .find("]]>")
                .ok_or("a CDATA section never ends")?
                + open;
            if let Some(node) = stack.last_mut() {
                // CDATA is literal by definition, so it is not unescaped.
                node.text.push_str(&xml[open + "<![CDATA[".len()..end]);
            }
            at = end + "]]>".len();
        } else if xml[open..].starts_with("<?") {
            at = skip_to(xml, open, "?>")?;
        } else if xml[open..].starts_with("<!") {
            // A DOCTYPE, which nothing here reads. An internal subset would hold a `>` of its own; no
            // CalDAV server sends one, and reading to the first `>` is the honest simple rule.
            at = skip_to(xml, open, ">")?;
        } else {
            let close = find(bytes, open, b'>').ok_or("a tag never closes")?;
            let tag = &xml[open + 1..close];
            at = close + 1;

            if let Some(name) = tag.strip_prefix('/') {
                let name = local(name.trim());
                let node = stack
                    .pop()
                    .ok_or_else(|| format!("</{name}> closes nothing"))?;
                if node.name != name {
                    return Err(format!("<{}> is closed by </{name}>", node.name));
                }
                match stack.last_mut() {
                    Some(parent) => parent.children.push(node),
                    None => root = Some(node),
                }
            } else {
                let empty = tag.ends_with('/');
                let node = element(tag.trim_end_matches('/'))?;
                if empty {
                    match stack.last_mut() {
                        Some(parent) => parent.children.push(node),
                        None => root = Some(node),
                    }
                } else {
                    stack.push(node);
                }
            }
        }
    }

    if let Some(unclosed) = stack.last() {
        return Err(format!("<{}> is never closed", unclosed.name));
    }
    root.ok_or_else(|| "the answer holds no XML element".to_owned())
}

/// Read a start tag into an element: its name and its attributes.
fn element(tag: &str) -> Result<Node, String> {
    let mut rest = tag.trim_start();
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = local(&rest[..end]);
    if name.is_empty() {
        return Err("a tag has no name".to_owned());
    }
    rest = rest[end..].trim_start();

    let mut attributes = Vec::new();
    while let Some(equals) = rest.find('=') {
        let key = local(rest[..equals].trim());
        let after = rest[equals + 1..].trim_start();
        let Some(quote) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            break;
        };
        let Some(close) = after[1..].find(quote) else {
            break;
        };
        attributes.push((key, unescape(&after[1..1 + close])));
        rest = after[close + 2..].trim_start();
    }

    Ok(Node {
        name,
        attributes,
        text: String::new(),
        children: Vec::new(),
    })
}

/// The part of a name after its namespace prefix: `D:href` is `href`.
fn local(name: &str) -> String {
    name.rsplit(':').next().unwrap_or(name).to_ascii_lowercase()
}

fn find(bytes: &[u8], from: usize, byte: u8) -> Option<usize> {
    bytes[from..]
        .iter()
        .position(|b| *b == byte)
        .map(|at| from + at)
}

fn skip_to(xml: &str, from: usize, marker: &str) -> Result<usize, String> {
    xml[from..]
        .find(marker)
        .map(|at| from + at + marker.len())
        .ok_or_else(|| format!("a section opened at byte {from} never ends with `{marker}`"))
}

/// Turn the five XML entities and any numeric reference back into characters.
///
/// An unknown entity is left as it was written. A calendar description holding `&nbsp;` is not a
/// reason to fail the whole listing, and passing the text through is closer to what the sender meant
/// than dropping it.
pub fn unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let after = &rest[at..];
        let Some(end) = after.find(';').filter(|end| *end <= 12) else {
            out.push('&');
            rest = &after[1..];
            continue;
        };
        let entity = &after[1..end];
        let replaced = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => numeric(entity),
        };
        match replaced {
            Some(c) => out.push(c),
            None => out.push_str(&after[..=end]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// `#13` and `#x0D`, the two numeric forms.
fn numeric(entity: &str) -> Option<char> {
    let digits = entity.strip_prefix('#')?;
    let code = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => digits.parse().ok()?,
    };
    char::from_u32(code)
}

/// Escape text so it can go inside an element. Used for the hrefs a multiget request lists.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape every CalDAV listing comes back in, with the prefixes three different servers use.
    const MULTISTATUS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
          <D:response>
            <D:href>/dav/me/personal/</D:href>
            <D:propstat>
              <D:prop>
                <D:displayname>Pers&#246;nlich &amp; privat</D:displayname>
                <C:supported-calendar-component-set>
                  <C:comp name="VEVENT"/>
                  <C:comp name="VTODO"/>
                </C:supported-calendar-component-set>
              </D:prop>
              <D:status>HTTP/1.1 200 OK</D:status>
            </D:propstat>
            <D:propstat>
              <D:prop><D:getctag/></D:prop>
              <D:status>HTTP/1.1 404 Not Found</D:status>
            </D:propstat>
          </D:response>
        </D:multistatus>"#;

    #[test]
    fn a_multistatus_reads_into_the_tree_a_listing_walks() {
        let root = parse(MULTISTATUS).expect("a multistatus");
        assert_eq!(root.name, "multistatus");

        let response = root.find("response").expect("one response");
        assert_eq!(response.text_of("href"), Some("/dav/me/personal/"));

        let propstats: Vec<_> = response.all("propstat").collect();
        assert_eq!(propstats.len(), 2, "one succeeded and one did not");
        assert_eq!(
            propstats[1].text_of("status"),
            Some("HTTP/1.1 404 Not Found")
        );

        let prop = propstats[0].find("prop").expect("a prop");
        assert_eq!(prop.text_of("displayname"), Some("Persönlich & privat"));

        let components: Vec<&str> = prop
            .find("supported-calendar-component-set")
            .expect("the component set")
            .all("comp")
            .filter_map(|comp| comp.attribute("name"))
            .collect();
        assert_eq!(components, ["VEVENT", "VTODO"]);
    }

    /// Three servers, three prefixes, one reader.
    #[test]
    fn the_namespace_prefix_makes_no_difference() {
        for prefix in ["", "d:", "D:", "dav:"] {
            let xml = format!(
                "<{prefix}multistatus><{prefix}href>/x/</{prefix}href></{prefix}multistatus>"
            );
            let root = parse(&xml).unwrap_or_else(|e| panic!("prefix {prefix:?}: {e}"));
            assert_eq!(root.name, "multistatus");
            assert_eq!(root.text_of("href"), Some("/x/"));
        }
    }

    #[test]
    fn calendar_data_survives_cdata_and_entities() {
        let xml = "<prop><calendar-data><![CDATA[SUMMARY:a < b & c]]></calendar-data>\
                   <other>a &lt; b &amp; c&#13;</other></prop>";
        let root = parse(xml).expect("a prop");
        assert_eq!(root.text_of("calendar-data"), Some("SUMMARY:a < b & c"));
        assert_eq!(root.find("other").expect("other").text, "a < b & c\r");
    }

    #[test]
    fn an_unknown_entity_is_left_as_written_rather_than_dropped() {
        assert_eq!(unescape("a &nbsp; b &amp; c"), "a &nbsp; b & c");
        assert_eq!(unescape("100% &"), "100% &");
    }

    #[test]
    fn escaping_and_unescaping_are_inverses() {
        let awkward = "a < b & c > d \" e ' f";
        assert_eq!(unescape(&escape(awkward)), awkward);
    }

    /// A server that answers a CalDAV request with an HTML error page, or with nothing.
    #[test]
    fn an_answer_that_is_not_xml_is_an_error_and_not_an_empty_tree() {
        assert!(parse("").is_err());
        assert!(parse("   \n  ").is_err());
        assert!(parse("<multistatus>").unwrap_err().contains("never closed"));
        assert!(parse("<a></b>").unwrap_err().contains("closed by"));
    }

    #[test]
    fn a_comment_and_a_doctype_are_skipped() {
        let root = parse("<!DOCTYPE x><!-- a <tag> inside a comment --><a><b>t</b></a>")
            .expect("a document");
        assert_eq!(root.text_of("b"), Some("t"));
    }

    /// The href inside a `current-user-principal` sits one level down on some servers and two on
    /// others, so discovery looks for it at any depth.
    #[test]
    fn a_descendant_is_found_at_any_depth() {
        let root = parse(
            "<prop><current-user-principal><href>/p/me/</href></current-user-principal></prop>",
        )
        .expect("a prop");
        let mut found = Vec::new();
        root.descendants("href", &mut found);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, "/p/me/");
    }
}
