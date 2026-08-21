//! Turning an HTML mail body into Markdown, so what reaches the model is text rather than markup.
//!
//! Most mail is HTML, and most of that HTML is layout: nested tables, inline styles, tracking pixels,
//! and a stylesheet longer than the message. Handing that to a model wastes its context on markup and
//! buries the sentence somebody actually wrote. So the HTML is reduced to the structure that carries
//! meaning - headings, paragraphs, lists, links, emphasis, quoted replies - and everything else is
//! dropped.
//!
//! This is deliberately not a browser. It does not build a document tree, resolve a stylesheet, or
//! care about invalid nesting, and it will not render a newsletter faithfully. It gets the words out
//! in an order a person reads, and that is the whole job.

/// Elements whose entire contents are dropped, markup and text alike.
const SILENT: &[&str] = &["script", "style", "head", "title", "noscript", "svg"];

/// Elements that start a new block, so a line break belongs before and after them.
const BLOCKS: &[&str] = &[
    "p",
    "div",
    "section",
    "article",
    "header",
    "footer",
    "main",
    "aside",
    "table",
    "tr",
    "form",
    "ul",
    "ol",
    "dl",
    "dt",
    "dd",
    "figure",
    "figcaption",
    "address",
    "center",
    "fieldset",
];

/// Convert an HTML body to Markdown.
pub fn from_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    // The list nesting, each entry holding the next number for an ordered list or `None` for a bullet
    // list. A mail signature is often a list inside a table inside a list, so this has to nest.
    let mut lists: Vec<Option<u32>> = Vec::new();
    let mut quote_depth = 0usize;
    // Inside `pre`, whitespace is the author's and is kept as it is.
    let mut preformatted = false;
    // The link currently open, so its text can be collected and written as `[text](href)`.
    let mut link: Option<String> = None;
    let mut link_text = String::new();

    let bytes = html.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'<' {
            let end = bytes[at..]
                .iter()
                .position(|b| *b == b'<')
                .map_or(bytes.len(), |n| at + n);
            let text = decode_entities(&html[at..end]);
            let text = if preformatted { text } else { squeeze(&text) };
            if link.is_some() {
                link_text.push_str(&text);
            } else {
                push_text(&mut out, &text, preformatted);
            }
            at = end;
            continue;
        }

        // A `<` that opens nothing is text. This is what makes `a < b` in a plain-text-ish body survive.
        let Some(close) = html[at..].find('>').map(|n| at + n) else {
            push_text(&mut out, &decode_entities(&html[at..]), preformatted);
            break;
        };
        let inside = &html[at + 1..close];
        at = close + 1;

        if inside.starts_with('!') {
            // A comment, a doctype, or a CDATA section. A comment may hold a `>`, so it is followed to
            // its real end rather than to the first one.
            if inside.starts_with("!--") && !inside.ends_with("--") {
                at = html[at..].find("-->").map_or(html.len(), |n| at + n + 3);
            }
            continue;
        }

        let closing = inside.starts_with('/');
        let name = tag_name(inside);

        if SILENT.contains(&name.as_str()) {
            if !closing {
                // Skip to the matching close tag, contents and all.
                let end_tag = format!("</{name}");
                at = html[at..]
                    .to_ascii_lowercase()
                    .find(&end_tag)
                    .map_or(html.len(), |n| at + n);
                if at < html.len() {
                    at = html[at..].find('>').map_or(html.len(), |n| at + n + 1);
                }
            }
            continue;
        }

        match (name.as_str(), closing) {
            ("br", _) => out.push('\n'),
            ("hr", _) => {
                block(&mut out);
                out.push_str("---\n");
            }
            ("pre", false) => {
                block(&mut out);
                out.push_str("```\n");
                preformatted = true;
            }
            ("pre", true) => {
                preformatted = false;
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("```\n");
            }
            ("code", _) if !preformatted => out.push('`'),
            ("b" | "strong", _) => out.push_str("**"),
            ("i" | "em", _) => out.push('*'),
            ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", false) => {
                block(&mut out);
                let level = name[1..].parse::<usize>().unwrap_or(1);
                out.push_str(&"#".repeat(level));
                out.push(' ');
            }
            ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", true) => out.push('\n'),
            ("blockquote", false) => {
                quote_depth += 1;
                block(&mut out);
            }
            ("blockquote", true) => {
                quote_depth = quote_depth.saturating_sub(1);
                block(&mut out);
            }
            ("ul", false) => lists.push(None),
            ("ol", false) => lists.push(Some(1)),
            ("ul" | "ol", true) => {
                lists.pop();
                block(&mut out);
            }
            ("li", false) => {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                let depth = lists.len().saturating_sub(1);
                out.push_str(&"  ".repeat(depth));
                out.push_str(&quote_prefix(quote_depth));
                match lists.last_mut() {
                    Some(Some(number)) => {
                        out.push_str(&format!("{number}. "));
                        *number += 1;
                    }
                    _ => out.push_str("- "),
                }
            }
            ("a", false) => {
                link = attribute(inside, "href").filter(|href| {
                    // A link to nowhere, or one that only runs a script, is not worth the brackets.
                    !href.starts_with('#') && !href.to_ascii_lowercase().starts_with("javascript:")
                });
                link_text.clear();
            }
            ("a", true) => {
                let text = link_text.trim().to_owned();
                match link.take() {
                    // A link whose text is already the address reads better bare.
                    Some(href) if !text.is_empty() && text != href => {
                        out.push_str(&format!("[{text}]({href})"));
                    }
                    Some(href) if text.is_empty() => out.push_str(&href),
                    _ => out.push_str(&text),
                }
                link_text.clear();
            }
            ("img", _) => {
                let alt = attribute(inside, "alt").unwrap_or_default();
                let source = attribute(inside, "src").unwrap_or_default();
                // A tracking pixel has no alt text and a URL nobody wants to read. An image with alt
                // text is carrying meaning, so it is kept.
                if !alt.trim().is_empty() {
                    let target = if link.is_some() {
                        &mut link_text
                    } else {
                        &mut out
                    };
                    target.push_str(&format!("![{}]({source})", alt.trim()));
                }
            }
            ("td" | "th", true) => out.push_str(" | "),
            (other, _) if BLOCKS.contains(&other) => {
                block(&mut out);
                if quote_depth > 0 && !closing {
                    out.push_str(&quote_prefix(quote_depth));
                }
            }
            _ => {}
        }
    }

    tidy(&out)
}

