//! The cartridge format (`docs/CARTRIDGES.md`): parsing, validation, and the
//! rendering rules a run uses.
//!
//! A cartridge arrives as a [`Source`] (its `cartridge.toml` and the text files
//! it names) and leaves as a [`Cartridge`], with every path resolved to its
//! text and every variant's stages resolved to the persona and tools they run
//! with. Validation collects every problem rather than stopping at the first,
//! so an author sees the whole list at once.
//!
//! Loading and rendering reproduce what the Harness did, because a cartridge's
//! prompts were tuned there: prompt files are read with CRLF turned into LF and
//! then trimmed ([`normalize`]), and a placeholder is replaced only when it has
//! a value ([`render`]).

use std::collections::{BTreeMap, BTreeSet};

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Joins the request and each document in `{{task}}`, and the stages'
/// final texts in a `collect` variable.
pub const SEPARATOR: &str = "\n\n---\n\n";

/// Largest manifest plus files an app may register, and most files.
pub const MAX_SOURCE_BYTES: usize = 256 * 1024;
pub const MAX_FILES: usize = 32;

/// A stage's time limit when it sets none: the Harness's default turn limit.
pub const DEFAULT_TIMEOUT_SECS: u64 = 600;

static SLUG: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]*$").unwrap());
static SEMVER: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\d+\.\d+\.\d+$").unwrap());
static PLACEHOLDER: Lazy<Regex> = Lazy::new(|| Regex::new(r"\{\{([A-Za-z0-9_]+)\}\}").unwrap());
static TOOL_NAME: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_.-]*$").unwrap());
static VAR_NAME: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[A-Za-z0-9_]+$").unwrap());

const EFFORTS: [&str; 4] = ["off", "low", "medium", "high"];

/// A cartridge as authored: the manifest and the files it names, keyed by
/// their path relative to the cartridge folder (forward slashes).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Source {
    pub manifest: String,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
}

impl Source {
    /// Bytes the source would take to store, for [`MAX_SOURCE_BYTES`].
    pub fn size(&self) -> usize {
        self.manifest.len()
            + self
                .files
                .iter()
                .map(|(k, v)| k.len() + v.len())
                .sum::<usize>()
    }
}

/// What the user gives the command besides their words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InputKind {
    /// The request alone.
    Text,
    /// The request plus pasted or attached text, the thing to work on.
    Draft,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Command {
    pub name: String,
    pub hint: String,
    pub input: InputKind,
    /// `Draft` only: the request when the user types none.
    pub default_request: String,
}

/// Settings every stage session gets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionSettings {
    pub thinking_effort: String,
    /// `memory = "off"`: stage sessions are incognito.
    pub memory_off: bool,
    /// `folder = "none"`: stage sessions get no working folder.
    pub no_folder: bool,
}

/// Where a stage's turn is sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase", tag = "kind", content = "stage")]
pub enum StageSession {
    /// A new session, created for this stage.
    New,
    /// The session of an earlier stage of the same variant.
    Continue(String),
}

