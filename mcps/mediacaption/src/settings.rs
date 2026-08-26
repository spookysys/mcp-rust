//! What a person told the daemon: the kind overrides, the providers, the two slots, the journal.
//!
//! The file is `settings.json` under the config directory, written through `mcp::store` and cached
//! behind a lock, the way the mail accounts are. `kinds` holds only what a person changed, so a
//! better default in a later release reaches everybody who did not override it, and `reset_kind`
//! is "remove the entry".
//!
//! Validation splits in two. A file that does not parse, or a provider missing a required field,
//! is an error naming the path: guessing at a provider would send data to a guessed place. A kind
//! field out of range, an unknown journal level, or a slot naming a provider that is gone is a
//! `problem` on the status card, and the default (or no slot) is used in the meantime, because the
//! tools meant to fix a setting must not be the ones a bad setting stops.
//!
//! A key is a secret, not a setting: it goes to the keyring under `service=mcp-mediacaption`,
//! `account=<provider name as stored>`, and nothing reads one back; see `mcp::secret`.

use std::sync::Mutex;

use mcp::serde_json::Map;
use mcp::{Value, journal, json, secret, store, xdg};

use crate::prepare::{self, Kind};

/// The keyring service every key of this backend is filed under.
pub const SERVICE: &str = "mcp-mediacaption";
const FILE: &str = "settings.json";

/// The dialects a provider can speak. An enum in every schema, so a typo is refused by name.
pub const DIALECTS: &[&str] = &["gemini", "openai"];

/// One provider: a server that speaks one dialect at one base URL, with a list of model names. The
/// key is in the keyring, never here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provider {
    /// The name, which is the id. Matched case-insensitively; stored in the spelling it was added
    /// with, and that spelling is the keyring account.
    pub provider: String,
    pub dialect: String,
    pub url: String,
    pub models: Vec<String>,
}

/// What one slot names: which provider and which model answer that slot's calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub provider: String,
    pub model: String,
}

/// Everything `settings.json` holds.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    /// Kind name to the overrides a person made, kept as JSON: `{"long_edge": 1280, "prompt": ...}`.
    pub kinds: Map<String, Value>,
    pub providers: Vec<Provider>,
    pub immediate: Option<Slot>,
    pub batch: Option<Slot>,
    /// The journal level as saved. Missing means `info`.
    pub journal: Option<String>,
}

/// The settings, once read. `None` means not read yet, not that there are none.
static SETTINGS: Mutex<Option<Settings>> = Mutex::new(None);

/// The settings as they are now, read on first use.
pub fn all() -> Result<Settings, String> {
    let mut cached = mcp::lock(&SETTINGS, "the settings");
    if let Some(known) = cached.as_ref() {
        return Ok(known.clone());
    }
    let loaded = match store::load(&xdg::config("mediacaption")?, FILE)? {
        None => Settings::default(),
        Some(saved) => Settings::from_json(&saved)?,
    };
    // The journal level is a setting, so the gate follows the file from the first read on. An
    // unknown word stays at `info` and shows as a problem on the card.
    if let Some(level) = loaded.journal.as_deref().and_then(journal::Level::parse) {
        journal::set(level);
    }
    *cached = Some(loaded.clone());
    Ok(loaded)
}

/// Write the settings and refresh the cache. The caller pushes the status card afterwards.
fn write(settings: &Settings) -> Result<(), String> {
    store::save(&xdg::config("mediacaption")?, FILE, &settings.to_json())?;
    *mcp::lock(&SETTINGS, "the settings") = Some(settings.clone());
    Ok(())
}

impl Settings {
    fn to_json(&self) -> Value {
        let mut out = json!({
            "kinds": Value::Object(self.kinds.clone()),
            "providers": self.providers.iter().map(|p| json!({
                "provider": p.provider, "dialect": p.dialect, "url": p.url, "models": p.models,
            })).collect::<Vec<_>>(),
        });
        let mut slots = json!({});
        for (name, slot) in [("immediate", &self.immediate), ("batch", &self.batch)] {
            if let Some(slot) = slot {
                slots[name] = json!({ "provider": slot.provider, "model": slot.model });
            }
        }
        out["slots"] = slots;
        if let Some(journal) = &self.journal {
            out["journal"] = json!(journal);
        }
        out
    }

