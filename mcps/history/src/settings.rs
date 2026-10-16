//! Where each client keeps its history, and the guess at it when nobody has said.
//!
//! One file, `$XDG_CONFIG_HOME/mcp-history/clients.json`, holding one record per client:
//!
//! ```text
//! { "clients": { "opencode": { "path": "...", "autodetect": true } } }
//! ```
//!
//! `path` is what to read, and `autodetect` is whether the Autodetect button on the page is allowed
//! to move it. Both are only ever what a person chose, so they live in the settings directory and not
//! in the index, which is thrown away and rebuilt.
//!
//! Nothing looks for the stores on its own at read time. The guess in [`Client::candidates`] is made
//! once, at install, and written down; from then on the answer is the one in this file. A daemon that
//! silently changed its mind about where your history is would be a bad thing to find on a machine
//! where a client has just been moved.

use std::path::{Path, PathBuf};

use mcp::{Value, json};

use crate::source::Client;

/// The file, in the settings directory.
const FILE: &str = "clients.json";

/// One client's setting.
#[derive(Debug, Clone, Default)]
pub struct Setting {
    pub path: String,
    pub autodetect: bool,
}

/// Read every client's setting. A client with no record reads as empty, which is a store nobody has
/// pointed at yet.
pub fn all() -> Result<Vec<(Client, Setting)>, String> {
    let file = mcp::store::load(&directory()?, FILE)?;
    if let Some(value) = &file {
        validate(value)?;
    }
    let nothing = Value::Null;
    let root = file.as_ref().unwrap_or(&nothing);
    Ok(Client::ALL
        .into_iter()
        .map(|client| (client, read(&root["clients"][client.name()])))
        .collect())
}

/// One client's setting.
pub fn get(client: Client) -> Result<Setting, String> {
    all()?
        .into_iter()
        .find(|(who, _)| *who == client)
        .map(|(_, setting)| setting)
        .ok_or_else(|| format!("no setting for {}", client.name()))
}

/// The one field of a record, as a [`Setting`].
fn read(record: &Value) -> Setting {
    Setting {
        path: record["path"].as_str().unwrap_or_default().to_owned(),
        // A record that says nothing about autodetect is one a person wrote by hand, and their own
        // path is not to be moved by a button. Only a seed says yes, and only for what it found.
        autodetect: record["autodetect"] == true,
    }
}

/// Write one client's setting, and say what the daemon made of the path.
///
/// The path is saved whether or not anything is found at it, and what was found is in the answer. A
/// person pointing the daemon at a store on another disk should not have to fight a validation rule
/// to say so, and a wrong path is usually a typo that the answer names for them.
pub fn set(client: Client, path: Option<&str>, autodetect: Option<bool>) -> Result<String, String> {
    let dir = directory()?;
    let name = client.name();
    let (path, autodetect) = mcp::store::update(&dir, FILE, |file| {
        if file.is_null() {
            *file = json!({ "clients": {} });
        }
        validate(file)?;
        let record = &mut file["clients"][name];
        if !record.is_object() {
            *record = json!({});
        }
        if let Some(path) = path {
            record["path"] = json!(path);
        }
        if let Some(autodetect) = autodetect {
            record["autodetect"] = json!(autodetect);
        }
        Ok((
            record["path"].as_str().unwrap_or_default().to_owned(),
            record["autodetect"] == true,
        ))
    })?;

    let mut said = match path.trim() {
        "" => format!("{} now has no path, so it is not read.", client.label()),
        path => format!("{} reads {path}.", client.label()),
    };
    if !path.trim().is_empty() {
        said.push(' ');
        said.push_str(&match client.sessions(Path::new(&path)) {
            Ok(found) => format!("There are {} conversations there.", found.len()),
            Err(why) => format!("Nothing could be read there: {why}"),
        });
    }
    if autodetect {
        said.push_str(" Autodetect may move this path.");
    }
    Ok(said)
}