/// The `> ` a quoted reply carries, one per level.
fn quote_prefix(depth: usize) -> String {
    "> ".repeat(depth)
}

/// The tag's name, lowercased.
fn tag_name(inside: &str) -> String {
    inside
        .trim_start_matches('/')
        .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// One attribute of a tag, quoted or not.
fn attribute(inside: &str, name: &str) -> Option<String> {
    let lower = inside.to_ascii_lowercase();
    let mut from = 0;
    while let Some(at) = lower[from..].find(name).map(|n| from + n) {
        let before_ok = at == 0 || lower.as_bytes()[at - 1].is_ascii_whitespace();
        let after = lower[at + name.len()..].trim_start();
        if before_ok && after.starts_with('=') {
            let value = inside[at + name.len()..].trim_start()[1..].trim_start();
            return Some(match value.chars().next() {
                Some(quote @ ('"' | '\'')) => {
                    value[1..].split(quote).next().unwrap_or("").to_owned()
                }
                _ => value
                    .split(|c: char| c.is_whitespace() || c == '>')
                    .next()
                    .unwrap_or("")
                    .to_owned(),
            })
            .map(|value| decode_entities(&value));
        }
        from = at + name.len();
    }
    None
}

/// Start a new block, without stacking up blank lines.
fn block(out: &mut String) {
    while out.ends_with(' ') {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with("\n\n") {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
}

fn push_text(out: &mut String, text: &str, preformatted: bool) {
    if preformatted {
        out.push_str(text);
        return;
    }
    if text.trim().is_empty() {
        // Whitespace between two tags is a separator between words, not an empty line.
        if !text.is_empty() && !out.is_empty() && !out.ends_with([' ', '\n']) {
            out.push(' ');
        }
        return;
    }
    out.push_str(text);
}

/// Collapse every run of whitespace to one space, which is what HTML means by it.
fn squeeze(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        // A non-breaking space is a space a sender chose, so it stays a space rather than vanishing.
        if c.is_whitespace() || c == '\u{a0}' {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}

/// Trim the result: no trailing spaces, and never more than one blank line in a row.
fn tidy(text: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() && lines.last().is_some_and(|last: &&str| last.is_empty()) {
            continue;
        }
        lines.push(line);
    }
    while lines.first().is_some_and(|line| line.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// Turn HTML entities back into characters.
pub fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let after = &rest[at..];
        // An entity is short. A `&` in ordinary text is followed by a sentence, not by a semicolon
        // within a few characters, so the limit is what tells them apart.
        let Some(end) = after.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = &after[1..];
            continue;
        };
        match named(&after[1..end]) {
            Some(c) => out.push(c),
            None => out.push_str(&after[..=end]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The entities that actually turn up in mail, plus both numeric forms.
fn named(entity: &str) -> Option<char> {
    if let Some(digits) = entity.strip_prefix('#') {
        let code = match digits.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => digits.parse().ok()?,
        };
        return char::from_u32(code);
    }
    Some(match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "shy" => '\u{ad}',
        "auml" => 'ä',
        "ouml" => 'ö',
        "uuml" => 'ü',
        "Auml" => 'Ä',
        "Ouml" => 'Ö',
        "Uuml" => 'Ü',
        "szlig" => 'ß',
        "aring" => 'å',
        "Aring" => 'Å',
        "oslash" => 'ø',
        "Oslash" => 'Ø',
        "aelig" => 'æ',
        "AElig" => 'Æ',
        "eacute" => 'é',
        "egrave" => 'è',
        "agrave" => 'à',
        "ccedil" => 'ç',
        "euro" => '€',
        "pound" => '£',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "hellip" => '\u{2026}',
        // The named and the numeric form of a character must decode to the same character. These are
        // the sender's punctuation, not ours: replacing a dash with a hyphen would quietly reword
        // somebody's mail, and the numeric forms come through as written anyway.
        "mdash" => '\u{2014}',
        "ndash" => '\u{2013}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201c}',
        "rdquo" => '\u{201d}',
        "bull" => '\u{2022}',
        "middot" => '\u{b7}',
        "deg" => '°',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paragraph_and_a_heading_become_markdown() {
        let html = "<h2>Rechnung</h2><p>Guten Tag,</p><p>anbei die Rechnung.</p>";
        assert_eq!(
            from_html(html),
            "## Rechnung\n\nGuten Tag,\n\nanbei die Rechnung."
        );
    }

    #[test]
    fn a_link_keeps_its_text_and_its_address() {
        assert_eq!(
            from_html("<p>See <a href=\"https://example.org/x\">the page</a>.</p>"),
            "See [the page](https://example.org/x)."
        );
        // A link whose text is the address reads better without the brackets.
        assert_eq!(
            from_html("<a href='https://example.org'>https://example.org</a>"),
            "https://example.org"
        );
        // An anchor and a script link are not worth the brackets.
        assert_eq!(from_html("<a href=\"#top\">top</a>"), "top");
        assert_eq!(from_html("<a href=\"javascript:x()\">click</a>"), "click");
    }

    #[test]
    fn lists_number_themselves_and_nest() {
        let html = "<ol><li>first</li><li>second<ul><li>inner</li></ul></li></ol>";
        assert_eq!(from_html(html), "1. first\n2. second\n  - inner");
    }

    /// The markup that makes up most of a newsletter, and none of which is worth a word to a model.
    #[test]
    fn styles_scripts_and_tracking_pixels_are_dropped() {
        let html = "<html><head><style>p { color: red }</style><title>x</title></head>\
                    <body><script>track('a<b')</script><p>Hallo</p>\
                    <img src=\"https://track.example/pixel.gif\" width=1 height=1></body></html>";
        assert_eq!(from_html(html), "Hallo");
    }

    /// An image carrying alt text is carrying meaning, so it survives.
    #[test]
    fn an_image_with_alt_text_is_kept() {
        assert_eq!(
            from_html("<img src=\"logo.png\" alt=\"Firma AG\">"),
            "![Firma AG](logo.png)"
        );
    }

    #[test]
    fn a_quoted_reply_is_marked_as_one() {
        let html = "<p>Ja, passt.</p><blockquote><p>Geht Dienstag?</p></blockquote>";
        assert_eq!(from_html(html), "Ja, passt.\n\n> Geht Dienstag?");
    }

    #[test]
    fn preformatted_text_keeps_its_own_spacing() {
        let html = "<pre>fn main() {\n    println!(\"hi\");\n}</pre>";
        assert_eq!(
            from_html(html),
            "```\nfn main() {\n    println!(\"hi\");\n}\n```"
        );
    }

    #[test]
    fn entities_become_the_characters_they_stand_for() {
        assert_eq!(
            decode_entities("Gr&uuml;&szlig;e &amp; Dank"),
            "Grüße & Dank"
        );
        // The named form and the numeric form of one character must agree.
        assert_eq!(decode_entities("&mdash;"), decode_entities("&#8212;"));
        assert_eq!(decode_entities("&rsquo;"), decode_entities("&#8217;"));
        assert_eq!(
            decode_entities("5 &euro; oder &#x20AC;"),
            "5 \u{20ac} oder \u{20ac}"
        );
        // An `&` in ordinary text is not an entity and must survive.
        assert_eq!(decode_entities("Tom & Jerry"), "Tom & Jerry");
        assert_eq!(
            decode_entities("a &notarealentity; b"),
            "a &notarealentity; b"
        );
    }

    /// Whitespace between tags is a word separator, and a run of it is one space.
    #[test]
    fn whitespace_collapses_the_way_html_means_it() {
        assert_eq!(from_html("<p>one\n   two\t\tthree</p>"), "one two three");
        assert_eq!(from_html("<span>a</span> <span>b</span>"), "a b");
    }

    /// A `<` that opens no tag is text, which is what a plain-text body sent as HTML is full of.
    #[test]
    fn a_stray_angle_bracket_is_text() {
        assert_eq!(from_html("<p>if a &lt; b then</p>"), "if a < b then");
        assert_eq!(from_html("2 < 3"), "2 < 3");
    }

    #[test]
    fn emphasis_survives_and_a_comment_does_not() {
        assert_eq!(
            from_html("<p><b>Wichtig</b>: <i>bitte</i> lesen<!-- a > comment --></p>"),
            "**Wichtig**: *bitte* lesen"
        );
    }

    /// Nothing here should ever leave a run of blank lines, which is what a table-based layout
    /// produces before it is tidied.
    #[test]
    fn a_table_layout_does_not_leave_a_hole_in_the_text() {
        let html = "<table><tr><td>Artikel</td><td>Preis</td></tr>\
                    <tr><td>Kaffee</td><td>4,50</td></tr></table>";
        let out = from_html(html);
        assert!(!out.contains("\n\n\n"), "{out:?}");
        assert!(out.contains("Kaffee"), "{out:?}");
        assert!(out.contains("4,50"), "{out:?}");
    }
}
