//! The page written out as a list of what is on it, with a handle on each thing.
//!
//! This is what a model reads instead of looking at a screenshot, and it is the piece Playwright would
//! otherwise provide. Chrome gives the raw material: `Accessibility.getFullAXTree` returns the tree a
//! screen reader would read, which is already the page with its styling and its layout removed. What is
//! missing is everything that makes it usable, and that is what this module adds.
//!
//! Three things happen here. The wrappers come out: a tree from a real site is mostly `div`s that carry
//! no meaning, and a snapshot full of them buries the four things a caller wants. Text that only repeats
//! its parent's name comes out, because a button called "Send" does not need a line saying its text is
//! "Send". And every element that is still standing gets a short handle, `e1`, `e2`, so a later click
//! can name one without a CSS selector that would break on the next deploy.
//!
//! The handles live only as long as the page does. [`Refs`] is what the last snapshot handed out, and a
//! click looks its target up there. When the page has moved on, the lookup fails saying so, which is the
//! honest answer: the button that handle named is gone.

use std::collections::HashMap;
use std::sync::Arc;

use mcp::{Value, json};

use crate::cdp::{Frame, Tab};

/// What one handle points at.
#[derive(Clone)]
pub struct Target {
    /// Chrome's own id for the element, which outlives a `nodeId` and is what every action resolves.
    pub backend_id: i64,
    /// What the element was, for an error message when it has since gone.
    pub role: String,
    pub name: String,
    /// The frame that the element is in, or `None` when it is in the page.
    pub frame: Option<Arc<Frame>>,
}

/// The frames of a page by their number. The page itself is the first, and is `None`.
type Frames = Vec<Option<Arc<Frame>>>;

/// The handles the last snapshot handed out.
pub type Refs = HashMap<String, Target>;

/// A page, written out, and the handles it named.
pub struct Snapshot {
    pub text: String,
    pub refs: Refs,
    pub url: String,
    pub title: String,
}

/// Roles that are page structure rather than something on the page.
///
/// A node with one of these is not written out; its children are, at the same indentation, so the
/// nesting a reader sees is the nesting that means something. Without this a login form is thirty
/// lines of `generic` around the two boxes somebody wanted.
fn structural(role: &str) -> bool {
    matches!(
        role,
        "none"
            | "presentation"
            | "generic"
            | "GenericContainer"
            | "LabelText"
            | "Pre"
            | "LineBreak"
            | "RootWebArea"
            // Chrome hangs a popup off every `select`. The options under it are worth having, because
            // choosing one needs to know what there is; the box they hang in is not.
            | "MenuListPopup"
    )
}