/// Fill in the clients nobody has pointed anywhere, by looking where each one usually keeps its
/// history.
///
/// This runs once, at install, and never again: from then on the file says where everything is, and a
/// person who moves a store changes it on the page rather than having the daemon quietly follow it.
/// The `path` written for a client found nowhere is empty, and stays that way until somebody says.
pub fn seed() -> Result<Vec<(Client, Option<String>)>, String> {
    let dir = directory()?;
    if mcp::store::load(&dir, FILE)?.is_some() {
        // Somebody has been here: the file is theirs now, and nothing here overwrites a choice.
        return Ok(Vec::new());
    }
    let seeded = detect(&Client::ALL);
    let mut written = Vec::new();
    for finding in &seeded {
        written.push((finding.client, finding.path.clone()));
    }
    mcp::store::update(&dir, FILE, |file| {
        if file.is_null() {
            *file = json!({ "clients": {} });
        }
        validate(file)?;
        for finding in &seeded {
            let record = &mut file["clients"][finding.client.name()];
            if !record.is_object() {
                *record = json!({});
            }
            record["path"] = json!(finding.path.clone().unwrap_or_default());
            // Only what was actually found may be moved later. A client found nowhere is left off
            // autodetect, so pressing the button does not go on looking for a store nobody has.
            record["autodetect"] = json!(finding.path.is_some());
        }
        Ok(())
    })?;
    Ok(written)
}

/// What one client's history looks like where it was pointed, or why it does not.
#[derive(Debug, Clone)]
pub struct Finding {
    pub client: Client,
    /// Where it was found, or `None` when nothing was.
    pub path: Option<String>,
    /// How many conversations are there, which is what makes one candidate better than another.
    pub sessions: usize,
    /// When the newest one last changed, in seconds since the epoch.
    pub last: Option<i64>,
    /// What was tried, and what was there. For a person reading the page and for a tool's answer.
    pub note: String,
}

/// Look for each of the named clients' history, without writing anything.
///
/// Every candidate is tried in order and the one with the most conversations wins, so a machine with
/// an old store beside a new one gets the new one. A candidate that holds nothing is a note and not a
/// finding: "found nothing at the usual place" is the answer that tells a person to set the path by
/// hand, and returning an empty directory as found would hide that.
pub fn detect(which: &[Client]) -> Vec<Finding> {
    which
        .iter()
        .map(|client| {
            let mut best: Option<(PathBuf, usize, Option<i64>)> = None;
            let mut tried = Vec::new();
            for candidate in client.candidates() {
                match client.sessions(&candidate) {
                    Ok(found) if !found.is_empty() => {
                        let last = found.iter().map(|f| f.updated).max();
                        tried.push(format!(
                            "{}: {} conversations",
                            candidate.display(),
                            found.len()
                        ));
                        if best.as_ref().is_none_or(|(_, most, _)| found.len() > *most) {
                            best = Some((candidate, found.len(), last));
                        }
                    }
                    Ok(_) => tried.push(format!("{}: nothing there", candidate.display())),
                    Err(why) => tried.push(format!("{}: {why}", candidate.display())),
                }
            }
            match best {
                Some((path, sessions, last)) => Finding {
                    client: *client,
                    path: Some(path.to_string_lossy().into_owned()),
                    sessions,
                    last,
                    note: tried.join("; "),
                },
                None => Finding {
                    client: *client,
                    path: None,
                    sessions: 0,
                    last: None,
                    note: if tried.is_empty() {
                        format!("nowhere to look for {}", client.label())
                    } else {
                        tried.join("; ")
                    },
                },
            }
        })
        .collect()
}

/// The settings this daemon keeps.
pub fn directory() -> Result<PathBuf, String> {
    mcp::xdg::config("history")
}

/// Refuse malformed settings before a refresh treats them as disabled clients.
fn validate(value: &Value) -> Result<(), String> {
    let clients = value["clients"]
        .as_object()
        .ok_or("clients.json must contain a `clients` object")?;
    for record in clients.values() {
        if !record.is_object()
            || record.get("path").is_some_and(|v| !v.is_string())
            || record.get("autodetect").is_some_and(|v| !v.is_boolean())
        {
            return Err("clients.json contains an invalid client setting".to_owned());
        }
    }
    Ok(())
}