/// One turn of a run, as a variant runs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stage {
    pub id: String,
    pub session: StageSession,
    /// The system head the stage's session is created with.
    pub persona: String,
    /// The prompt template, normalized.
    pub prompt: String,
    pub tools: Vec<String>,
    pub max_steps: i64,
    pub max_tool_calls: Option<u64>,
    /// Wall-clock limit for the stage's turn. Past it the turn is stopped and
    /// what it had written so far is its final text, as in the Harness.
    pub timeout_secs: u64,
    pub vars: BTreeMap<String, String>,
    /// The variable this stage's final text is added to.
    pub collect: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Variant {
    pub id: String,
    /// The decision model's question: "Does this request ask for {when}?"
    pub when: Option<String>,
    pub triggers: Vec<String>,
    pub capability: Option<String>,
    pub stages: Vec<Stage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Cartridge {
    pub id: String,
    pub version: String,
    pub name: String,
    pub description: String,
    /// `capability.md`, normalized.
    pub capability: String,
    pub command: Command,
    pub session: SessionSettings,
    pub default_variant: String,
    /// In file order.
    pub variants: Vec<Variant>,
    /// Also save the deliverable to the chat's `outputs/`.
    pub output_file: bool,
}

impl Cartridge {
    pub fn variant(&self, id: &str) -> Option<&Variant> {
        self.variants.iter().find(|v| v.id == id)
    }

    pub fn default_variant(&self) -> &Variant {
        // `parse` guarantees it exists.
        self.variant(&self.default_variant)
            .unwrap_or(&self.variants[0])
    }

    /// The first non-default variant, in file order, with a trigger in
    /// `request`, and the trigger that matched (`docs/CARTRIDGES.md` §4).
    pub fn triggered_variant(&self, request: &str) -> Option<(&Variant, &str)> {
        let haystack = request.to_lowercase();
        self.variants
            .iter()
            .filter(|v| v.id != self.default_variant)
            .find_map(|v| {
                v.triggers
                    .iter()
                    .find(|t| contains_phrase(&haystack, &t.to_lowercase()))
                    .map(|t| (v, t.as_str()))
            })
    }
}

/// Whether `phrase` occurs in `haystack` with no letter or digit directly
/// before or after it. Both are already lowercase.
fn contains_phrase(haystack: &str, phrase: &str) -> bool {
    if phrase.is_empty() {
        return false;
    }
    let mut from = 0;
    while let Some(pos) = haystack[from..].find(phrase) {
        let start = from + pos;
        let end = start + phrase.len();
        let before = haystack[..start].chars().next_back();
        let after = haystack[end..].chars().next();
        if !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric) {
            return true;
        }
        // Step past this occurrence's first character, on a char boundary.
        from = start + haystack[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// A prompt file as the Harness read it: CRLF turned into LF, then trimmed.
pub fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").trim().to_string()
}

/// Replace each `{{name}}` that has a value in `vars`, in one pass. A
/// placeholder with no value is left as written, as the Harness left it, and
/// text a value brings in is never scanned again.
pub fn render(template: &str, vars: &BTreeMap<String, String>) -> String {
    PLACEHOLDER
        .replace_all(template, |caps: &regex::Captures| {
            vars.get(&caps[1])
                .cloned()
                .unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned()
}

/// `{{task}}` (`docs/CARTRIDGES.md` §3). For a draft: the request (or the
/// default request), the separator, each document trimmed and separated, and
/// a final newline, which is how the Harness assembled a writer's request and
/// draft.
pub fn render_task(command: &Command, request: &str, documents: &[String]) -> String {
    let request = request.trim();
    match command.input {
        InputKind::Text => {
            if documents.is_empty() {
                request.to_string()
            } else {
                let docs: Vec<&str> = documents.iter().map(|d| d.trim()).filter(|d| !d.is_empty()).collect();
                if docs.is_empty() {
                    request.to_string()
                } else {
                    format!("{request}{SEPARATOR}{}\n", docs.join(SEPARATOR))
                }
            }
        }
        InputKind::Draft => {
            let request = if request.is_empty() {
                command.default_request.as_str()
            } else {
                request
            };
            let docs: Vec<&str> = documents.iter().map(|d| d.trim()).collect();
            format!("{request}{SEPARATOR}{}\n", docs.join(SEPARATOR))
        }
    }
}

// ---- parsing ---------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCartridge {
    id: Option<String>,
    version: Option<String>,
    name: Option<String>,
    description: Option<String>,
    command: Option<RawCommand>,
    session: Option<RawSession>,
    // Tables kept as TOML values so their keys stay in file order.
    variants: Option<toml::Table>,
    stages: Option<toml::Table>,
    output: Option<RawOutput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCommand {
    name: Option<String>,
    #[serde(default)]
    hint: String,
    input: Option<String>,
    default_variant: Option<String>,
    #[serde(default)]
    default_request: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSession {
    persona: Option<String>,
    thinking_effort: Option<String>,
    memory: Option<String>,
    folder: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVariant {
    #[serde(default)]
    stages: Vec<String>,
    when: Option<String>,
    #[serde(default)]
    triggers: Vec<String>,
    capability: Option<String>,
    persona: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawTools {
    List(Vec<String>),
    Ref(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStage {
    session: Option<String>,
    prompt: Option<String>,
    persona: Option<String>,
    tools: Option<RawTools>,
    max_steps: Option<i64>,
    max_tool_calls: Option<i64>,
    timeout_secs: Option<i64>,
    #[serde(default)]
    vars: BTreeMap<String, String>,
    collect: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOutput {
    deliverable: Option<String>,
    #[serde(default)]
    file: bool,
}

struct Errors(Vec<String>);

impl Errors {
    fn push(&mut self, msg: impl Into<String>) {
        self.0.push(msg.into());
    }
}

/// Look up a file the manifest names: the path must be relative, inside the
/// cartridge, present, and non-empty once normalized.
fn file(source: &Source, rel: Option<&str>, what: &str, errs: &mut Errors) -> Option<String> {
    let Some(rel) = rel.filter(|r| !r.is_empty()) else {
        errs.push(format!("{what}: missing path"));
        return None;
    };
    if !is_safe_path(rel) {
        errs.push(format!(
            "{what}: {rel} must be a relative path inside the cartridge"
        ));
        return None;
    }
    match source.files.get(rel) {
        None => {
            errs.push(format!("{what}: {rel} does not exist"));
            None
        }
        Some(text) => {
            let text = normalize(text);
            if text.is_empty() {
                errs.push(format!("{what}: {rel} is empty"));
                None
            } else {
                Some(text)
            }
        }
    }
}

/// A forward-slash relative path with no `.`/`..` segments and no drive.
pub fn is_safe_path(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && !rel.contains('\\')
        && !rel.contains(':')
        && rel
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Parse and validate a cartridge (`docs/CARTRIDGES.md` §6). `folder`, for a
/// built-in, is the folder it was read from, which `id` must equal.
///
/// Tool names are checked for shape only: which tools exist depends on the
/// app's registered servers, so a run checks them when it starts.
pub fn parse(source: &Source, folder: Option<&str>) -> Result<Cartridge, Vec<String>> {
    let mut errs = Errors(Vec::new());
    if source.size() > MAX_SOURCE_BYTES {
        errs.push(format!("larger than {MAX_SOURCE_BYTES} bytes"));
    }
    if source.files.len() > MAX_FILES {
        errs.push(format!("more than {MAX_FILES} files"));
    }
    for rel in source.files.keys() {
        if !is_safe_path(rel) {
            errs.push(format!(
                "file {rel}: must be a relative path inside the cartridge"
            ));
        }
    }
    let raw: RawCartridge = match toml::from_str(&source.manifest) {
        Ok(raw) => raw,
        Err(e) => {
            errs.push(format!("cartridge.toml: {}", e.message()));
            return Err(errs.0);
        }
    };

    // Identity.
    let id = raw.id.unwrap_or_default();
    if !SLUG.is_match(&id) {
        errs.push(format!("id {id:?} is not a lowercase slug"));
    }
    if let Some(folder) = folder {
        if id != folder {
            errs.push(format!("id {id:?} must equal its folder name {folder:?}"));
        }
    }
    let version = raw.version.unwrap_or_default();
    if !SEMVER.is_match(&version) {
        errs.push(format!("version {version:?} is not MAJOR.MINOR.PATCH"));
    }
    let name = raw.name.unwrap_or_default().trim().to_string();
    let description = raw.description.unwrap_or_default().trim().to_string();
    if name.is_empty() {
        errs.push("name is missing");
    }
    if description.is_empty() {
        errs.push("description is missing");
    }
    let capability = file(source, Some("capability.md"), "capability", &mut errs);

    // Command.
    let Some(cmd) = raw.command else {
        errs.push("[command] is missing");
        return Err(errs.0);
    };
    let cmd_name = cmd.name.unwrap_or_default();
    if !SLUG.is_match(&cmd_name) {
        errs.push(format!("[command].name {cmd_name:?} is not a slug"));
    }
    let input = match cmd.input.as_deref() {
        Some("text") => InputKind::Text,
        Some("draft") => InputKind::Draft,
        other => {
            errs.push(format!(
                "[command].input {other:?} must be \"text\" or \"draft\""
            ));
            InputKind::Text
        }
    };
    let default_request = cmd.default_request.trim().to_string();
    let command = Command {
        name: cmd_name,
        hint: cmd.hint.trim().to_string(),
        input,
        default_request,
    };
    let default_variant = cmd.default_variant.unwrap_or_default();

    // Session.
    let Some(sess) = raw.session else {
        errs.push("[session] is missing");
        return Err(errs.0);
    };
    let session_persona = file(
        source,
        sess.persona.as_deref(),
        "[session].persona",
        &mut errs,
    );
    let thinking_effort = sess.thinking_effort.unwrap_or_default();
    if !EFFORTS.contains(&thinking_effort.as_str()) {
        errs.push(format!(
            "[session].thinking_effort {thinking_effort:?} must be one of {EFFORTS:?}"
        ));
    }
    let memory_off = match sess.memory.as_deref() {
        Some("off") => true,
        Some("app") => false,
        other => {
            errs.push(format!(
                "[session].memory {other:?} must be \"off\" or \"app\""
            ));
            true
        }
    };
    let no_folder = match sess.folder.as_deref() {
        Some("none") => true,
        Some("chat") => false,
        other => {
            errs.push(format!(
                "[session].folder {other:?} must be \"none\" or \"chat\""
            ));
            true
        }
    };

    // Stages, before variants: a variant resolves its stages from them.
    let mut stages: BTreeMap<String, RawStage> = BTreeMap::new();
    for (sid, value) in raw.stages.unwrap_or_default() {
        match value.try_into::<RawStage>() {
            Ok(s) => {
                stages.insert(sid, s);
            }
            Err(e) => errs.push(format!("[stages.{sid}]: {}", e.message())),
        }
    }
    let mut stage_prompts: BTreeMap<String, String> = BTreeMap::new();
    let mut stage_personas: BTreeMap<String, String> = BTreeMap::new();
    let mut stage_tools: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (sid, s) in &stages {
        let at = format!("[stages.{sid}]");
        if let Some(p) = file(
            source,
            s.prompt.as_deref(),
            &format!("{at}.prompt"),
            &mut errs,
        ) {
            stage_prompts.insert(sid.clone(), p);
        }
        if s.persona.is_some() {
            if let Some(p) = file(
                source,
                s.persona.as_deref(),
                &format!("{at}.persona"),
                &mut errs,
            ) {
                stage_personas.insert(sid.clone(), p);
            }
        }
        let tools = match &s.tools {
            Some(RawTools::List(list)) => Some(list.clone()),
            Some(RawTools::Ref(r)) => match r.strip_prefix('@').and_then(|t| stages.get(t)) {
                Some(RawStage {
                    tools: Some(RawTools::List(list)),
                    ..
                }) => Some(list.clone()),
                _ => {
                    errs.push(format!(
                        "{at}.tools {r:?} must name a stage with a literal tool list"
                    ));
                    None
                }
            },
            None => {
                errs.push(format!("{at}.tools is missing (use [] for none)"));
                None
            }
        };
        if let Some(tools) = tools {
            for t in &tools {
                if !TOOL_NAME.is_match(t) {
                    errs.push(format!("{at}: {t:?} is not a tool name"));
                }
            }
            stage_tools.insert(sid.clone(), tools);
        }
        match s.max_steps {
            Some(n) if (1..=100).contains(&n) => {}
            other => errs.push(format!("{at}.max_steps {other:?} must be between 1 and 100")),
        }
        if let Some(cap) = s.max_tool_calls {
            if cap < 0 {
                errs.push(format!("{at}.max_tool_calls must be at least 0"));
            }
        }
        if let Some(t) = s.timeout_secs {
            if !(1..=3600).contains(&t) {
                errs.push(format!("{at}.timeout_secs must be between 1 and 3600"));
            }
        }
        for k in s.vars.keys() {
            if !VAR_NAME.is_match(k) || k == "task" {
                errs.push(format!("{at}.vars: {k:?} is not a usable variable name"));
            }
        }
        if let Some(c) = &s.collect {
            if !VAR_NAME.is_match(c) || c == "task" {
                errs.push(format!("{at}.collect {c:?} is not a usable variable name"));
            }
        }
        match s.session.as_deref() {
            Some("new") => {}
            Some(other) if stages.contains_key(other) && other != sid => {}
            other => errs.push(format!(
                "{at}.session {other:?} must be \"new\" or another stage's id"
            )),
        }
    }

    // Variants.
    let mut variants: Vec<Variant> = Vec::new();
    let mut trigger_owner: BTreeMap<String, String> = BTreeMap::new();
    for (vid, value) in raw.variants.unwrap_or_default() {
        let at = format!("[variants.{vid}]");
        let v = match value.try_into::<RawVariant>() {
            Ok(v) => v,
            Err(e) => {
                errs.push(format!("{at}: {}", e.message()));
                continue;
            }
        };
        if !SLUG.is_match(&vid) {
            errs.push(format!("{at}: {vid:?} is not a slug"));
        }
        let variant_persona = match &v.persona {
            Some(_) => file(
                source,
                v.persona.as_deref(),
                &format!("{at}.persona"),
                &mut errs,
            ),
            None => session_persona.clone(),
        };
        let capability = match &v.capability {
            Some(_) => file(
                source,
                v.capability.as_deref(),
                &format!("{at}.capability"),
                &mut errs,
            ),
            None => None,
        };
        for t in &v.triggers {
            let key = t.trim().to_lowercase();
            if key.is_empty() {
                errs.push(format!("{at}: empty trigger"));
            } else if let Some(owner) = trigger_owner.get(&key).filter(|o| **o != vid) {
                errs.push(format!("{at}: trigger {t:?} is also in variant {owner:?}"));
            } else {
                trigger_owner.insert(key, vid.clone());
            }
        }
        if v.stages.is_empty() {
            errs.push(format!("{at} lists no stages"));
        } else if v.stages.len() > 16 {
            errs.push(format!("{at} lists more than 16 stages"));
        }

        let mut resolved: Vec<Stage> = Vec::new();
        let mut filled: BTreeSet<String> = BTreeSet::new();
        // The persona and tools each session was created with, by the stage
        // that created it.
        let mut sessions: BTreeMap<String, (Option<String>, Option<Vec<String>>)> = BTreeMap::new();
        for (i, sid) in v.stages.iter().enumerate() {
            let Some(s) = stages.get(sid) else {
                errs.push(format!("{at}: stage {sid:?} does not exist"));
                continue;
            };
            let persona = stage_personas
                .get(sid)
                .cloned()
                .or_else(|| variant_persona.clone());
            let tools = stage_tools.get(sid).cloned();
            let session = match s.session.as_deref() {
                Some("new") => {
                    sessions.insert(sid.clone(), (persona.clone(), tools.clone()));
                    StageSession::New
                }
                Some(other) => {
                    if i == 0 {
                        errs.push(format!(
                            "{at}: first stage {sid:?} must use session = \"new\""
                        ));
                    }
                    match sessions.get(other).cloned() {
                        None => errs.push(format!(
                            "{at}: stage {sid:?} continues {other:?}, which has not run before it"
                        )),
                        Some(created) => {
                            if created != (persona.clone(), tools.clone()) {
                                errs.push(format!(
                                    "{at}: stage {sid:?} continues {other:?} with a different persona or tools"
                                ));
                            }
                            sessions.insert(sid.clone(), created);
                        }
                    }
                    StageSession::Continue(other.to_string())
                }
                None => StageSession::New, // reported with the stage
            };
            if let Some(prompt) = stage_prompts.get(sid) {
                let mut have: BTreeSet<&str> = filled.iter().map(String::as_str).collect();
                have.insert("task");
                have.extend(s.vars.keys().map(String::as_str));
                let used: BTreeSet<&str> = PLACEHOLDER
                    .captures_iter(prompt)
                    .filter_map(|c| c.get(1).map(|m| m.as_str()))
                    .collect();
                for ph in used.difference(&have) {
                    errs.push(format!(
                        "{at}: stage {sid:?} prompt uses {{{{{ph}}}}}, which nothing fills"
                    ));
                }
            }
            if let Some(c) = &s.collect {
                filled.insert(c.clone());
            }
            if let (Some(persona), Some(prompt), Some(tools)) =
                (persona, stage_prompts.get(sid).cloned(), tools)
            {
                resolved.push(Stage {
                    id: sid.clone(),
                    session,
                    persona,
                    prompt,
                    tools,
                    max_steps: s.max_steps.unwrap_or(1).max(1),
                    max_tool_calls: s.max_tool_calls.and_then(|c| u64::try_from(c).ok()),
                    timeout_secs: s
                        .timeout_secs
                        .and_then(|t| u64::try_from(t).ok())
                        .unwrap_or(DEFAULT_TIMEOUT_SECS),
                    vars: s.vars.clone(),
                    collect: s.collect.clone(),
                });
            }
        }
        variants.push(Variant {
            id: vid,
            when: v
                .when
                .map(|w| w.trim().to_string())
                .filter(|w| !w.is_empty()),
            triggers: v.triggers.iter().map(|t| t.trim().to_string()).collect(),
            capability,
            stages: resolved,
        });
    }
    if variants.is_empty() {
        errs.push("no variants");
    }
    if !variants.iter().any(|v| v.id == default_variant) {
        errs.push(format!(
            "[command].default_variant {default_variant:?} is not a variant"
        ));
    }

    // Output.
    let output_file = match raw.output {
        Some(RawOutput { deliverable, file }) => {
            if deliverable.as_deref() != Some("last") {
                errs.push("[output].deliverable must be \"last\"");
            }
            file
        }
        None => {
            errs.push("[output] is missing");
            false
        }
    };

    if !errs.0.is_empty() {
        return Err(errs.0);
    }
    Ok(Cartridge {
        id,
        version,
        name,
        description,
        capability: capability.unwrap_or_default(),
        command,
        session: SessionSettings {
            thinking_effort,
            memory_off,
            no_folder,
        },
        default_variant,
        variants,
        output_file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(manifest: &str, files: &[(&str, &str)]) -> Source {
        Source {
            manifest: manifest.to_string(),
            files: files
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    const MINIMAL: &str = r#"
id = "demo"
version = "1.0.0"
name = "Demo"
description = "A demo."

[command]
name = "demo"
input = "draft"
default_variant = "plain"
default_request = "What limits this?"

[session]
persona = "prompts/head.md"
thinking_effort = "high"
memory = "off"
folder = "none"

[variants.plain]
stages = ["one"]

[variants.deep]
when = "a deep run"
triggers = ["deep run", "multi-stage"]
stages = ["a", "b", "write"]

[stages.one]
session = "new"
prompt = "prompts/one.md"
tools = []
max_steps = 4

[stages.a]
session = "new"
prompt = "prompts/search.md"
vars = { wave = "1" }
tools = ["lean_web_search"]
max_steps = 12
max_tool_calls = 12
collect = "evidence"

[stages.b]
session = "a"
prompt = "prompts/search.md"
vars = { wave = "2" }
tools = "@a"
max_steps = 12
max_tool_calls = 12
collect = "evidence"

[stages.write]
session = "new"
prompt = "prompts/write.md"
tools = []
max_steps = 2

[output]
deliverable = "last"
file = true
"#;

    fn minimal_files() -> Vec<(&'static str, &'static str)> {
        vec![
            ("capability.md", "# Demo\r\n\r\nUse when.\r\n"),
            ("prompts/head.md", "  You are a demo.\r\n"),
            ("prompts/one.md", "Do it:\n\n{{task}}\n"),
            ("prompts/search.md", "Wave {{wave}}.\n{{task}}"),
            ("prompts/write.md", "{{task}}\n{{evidence}}"),
        ]
    }

    #[test]
    fn a_valid_cartridge_resolves_every_stage() {
        let c = parse(&source(MINIMAL, &minimal_files()), Some("demo")).expect("valid");
        assert_eq!(c.capability, "# Demo\n\nUse when.");
        let ids: Vec<&str> = c.variants.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, ["plain", "deep"], "file order");
        let deep = c.variant("deep").unwrap();
        assert_eq!(deep.stages[0].persona, "You are a demo.");
        assert_eq!(deep.stages[1].session, StageSession::Continue("a".into()));
        assert_eq!(deep.stages[1].tools, ["lean_web_search"], "@a resolves");
        assert_eq!(deep.stages[1].max_tool_calls, Some(12));
        assert_eq!(deep.stages[2].tools, Vec::<String>::new());
        assert!(c.output_file);
        assert_eq!(c.default_variant().id, "plain");
    }

    #[test]
    fn every_problem_is_reported_at_once() {
        let bad = MINIMAL
            .replace("default_variant = \"plain\"", "default_variant = \"nope\"")
            .replace("session = \"a\"", "session = \"write\"")
            .replace("max_steps = 2", "max_steps = 0")
            .replace("tools = \"@a\"", "tools = \"@one2\"");
        let mut files = minimal_files();
        files.push(("prompts/write.md", "{{task}} {{critique}}"));
        let errs = parse(&source(&bad, &files), Some("other")).unwrap_err();
        let all = errs.join("\n");
        for needle in [
            "must equal its folder name",
            "default_variant \"nope\" is not a variant",
            "stage \"b\" continues \"write\", which has not run before it",
            "[stages.write].max_steps Some(0) must be between 1 and 100",
            "[stages.b].tools \"@one2\" must name a stage",
            "uses {{critique}}, which nothing fills",
        ] {
            assert!(all.contains(needle), "missing {needle:?} in:\n{all}");
        }
    }

    #[test]
    fn unknown_keys_and_unsafe_paths_are_rejected() {
        let typo = MINIMAL.replace("max_steps = 4", "max_step = 4");
        let errs = parse(&source(&typo, &minimal_files()), None).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("max_step")), "{errs:?}");

        let escape = MINIMAL.replace("prompts/one.md", "../one.md");
        let errs = parse(&source(&escape, &minimal_files()), None).unwrap_err();
        assert!(
            errs.iter().any(|e| e.contains("relative path inside")),
            "{errs:?}"
        );
    }

    #[test]
    fn a_continuing_stage_must_keep_the_persona_and_tools() {
        let changed = MINIMAL.replace("tools = \"@a\"", "tools = []");
        let errs = parse(&source(&changed, &minimal_files()), None).unwrap_err();
        assert!(
            errs.iter()
                .any(|e| e.contains("different persona or tools")),
            "{errs:?}"
        );
    }

    #[test]
    fn rendering_replaces_only_known_placeholders_once() {
        let vars: BTreeMap<String, String> = [
            ("task".to_string(), "brief with {{wave}} inside".to_string()),
            ("wave".to_string(), "1".to_string()),
        ]
        .into();
        assert_eq!(
            render("W{{wave}} {{task}} {{unknown}} {{ spaced }}", &vars),
            "W1 brief with {{wave}} inside {{unknown}} {{ spaced }}"
        );
    }

    #[test]
    fn a_draft_task_is_assembled_as_the_harness_did() {
        let c = parse(&source(MINIMAL, &minimal_files()), None).unwrap();
        assert_eq!(
            render_task(
                &c.command,
                "  Is this ready?  ",
                &["\n\nThe draft.\n".into()]
            ),
            "Is this ready?\n\n---\n\nThe draft.\n"
        );
        assert_eq!(
            render_task(&c.command, "", &["A".into(), "B".into()]),
            "What limits this?\n\n---\n\nA\n\n---\n\nB\n"
        );
        let text = Command {
            input: InputKind::Text,
            ..c.command.clone()
        };
        assert_eq!(render_task(&text, "  a brief \n", &[]), "a brief");
    }

    #[test]
    fn triggers_match_whole_phrases_only() {
        let c = parse(&source(MINIMAL, &minimal_files()), None).unwrap();
        let hit = |r: &str| {
            c.triggered_variant(r)
                .map(|(v, t)| (v.id.clone(), t.to_string()))
        };
        assert_eq!(
            hit("Please do a Deep Run on this"),
            Some(("deep".into(), "deep run".into()))
        );
        assert_eq!(
            hit("a multi-stage pass, please"),
            Some(("deep".into(), "multi-stage".into()))
        );
        assert_eq!(hit("a deep running joke"), None, "not a whole phrase");
        assert_eq!(hit("make it ultramulti-stage"), None);
        assert_eq!(hit("just one pass"), None);
    }

    #[test]
    fn the_default_variant_never_triggers() {
        let with_default_trigger = MINIMAL.replace(
            "[variants.plain]\nstages = [\"one\"]",
            "[variants.plain]\ntriggers = [\"plain\"]\nstages = [\"one\"]",
        );
        let c = parse(&source(&with_default_trigger, &minimal_files()), None).unwrap();
        assert!(c.triggered_variant("plain please").is_none());
    }
}