/// Read the page and write it out.
pub fn take(tab: &Tab, depth: Option<usize>) -> Result<Snapshot, String> {
    let (nodes, frames) = whole_tree(tab)?;
    let (text, refs) = render(&nodes, depth, &frames)?;

    let about = tab.page(
        "Runtime.evaluate",
        json!({ "expression": "({ url: location.href, title: document.title })", "returnByValue": true }),
    )?;
    let said = |key: &str| {
        about
            .pointer(&format!("/result/value/{key}"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };

    Ok(Snapshot {
        text,
        refs,
        url: said("url"),
        title: said("title"),
    })
}

/// Cut a written page to at most `limit` bytes, at the end of a line, and say how many lines went.
///
/// Every action answers with the page, and a large site writes out to several hundred thousand
/// bytes, so without a limit each click there costs tens of thousands of tokens. The handles of the
/// lines that went still work, and `find` still searches them, because only the answer is cut.
pub fn shorten(text: &mut String, limit: usize) -> usize {
    if text.len() <= limit {
        return 0;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let cut = text[..end].rfind('\n').unwrap_or(end);
    let dropped = text[cut..].matches('\n').count().max(1);
    text.truncate(cut);
    dropped
}

/// Turn Chrome's accessibility nodes into the written page and its handles.
///
/// Split from [`take`] because this is the part with the judgment in it and no browser: given the same
/// nodes it gives the same page, so the rules above can be tested against a tree written out by hand.
///
/// `frames` holds the frames by their number. A node whose id carries no frame number is in the
/// page.
pub fn render(
    nodes: &[Value],
    depth: Option<usize>,
    frames: &[Option<Arc<Frame>>],
) -> Result<(String, Refs), String> {
    let by_id: HashMap<&str, &Value> = nodes
        .iter()
        .filter_map(|node| Some((node.get("nodeId")?.as_str()?, node)))
        .collect();
    let root = nodes
        .iter()
        .find(|node| node.get("parentId").is_none())
        .ok_or("the accessibility tree has no root")?;

    let mut out = Writing {
        by_id,
        named: element_names(nodes),
        frames,
        refs: Refs::new(),
        lines: Vec::new(),
        next: 0,
        depth: depth.unwrap_or(usize::MAX),
    };
    out.walk(root, 0);

    Ok((
        if out.lines.is_empty() {
            "The page has nothing on it.".to_owned()
        } else {
            out.lines.join("\n")
        },
        out.refs,
    ))
}

/// Everything an element on this page is already labelled or filled with.
///
/// Text is dropped when it matches one of these, and that removes the two duplicates every form has.
/// A label is the text box's accessible name, so `- text: Email` above `textbox "Email"` says nothing
/// new. What has been typed into a box is the box's value, and Chrome reports it a second time as text
/// inside the box. Neither the label nor the value is always the parent or even a sibling, which is
/// why this is gathered from the whole tree before the walk rather than worked out during it.
///
/// A paragraph whose words happen to match a button's label is dropped with them. That is the trade,
/// and it is worth it: the duplicates are on nearly every form, and the coincidence is rare.
fn element_names(nodes: &[Value]) -> std::collections::HashSet<String> {
    nodes
        .iter()
        .filter(|node| {
            !matches!(
                text(node, "/role/value").as_str(),
                "StaticText" | "InlineTextBox"
            )
        })
        .flat_map(|node| [text(node, "/name/value"), text(node, "/value/value")])
        .map(|said| said.trim().to_owned())
        .filter(|said| !said.is_empty())
        .collect()
}

/// The page's accessibility tree with every frame inside it spliced in, and the frames by number.
///
/// Chrome answers `getFullAXTree` for one frame at a time. A page built out of iframes would
/// otherwise come out as a single line reading `Iframe` with nothing under it, which is what Cockpit
/// looks like, and any other console that puts its real content in a frame. A frame from another
/// site is asked through a session of its own; see [`Frame`]. Chrome gives such a session only for
/// the frames of the tab itself, so a frame from a third site inside one stays an `Iframe` line.
///
/// Node ids are numbered per frame, so each frame's are renamed with that frame's number before they
/// are merged. Two frames would otherwise both claim a node called "3", and the walk would follow the
/// wrong one.
fn whole_tree(tab: &Tab) -> Result<(Vec<Value>, Frames), String> {
    // What is left to read: a frame with the renamed id of the iframe node it belongs under. The page
    // itself is the first, and belongs under nothing.
    let mut todo: Vec<(Option<Arc<Frame>>, Option<String>, Value)> = vec![(None, None, json!({}))];
    let mut all: Vec<Value> = Vec::new();
    let mut frames = Frames::new();

    while let Some((frame, under, params)) = todo.pop() {
        // A page cannot go on nesting for ever, and one that tries is not worth following down.
        if frames.len() >= 25 {
            break;
        }
        let tree = match tab.inside(frame.as_deref(), "Accessibility.getFullAXTree", params) {
            Ok(tree) => tree,
            // A frame that has gone since we saw it, or one Chrome will not read, costs that frame
            // and not the page. The iframe line stays, with nothing under it.
            Err(_) if frame.is_some() => continue,
            Err(e) => return Err(e),
        };
        let nodes = tree
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or("Chrome returned no accessibility tree for this page")?;
        let tag = format!("f{}", frames.len());
        frames.push(frame.clone());

        for node in nodes {
            let mut node = renamed(node, &tag);
            let is_root = node.get("parentId").is_none();
            if is_root && let Some(parent) = &under {
                // Hang this frame's root under the iframe element that holds it.
                node["parentId"] = json!(parent);
                if let Some(slot) = all
                    .iter_mut()
                    .find(|known| known["nodeId"] == parent.as_str())
                    && let Some(children) = slot["childIds"].as_array_mut()
                {
                    children.push(node["nodeId"].clone());
                }
            }
            // An iframe element is where the next frame goes. Chrome does not say which frame that
            // is in the accessibility tree, so the DOM is asked.
            if text(&node, "/role/value").eq_ignore_ascii_case("iframe")
                && let Some(backend) = node.get("backendDOMNodeId").and_then(Value::as_i64)
                && let Ok(described) = tab.inside(
                    frame.as_deref(),
                    "DOM.describeNode",
                    json!({ "backendNodeId": backend, "depth": 0 }),
                )
                && let Some(id) = described.pointer("/node/frameId").and_then(Value::as_str)
            {
                todo.push((
                    Some(tab.frame(id, frame.clone(), backend)),
                    node["nodeId"].as_str().map(str::to_owned),
                    json!({ "frameId": id }),
                ));
            }
            all.push(node);
        }
    }
    Ok((all, frames))
}

/// One node with its ids prefixed, so ids from two frames cannot collide.
fn renamed(node: &Value, tag: &str) -> Value {
    let mut node = node.clone();
    let mark = |id: &Value| json!(format!("{tag}:{}", id.as_str().unwrap_or_default()));
    if let Some(id) = node.get("nodeId") {
        node["nodeId"] = mark(id);
    }
    if let Some(id) = node.get("parentId") {
        node["parentId"] = mark(id);
    }
    if let Some(children) = node.get("childIds").and_then(Value::as_array) {
        node["childIds"] = json!(children.iter().map(mark).collect::<Vec<_>>());
    }
    node
}

/// The walk in progress: what has been written, and what each handle points at.
struct Writing<'a> {
    by_id: HashMap<&'a str, &'a Value>,
    named: std::collections::HashSet<String>,
    frames: &'a [Option<Arc<Frame>>],
    refs: Refs,
    lines: Vec<String>,
    next: u32,
    depth: usize,
}

impl Writing<'_> {
    /// The frame that a node is in. [`whole_tree`] puts the frame's number at the start of each node
    /// id, as `f2:17`.
    fn frame_of(&self, node: &Value) -> Option<Arc<Frame>> {
        let number: usize = text(node, "/nodeId")
            .strip_prefix('f')?
            .split(':')
            .next()?
            .parse()
            .ok()?;
        self.frames.get(number)?.clone()
    }

    /// Write one node and everything under it.
    fn walk(&mut self, node: &Value, indent: usize) {
        let role = text(node, "/role/value");
        let name = text(node, "/name/value");

        // An ignored node is one Chrome says a screen reader would skip. Its children are not
        // necessarily ignored, so the node goes and they stay.
        let hidden = node
            .get("ignored")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        // The inline boxes are how a paragraph is broken into lines on screen, which is layout.
        if role == "InlineTextBox" {
            return;
        }
        if role == "StaticText" {
            let said = name.trim();
            if !said.is_empty() && !self.named.contains(said) {
                self.say(indent, format!("- text: {said}"));
            }
            return;
        }

        let write = !hidden && !structural(&role) && !(role.is_empty() && name.is_empty());
        let indent = if write {
            let mut line = format!("- {role}");
            if !name.is_empty() {
                line.push_str(&format!(" {:?}", name.trim()));
            }
            if let Some(id) = node.get("backendDOMNodeId").and_then(Value::as_i64) {
                self.next += 1;
                let handle = format!("e{}", self.next);
                line.push_str(&format!(" [ref={handle}]"));
                self.refs.insert(
                    handle,
                    Target {
                        backend_id: id,
                        role: role.clone(),
                        name: name.trim().to_owned(),
                        frame: self.frame_of(node),
                    },
                );
            }
            line.push_str(&marks(node));
            self.say(indent, line);
            indent + 1
        } else {
            indent
        };

        if indent > self.depth {
            return;
        }
        let children: Vec<String> = node
            .get("childIds")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        for id in children {
            if let Some(child) = self.by_id.get(id.as_str()).copied() {
                self.walk(child, indent);
            }
        }
    }

    fn say(&mut self, indent: usize, line: String) {
        self.lines.push(format!("{}{line}", "  ".repeat(indent)));
    }
}

/// The properties that change what a caller should do about an element.
///
/// Not every property Chrome reports: it sends a dozen for an ordinary text box, and a snapshot
/// carrying all of them would be longer than the page. These are the ones where knowing changes the
/// next move - whether it can be clicked, whether it is already ticked, what is in it now.
fn marks(node: &Value) -> String {
    let mut marks = String::new();
    if let Some(value) = node.pointer("/value/value").and_then(Value::as_str)
        && !value.is_empty()
    {
        marks.push_str(&format!(" [value={value:?}]"));
    }
    let Some(properties) = node.get("properties").and_then(Value::as_array) else {
        return marks;
    };
    for property in properties {
        let name = property.get("name").and_then(Value::as_str).unwrap_or("");
        let value = property.pointer("/value/value").unwrap_or(&Value::Null);
        match (name, value) {
            ("disabled", Value::Bool(true)) => marks.push_str(" [disabled]"),
            ("required", Value::Bool(true)) => marks.push_str(" [required]"),
            ("selected", Value::Bool(true)) => marks.push_str(" [selected]"),
            ("expanded", Value::Bool(open)) => {
                marks.push_str(if *open { " [expanded]" } else { " [collapsed]" });
            }
            ("checked", Value::String(state)) if state != "false" => {
                marks.push_str(&format!(" [checked={state}]"));
            }
            ("level", Value::Number(level)) => marks.push_str(&format!(" [level={level}]")),
            _ => {}
        }
    }
    marks
}

/// A string at `path`, or empty.
fn text(node: &Value, path: &str) -> String {
    node.pointer(path)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A long page is cut after the last whole line that fits, and the answer counts what went.
    #[test]
    fn a_long_page_is_cut_at_a_line_and_says_how_much_went() {
        let mut page = "- one\n- two\n- three\n- four".to_owned();
        assert_eq!(shorten(&mut page, 14), 2);
        assert_eq!(page, "- one\n- two");

        let mut short = "- one".to_owned();
        assert_eq!(shorten(&mut short, 100), 0);
        assert_eq!(short, "- one");

        // A limit inside a character of more than one byte must not split it.
        let mut wide = "- \u{e6}\u{f8}\u{e5}".to_owned();
        assert_eq!(shorten(&mut wide, 4), 1);
        assert_eq!(wide, "- \u{e6}");
    }

    /// One accessibility node, written the short way. Chrome's own shape is deep and repetitive, and a
    /// test that spelled it out in full would be about the shape rather than about the rules.
    fn node(id: &str, parent: Option<&str>, role: &str, name: &str, children: &[&str]) -> Value {
        let mut node = json!({
            "nodeId": id,
            "role": { "value": role },
            "name": { "value": name },
            "childIds": children,
        });
        if let Some(parent) = parent {
            node["parentId"] = json!(parent);
            // Chrome gives every node from the document its own element id. The root has one too, but
            // nothing here needs it, and leaving it off keeps the handles starting at e1.
            node["backendDOMNodeId"] = json!(id.parse::<i64>().unwrap_or(0));
        }
        node
    }

    fn page(nodes: &[Value]) -> (String, Refs) {
        render(nodes, None, &[]).expect("a rendering")
    }

    /// A wrapper with no meaning is left out, and what is inside it moves up to where the wrapper was.
    ///
    /// This is the rule that makes a snapshot readable at all. A page from a real site is mostly
    /// `div`s, and one line for each would bury the four things somebody came for.
    #[test]
    fn a_wrapper_with_no_meaning_leaves_its_children_where_it_was() {
        let (text, refs) = page(&[
            node("1", None, "RootWebArea", "", &["2"]),
            node("2", Some("1"), "generic", "", &["3", "4"]),
            node("3", Some("2"), "heading", "Roof plan", &[]),
            node("4", Some("2"), "button", "Send", &[]),
        ]);
        assert_eq!(
            text,
            "- heading \"Roof plan\" [ref=e1]\n- button \"Send\" [ref=e2]"
        );
        assert_eq!(refs["e1"].backend_id, 3);
        assert_eq!(refs["e2"].name, "Send");
    }

    /// A node Chrome says a screen reader would skip goes, and its children stay: an ignored node is
    /// usually a layout wrapper, and what is inside it is the page.
    #[test]
    fn an_ignored_node_goes_but_what_is_inside_it_stays() {
        let mut hidden = node("2", Some("1"), "none", "", &["3"]);
        hidden["ignored"] = json!(true);
        let (text, _) = page(&[
            node("1", None, "RootWebArea", "", &["2"]),
            hidden,
            node("3", Some("2"), "link", "Next page", &[]),
        ]);
        assert_eq!(text, "- link \"Next page\" [ref=e1]");
    }

    /// A form label appears twice in the tree: once as the text box's name and once as text of its
    /// own. Printing both is the noise that makes a long form unreadable.
    #[test]
    fn text_that_only_repeats_a_label_is_left_out() {
        let (text, _) = page(&[
            node("1", None, "RootWebArea", "", &["2"]),
            node("2", Some("1"), "LabelText", "", &["3", "4"]),
            node("3", Some("2"), "StaticText", "Email", &[]),
            node("4", Some("2"), "textbox", "Email", &[]),
        ]);
        assert_eq!(text, "- textbox \"Email\" [ref=e1]");
    }

    /// What has been typed into a field is reported twice as well, as the field's value and again as
    /// text inside it.
    #[test]
    fn text_that_only_repeats_what_is_in_a_field_is_left_out() {
        let mut filled = node("2", Some("1"), "textbox", "Email", &["3"]);
        filled["value"] = json!({ "value": "ada@example.org" });
        let (text, _) = page(&[
            node("1", None, "RootWebArea", "", &["2"]),
            filled,
            node("3", Some("2"), "StaticText", "ada@example.org", &[]),
        ]);
        assert_eq!(
            text,
            "- textbox \"Email\" [ref=e1] [value=\"ada@example.org\"]"
        );
    }

    /// Text that is not a label and not a value is what the page says, so it stays.
    #[test]
    fn text_the_page_actually_says_is_kept() {
        let (text, _) = page(&[
            node("1", None, "RootWebArea", "", &["2"]),
            node(
                "2",
                Some("1"),
                "StaticText",
                "Sorry, that did not work.",
                &[],
            ),
        ]);
        assert_eq!(text, "- text: Sorry, that did not work.");
    }

    /// The properties that change what a caller should do are shown, and the dozen that do not are
    /// left out. A snapshot carrying every property Chrome sends would be longer than the page.
    #[test]
    fn only_the_properties_that_change_the_next_move_are_shown() {
        let mut button = node("2", Some("1"), "button", "Send", &[]);
        button["properties"] = json!([
            { "name": "disabled", "value": { "value": true } },
            { "name": "required", "value": { "value": true } },
            { "name": "focusable", "value": { "value": true } },
            { "name": "invalid", "value": { "value": "false" } },
        ]);
        let (text, _) = page(&[node("1", None, "RootWebArea", "", &["2"]), button]);
        assert_eq!(text, "- button \"Send\" [ref=e1] [disabled] [required]");
    }

    /// The options of a dropdown survive, and the box Chrome hangs them in does not. Choosing one
    /// needs to know what is on offer.
    #[test]
    fn a_dropdown_keeps_its_options_and_loses_the_popup_around_them() {
        let mut chosen = node("4", Some("3"), "option", "NO", &[]);
        chosen["properties"] = json!([{ "name": "selected", "value": { "value": true } }]);
        let (text, _) = page(&[
            node("1", None, "RootWebArea", "", &["2"]),
            node("2", Some("1"), "combobox", "Country", &["3"]),
            node("3", Some("2"), "MenuListPopup", "", &["4", "5"]),
            chosen,
            node("5", Some("3"), "option", "DE", &[]),
        ]);
        assert_eq!(
            text,
            "- combobox \"Country\" [ref=e1]\n  - option \"NO\" [ref=e2] [selected]\n  - option \"DE\" [ref=e3]"
        );
    }

    /// A page too long to read can be cut off partway down.
    #[test]
    fn a_depth_limit_stops_the_walk() {
        let nodes = [
            node("1", None, "RootWebArea", "", &["2"]),
            node("2", Some("1"), "form", "Sign in", &["3"]),
            node("3", Some("2"), "group", "Details", &["4"]),
            node("4", Some("3"), "textbox", "Email", &[]),
        ];
        let (deep, _) = render(&nodes, None, &[]).expect("the whole page");
        assert!(deep.contains("textbox"), "{deep}");
        let (shallow, _) = render(&nodes, Some(1), &[]).expect("one level");
        assert!(shallow.contains("form"), "{shallow}");
        assert!(!shallow.contains("textbox"), "{shallow}");
    }

    /// A page with nothing on it says so, rather than answering with an empty string that reads like
    /// a failure.
    #[test]
    fn an_empty_page_says_it_is_empty() {
        let (text, refs) = page(&[node("1", None, "RootWebArea", "", &[])]);
        assert_eq!(text, "The page has nothing on it.");
        assert!(refs.is_empty());
    }
}