    /// Read the settings back. A provider missing a required field is an error, never a default:
    /// a guessed URL is a guessed place to send a person's files.
    fn from_json(value: &Value) -> Result<Settings, String> {
        let mut providers = Vec::new();
        for entry in value
            .get("providers")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let text = |key: &str| -> Result<String, String> {
                entry
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| format!("a saved provider has no `{key}`"))
            };
            let provider = Provider {
                provider: text("provider")?,
                dialect: text("dialect")?,
                url: text("url")?,
                models: entry
                    .get("models")
                    .and_then(Value::as_array)
                    .ok_or("a saved provider has no `models` list")?
                    .iter()
                    .filter_map(|m| m.as_str().map(str::to_owned))
                    .collect(),
            };
            if !DIALECTS.contains(&provider.dialect.as_str()) {
                return Err(format!(
                    "provider `{}` speaks `{}`, which is not a dialect ({})",
                    provider.provider,
                    provider.dialect,
                    DIALECTS.join(", ")
                ));
            }
            providers.push(provider);
        }

        let slot = |name: &str| -> Option<Slot> {
            let entry = value.get("slots")?.get(name)?;
            Some(Slot {
                provider: entry.get("provider")?.as_str()?.to_owned(),
                model: entry.get("model")?.as_str()?.to_owned(),
            })
        };

        Ok(Settings {
            kinds: value
                .get("kinds")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            providers,
            immediate: slot("immediate"),
            batch: slot("batch"),
            journal: value
                .get("journal")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

/// The provider `name` points at, matched case-insensitively.
pub fn find_provider<'a>(settings: &'a Settings, name: &str) -> Option<&'a Provider> {
    let name = name.trim();
    settings
        .providers
        .iter()
        .find(|p| p.provider.eq_ignore_ascii_case(name))
}

/// A kind's settings as they are now: the defaults overlaid with the person's valid overrides.
pub struct Effective {
    /// Every field the kind has, in declared order, with the value in force.
    pub values: Vec<(&'static str, i64)>,
    pub prompt: String,
    /// The names of the fields that differ from the default, `prompt` included.
    pub changed: Vec<String>,
}

/// Overlay `kind`'s defaults with the overrides in `settings`. An override that is out of range or
/// unknown is skipped and named in `problems`, so a hand-edited file cannot stop the daemon.
pub fn effective(kind: &'static Kind, settings: &Settings, problems: &mut Vec<String>) -> Effective {
    let mut values: Vec<(&'static str, i64)> = kind.fields.to_vec();
    let mut prompt = kind.prompt.to_owned();
    let mut changed = Vec::new();

    let overrides = settings.kinds.get(kind.name).and_then(Value::as_object);
    let mut wanted: Vec<(&'static str, i64)> = Vec::new();
    for (key, value) in overrides.map(Map::iter).into_iter().flatten() {
        if key == "prompt" {
            match value.as_str() {
                Some(text) => {
                    prompt = text.to_owned();
                    changed.push("prompt".to_owned());
                }
                None => problems.push(format!("the `{}` prompt override is not text", kind.name)),
            }
            continue;
        }
        let Some(field) = kind
            .fields
            .iter()
            .map(|(name, _)| *name)
            .find(|name| name == key)
        else {
            problems.push(format!("`{}` has no `{key}` setting", kind.name));
            continue;
        };
        match value.as_i64() {
            Some(value) => wanted.push((field, value)),
            None => problems.push(format!("the `{}` `{key}` override is not a number", kind.name)),
        }
    }

    // The sample rate settles first, because the bitrate table depends on it. A rate off the table
    // is a problem and the default rate stands, and the bitrate is then checked against what stands.
    let mut rate = kind
        .fields
        .iter()
        .find(|(name, _)| *name == "sample_rate")
        .map(|(_, default)| *default)
        .unwrap_or(0);
    if let Some((_, value)) = wanted.iter().find(|(name, _)| *name == "sample_rate") {
        match prepare::check("sample_rate", *value, rate) {
            Ok(()) => rate = *value,
            Err(e) => problems.push(format!("{}: {e}", kind.name)),
        }
    }
    for (field, value) in wanted {
        if field == "sample_rate" && value != rate {
            continue; // already named as a problem above
        }
        match prepare::check(field, value, rate) {
            Ok(()) => {
                for slot in &mut values {
                    if slot.0 == field {
                        slot.1 = value;
                    }
                }
                changed.push(field.to_owned());
            }
            Err(e) => {
                if field != "sample_rate" {
                    problems.push(format!("{}: {e}", kind.name));
                }
            }
        }
    }

    Effective {
        values,
        prompt,
        changed,
    }
}

/// The provider and model behind one slot, for a call that is about to spend money. The errors are
/// what a person must act on, so the caller reports them as `blocked`.
pub fn slot(which: &str) -> Result<(Provider, String), String> {
    let settings = all()?;
    let chosen = match which {
        "immediate" => &settings.immediate,
        "batch" => &settings.batch,
        _ => return Err(format!("`{which}` is not a slot")),
    };
    let Some(chosen) = chosen else {
        return Err(format!(
            "no provider is chosen for the `{which}` slot; choose one with `update_slot` on the admin door"
        ));
    };
    let Some(provider) = find_provider(&settings, &chosen.provider) else {
        return Err(format!(
            "the `{which}` slot names `{}`, which is not a provider any more; choose one with `update_slot`",
            chosen.provider
        ));
    };
    if !provider.models.contains(&chosen.model) {
        return Err(format!(
            "the `{which}` slot names `{}`, which is not in `{}`'s model list any more; choose one with `update_slot`",
            chosen.model, provider.provider
        ));
    }
    Ok((provider.clone(), chosen.model.clone()))
}

/// What the status card says about the settings: the providers, the kinds as they are in force,
/// the slots, the journal level, and `problem` when the file holds a fault.
pub fn describe() -> Value {
    let settings = match all() {
        Ok(settings) => settings,
        Err(e) => {
            return json!({
                "providers": [], "kinds": [], "slots": [],
                "journal": journal::level().name(), "problem": e,
            });
        }
    };
    let mut problems = Vec::new();

    let providers: Vec<Value> = settings
        .providers
        .iter()
        .map(|p| {
            let mut out = json!({
                "provider": p.provider, "dialect": p.dialect, "url": p.url, "models": p.models,
            });
            // `key` only when the keyring answered: an account with no key and a keyring that will
            // not say are different states, and reporting the second as the first tells a person to
            // set a key they already have.
            match secret::present(SERVICE, &p.provider) {
                Ok(stored) => out["key"] = json!(stored),
                Err(e) => out["keyring"] = json!(e),
            }
            out
        })
        .collect();

    let kinds: Vec<Value> = prepare::KINDS
        .iter()
        .map(|kind| {
            let effective = effective(kind, &settings, &mut problems);
            let mut out = json!({ "kind": kind.name });
            for (field, value) in &effective.values {
                out[*field] = json!(value);
            }
            out["prompt"] = json!(effective.prompt);
            out["changed"] = json!(effective.changed);
            out
        })
        .collect();

    let mut slots = Vec::new();
    for (name, chosen) in [("immediate", &settings.immediate), ("batch", &settings.batch)] {
        let Some(chosen) = chosen else { continue };
        match find_provider(&settings, &chosen.provider) {
            Some(provider) if provider.models.contains(&chosen.model) => slots.push(json!({
                "slot": name, "provider": provider.provider, "model": chosen.model,
            })),
            Some(provider) => problems.push(format!(
                "the `{name}` slot names `{}`, which is not in `{}`'s model list",
                chosen.model, provider.provider
            )),
            None => problems.push(format!(
                "the `{name}` slot names `{}`, which is not a provider",
                chosen.provider
            )),
        }
    }

    if let Some(word) = &settings.journal {
        if journal::Level::parse(word).is_none() {
            problems.push(format!("`{word}` is not a journal level (info, debug, trace)"));
        }
    }

    let mut out = json!({
        "providers": providers, "kinds": kinds, "slots": slots,
        "journal": journal::level().name(),
    });
    if !problems.is_empty() {
        out["problem"] = json!(problems.join("; "));
    }
    out
}

// ---- what the admin tools change -------------------------------------------------------------------

/// Change some of one kind's settings or its prompt. Only the fields given change; a value equal to
/// the default removes the override, so `changed` on the card stays honest. Returns the fields
/// changed, for the reply.
pub fn update_kind(kind: &'static Kind, args: &Value) -> Result<Vec<String>, String> {
    let mut settings = all()?;
    let mut overrides = settings
        .kinds
        .get(kind.name)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut touched = Vec::new();

    // The rate in force after this change, settled first because the bitrate table depends on it.
    let mut problems = Vec::new();
    let standing = effective(kind, &settings, &mut problems);
    let rate = args
        .get("sample_rate")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| {
            standing
                .values
                .iter()
                .find(|(name, _)| *name == "sample_rate")
                .map(|(_, v)| *v)
                .unwrap_or(0)
        });

    if let Some(prompt) = args.get("prompt") {
        let prompt = prompt
            .as_str()
            .ok_or("`prompt` must be text")?;
        if prompt == kind.prompt {
            overrides.remove("prompt");
        } else {
            overrides.insert("prompt".to_owned(), json!(prompt));
        }
        touched.push("prompt".to_owned());
    }
    for (field, default) in kind.fields {
        let Some(value) = args.get(*field) else {
            continue;
        };
        let value = value
            .as_i64()
            .ok_or_else(|| format!("`{field}` must be a whole number"))?;
        prepare::check(field, value, rate)?;
        if value == *default {
            overrides.remove(*field);
        } else {
            overrides.insert((*field).to_owned(), json!(value));
        }
        touched.push((*field).to_owned());
    }
    // A field the kind does not have is refused by name, so a caller learns the shape rather than
    // silently changing nothing.
    for (key, _) in args.as_object().map(Map::iter).into_iter().flatten() {
        let known = key == "kind"
            || key == "prompt"
            || kind.fields.iter().any(|(name, _)| name == key);
        if !known {
            return Err(format!(
                "`{}` has no `{key}` setting; it has {}",
                kind.name,
                kind.fields
                    .iter()
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    if touched.is_empty() {
        return Err("nothing to change: give `prompt` or a setting".to_owned());
    }

    if overrides.is_empty() {
        settings.kinds.remove(kind.name);
    } else {
        settings
            .kinds
            .insert(kind.name.to_owned(), Value::Object(overrides));
    }
    write(&settings)?;
    Ok(touched)
}

/// Back to the shipped prompt and settings: remove the kind's overrides.
pub fn reset_kind(kind: &'static Kind) -> Result<(), String> {
    let mut settings = all()?;
    settings.kinds.remove(kind.name);
    write(&settings)
}

/// Add a provider. The name must be new, the dialect one of the two, and the URL absolute; the key,
/// when given, goes to the keyring and nowhere else.
pub fn add_provider(
    name: &str,
    dialect: &str,
    url: &str,
    models: Vec<String>,
    key: Option<&str>,
) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("the provider needs a name".to_owned());
    }
    if !DIALECTS.contains(&dialect) {
        return Err(format!(
            "`{dialect}` is not a dialect; the dialects are {}",
            DIALECTS.join(", ")
        ));
    }
    net::http::Url::parse(url)?;
    let mut settings = all()?;
    if find_provider(&settings, name).is_some() {
        return Err(format!("there is already a provider named `{name}`"));
    }
    if let Some(key) = key {
        secret::save(SERVICE, name, &format!("mediacaption provider {name}"), key)?;
    }
    settings.providers.push(Provider {
        provider: name.to_owned(),
        dialect: dialect.to_owned(),
        url: url.trim().to_owned(),
        models,
    });
    write(&settings)
}

/// Change a provider's URL, key, or model list. A model removed from the list empties any slot
/// that named it; the names of the emptied slots come back so the reply can say so.
pub fn update_provider(
    name: &str,
    url: Option<&str>,
    models: Option<Vec<String>>,
    key: Option<&str>,
) -> Result<Vec<&'static str>, String> {
    let mut settings = all()?;
    let stored = find_provider(&settings, name)
        .ok_or_else(|| format!("there is no provider `{name}`"))?
        .provider
        .clone();
    if let Some(key) = key {
        secret::save(
            SERVICE,
            &stored,
            &format!("mediacaption provider {stored}"),
            key,
        )?;
    }
    let entry = settings
        .providers
        .iter_mut()
        .find(|p| p.provider == stored)
        .expect("just found");
    if let Some(url) = url {
        net::http::Url::parse(url)?;
        entry.url = url.trim().to_owned();
    }
    if let Some(models) = models {
        entry.models = models;
    }
    let models = entry.models.clone();
    let mut emptied = Vec::new();
    for (slot_name, slot) in [("immediate", &mut settings.immediate), ("batch", &mut settings.batch)] {
        let dangling = slot
            .as_ref()
            .is_some_and(|s| s.provider.eq_ignore_ascii_case(&stored) && !models.contains(&s.model));
        if dangling {
            *slot = None;
            emptied.push(slot_name);
        }
    }
    write(&settings)?;
    Ok(emptied)
}

/// Remove a provider, its key, and any slot naming it. The caller has already refused this while
/// the provider has an open batch. Returns a note when the keyring could not be asked, so the
/// reply can say the key may still be filed there.
pub fn remove_provider(name: &str) -> Result<Option<String>, String> {
    let mut settings = all()?;
    let stored = find_provider(&settings, name)
        .ok_or_else(|| format!("there is no provider `{name}`"))?
        .provider
        .clone();
    // Clear the key only when the keyring says one is there. A keyring that cannot be asked must
    // not stop the removal: the person is taking the provider away, and the note tells them what
    // may be left behind.
    let keyring = match secret::present(SERVICE, &stored) {
        Ok(true) => secret::clear(SERVICE, &stored).err(),
        Ok(false) => None,
        Err(e) => Some(e),
    };
    if let Some(reason) = &keyring {
        journal::warn!("remove_provider provider={stored} keyring not cleared: {reason}");
    }
    settings.providers.retain(|p| p.provider != stored);
    for slot in [&mut settings.immediate, &mut settings.batch] {
        if slot
            .as_ref()
            .is_some_and(|s| s.provider.eq_ignore_ascii_case(&stored))
        {
            *slot = None;
        }
    }
    write(&settings)?;
    Ok(keyring)
}

/// Point a slot at a provider and one of its models.
pub fn update_slot(which: &str, provider: &str, model: &str) -> Result<(), String> {
    let mut settings = all()?;
    let found = find_provider(&settings, provider)
        .ok_or_else(|| format!("there is no provider `{provider}`"))?
        .clone();
    if !found.models.iter().any(|m| m == model) {
        return Err(format!(
            "`{model}` is not in `{}`'s model list ({})",
            found.provider,
            found.models.join(", ")
        ));
    }
    let slot = Slot {
        provider: found.provider,
        model: model.to_owned(),
    };
    match which {
        "immediate" => settings.immediate = Some(slot),
        "batch" => settings.batch = Some(slot),
        _ => return Err(format!("`{which}` is not a slot; the slots are immediate, batch")),
    }
    write(&settings)
}

/// Choose the journal level, applied at once and kept across restarts.
pub fn set_journal(level: &str) -> Result<(), String> {
    let parsed = journal::Level::parse(level)
        .ok_or_else(|| format!("`{level}` is not a level; the levels are info, debug, trace"))?;
    let mut settings = all()?;
    settings.journal = Some(level.to_owned());
    write(&settings)?;
    journal::set(parsed);
    Ok(())
}
