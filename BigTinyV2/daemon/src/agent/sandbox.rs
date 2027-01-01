use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

static ABSOLUTE_DRIVE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[a-zA-Z]:/").unwrap());
static HAS_DRIVE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[a-zA-Z]:").unwrap());

/// Fallback default for BigTiny's own app-data directory (always allowed
/// regardless of mode) — only used where no real data dir is available
/// (e.g. tests). The actual daemon always threads the real one through from
/// `RunOptions::data_dir` (respects `BIGTINY_DATA_DIR`, see
/// `src/bin/bigtiny_daemon.rs`) via `Agent`/`AgentLoop`, not this constant.
pub const CACHE_DIR: &str = "~/.bigtiny";

/// Kitty's tool servers that keep files for a chat: kitty-web's downloads and
/// saved searches, kitty-tools' cache tools and scratchpad, and what
/// kitty-wasm opens to Python at `/cache`.
///
/// These used to share one folder per app (`.cache/lean-goose-mcp`,
/// `.cache/kitty-search-offload`, `.cache/kitty-tools-scratchpad` under the
/// plugin home), and every session was allowed all of it and the whole data
/// root besides: a chat could list, read or delete another chat's downloads,
/// and another app's. Each chat now has a folder of its own,
/// `<plugin home>/.cache/kitty-chats/<scope>/`, which only it is allowed
/// ([`chat_store_dirs`]), and the engine names the chat on every call to these
/// servers through a hidden argument ([`CHAT_ARG`]), the way it names the
/// session for the memory tools.
pub const CHAT_STORE_SERVERS: [&str; 3] = ["kitty-tools", "kitty-web", "kitty-wasm"];

/// The hidden argument carrying the chat's scope to [`CHAT_STORE_SERVERS`].
/// Set at dispatch, after approval and display, so the model never sees it,
/// and any value the model supplies is removed first.
pub const CHAT_ARG: &str = "_kitty_chat";

/// The hidden argument telling `lean_web_scrape` that this session can open a
/// saved page: kitty-web then saves a page too long for its reply whole and
/// names the file. Set the way [`CHAT_ARG`] is, and only for a session offered
/// all of [`DOCS_TOOLS`], so a cartridge, a specialist with a fixed tool list
/// or an app without kitty-tools gets the reply it always got.
pub const DOCS_ARG: &str = "_kitty_docs";

/// The tools that read a saved page.
pub const DOCS_TOOLS: [&str; 2] = ["doc_open", "doc_read"];

/// Whether a turn's tool list, after its allow-list and any gating, has all
/// of [`DOCS_TOOLS`].
pub fn offers_docs(tools: &[crate::models::mcp::ToolDefinition]) -> bool {
    DOCS_TOOLS
        .iter()
        .all(|name| tools.iter().any(|t| t.name == *name))
}

/// Whose call this is, for Kitty's tool servers ([`CHAT_STORE_SERVERS`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct CallScope<'a> {
    /// The chat's folder name ([`tool_scope`]).
    pub chat: Option<&'a str>,
    /// The session is offered [`DOCS_TOOLS`].
    pub docs: bool,
}

/// Where under a server's plugin home the chats' folders are. Each server
/// builds the same path from its own home; keep them in step.
pub const CHAT_STORES_DIR: &str = ".cache/kitty-chats";

/// The parts of a chat's folder that are a cache, not the chat's work: what
/// `lean_web_scrape` downloaded and the result sets `lean_web_search` saved.
/// Cleared once the chat has been idle for [`CHAT_CACHE_IDLE`]
/// (`MCPManager::sweep_idle_chat_caches`); the rest of the folder (the
/// download sources log, the scratchpad) stays.
pub const CHAT_CACHE_DIRS: [&str; 2] = ["downloads", "searches"];

/// How long a chat must be idle, every session working in it, before its
/// [`CHAT_CACHE_DIRS`] are cleared.
pub const CHAT_CACHE_IDLE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Session metadata naming the chat whose folder a session works in, when it
/// is not the session itself: a specialist's, a cartridge stage's or a
/// branch's session works in the folder of the chat it was made for.
pub const TOOL_SCOPE_KEY: &str = "tool_scope";

/// The chat folder a session works in: its `tool_scope`, else its own id.
pub fn tool_scope(metadata: &Value, session_id: &str) -> String {
    let raw = metadata
        .get(TOOL_SCOPE_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(session_id);
    safe_scope(raw)
}

/// `raw` as a folder name: kept when it is 1 to 64 ASCII letters, digits,
/// `-` or `_` (every session id is), else a stable hash of it. The servers
/// accept exactly that alphabet and length.
pub fn safe_scope(raw: &str) -> String {
    let ok = !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        return raw.to_string();
    }
    // FNV-1a: stable across builds, unlike `DefaultHasher`.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in raw.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("h{h:016x}")
}

/// The metadata a session made for another's chat gets, so it works in that
/// chat's folder: the parent's own `tool_scope` when it has one, else the
/// parent itself.
pub fn inherit_tool_scope(parent_meta: &Value, parent_id: &str, child_meta: &mut Value) {
    if let Some(obj) = child_meta.as_object_mut() {
        obj.insert(
            TOOL_SCOPE_KEY.to_string(),
            Value::String(tool_scope(parent_meta, parent_id)),
        );
    }
}

/// The chat folders for `scope` under each of `homes` (the plugin homes of
/// the app's [`CHAT_STORE_SERVERS`]), with `/` separators.
pub fn chat_store_dirs<'a>(
    homes: impl IntoIterator<Item = &'a std::path::Path>,
    scope: &str,
) -> Vec<String> {
    let scope = safe_scope(scope);
    let mut out: Vec<String> = Vec::new();
    for home in homes {
        let dir = home
            .join(CHAT_STORES_DIR)
            .join(&scope)
            .to_string_lossy()
            .replace('\\', "/");
        if !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

/// Where an absolute path leads: normalized, with the part of it that exists
/// resolved through links and short names.
pub fn real_path(path: &str) -> String {
    canonicalize_nearest(&lexical_resolve("", path))
}

fn canonicalize_nearest(path: &str) -> String {
    let p = std::path::Path::new(path);
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = p.to_path_buf();
    loop {
        if let Ok(real) = std::fs::canonicalize(&cur) {
            let mut out = real;
            for seg in missing.into_iter().rev() {
                out.push(seg);
            }
            let s = out.to_string_lossy().replace('\\', "/");
            let s = if cfg!(windows) {
                if let Some(rest) = s.strip_prefix("//?/UNC/") {
                    format!("//{rest}")
                } else {
                    s.strip_prefix("//?/").unwrap_or(&s).to_string()
                }
            } else {
                s
            };
            return norm(&s);
        }
        let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
            return path.to_string();
        };
        missing.push(name);
        if !cur.pop() {
            return path.to_string();
        }
    }
}

fn norm(path: &str) -> String {
    let mut p = path.replace('\\', "/");
    if cfg!(windows) {
        if let Some(rest) = p.strip_prefix("//?/UNC/") {
            p = format!("//{rest}");
        } else if let Some(rest) = p.strip_prefix("//?/") {
            p = rest.to_string();
        } else if let Some(rest) = p.strip_prefix("//./") {
            p = rest.to_string();
        }
    }
    while p.ends_with('/') && p.len() > 1 {
        p.pop();
    }
    if cfg!(windows) {
        p.to_lowercase()
    } else {
        p
    }
}

/// True if `target` resolves inside at least one of `bases` (canonicalizing
/// nearest existing ancestors so junctions and Windows 8.3 short names cannot
/// escape).
pub fn path_within_any(bases: &[String], target: &str) -> bool {
    bases.iter().filter(|b| !b.is_empty()).any(|base| {
        let b = norm(base);
        let b_real = canonicalize_nearest(&b);
        let resolved = lexical_resolve(&b, target);
        let r_real = canonicalize_nearest(&resolved);
        r_real == b_real
            || (b_real == "/" && r_real.starts_with('/'))
            || r_real.starts_with(&format!("{b_real}/"))
    })
}

fn has_windows_ads(target: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let t = target.replace('\\', "/");
    let start = if HAS_DRIVE_RE.is_match(&t) { 2 } else { 0 };
    t[start..].contains(':')
}

fn strip_file_url_prefix(s: &str) -> Option<&str> {
    if s.len() < 7 || !s[..7].eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &s[7..];
    let rest = if rest.len() >= 9
        && rest[..9].eq_ignore_ascii_case("localhost")
        && rest.as_bytes().get(9).is_none_or(|&b| b == b'/')
    {
        &rest[9..]
    } else {
        rest
    };
    if cfg!(windows) {
        let b = rest.as_bytes();
        if b.len() >= 4 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' && b[3] == b'/'
        {
            return Some(&rest[1..]);
        }
    }
    Some(rest)
}

fn msys_drive_alias(s: &str) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let u = s.replace('\\', "/");
    let b = u.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/' {
        return Some(format!("{}:{}", (b[1] as char).to_ascii_uppercase(), &u[2..]));
    }
    None
}

/// `target` with `.`/`..` folded away, joined onto `base` (already `norm`ed)
/// when it is relative, and `norm`ed itself. Purely lexical: no filesystem
/// access, so a path that does not exist yet (a write) resolves too.
fn lexical_resolve(base: &str, target: &str) -> String {
    let mut t = target.replace('\\', "/");
    if cfg!(windows) {
        if let Some(rest) = t.strip_prefix("//?/UNC/") {
            t = format!("//{rest}");
        } else if let Some(rest) = t.strip_prefix("//?/") {
            t = rest.to_string();
        } else if let Some(rest) = t.strip_prefix("//./") {
            t = rest.to_string();
        }
    }
    let candidate = if ABSOLUTE_DRIVE_RE.is_match(&t) {
        t
    } else if t.starts_with('/') {
        // On Windows, a single leading slash/backslash is rooted on `base`'s drive.
        if cfg!(windows) && !t.starts_with("//") && HAS_DRIVE_RE.is_match(base) {
            format!("{}{t}", &base[..2])
        } else {
            t
        }
    } else {
        format!("{base}/{t}")
    };

    let (drive, rest) = if HAS_DRIVE_RE.is_match(&candidate) {
        (&candidate[..2], &candidate[2..])
    } else {
        (&candidate[..0], &candidate[..])
    };

    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        let seg = if cfg!(windows) && seg != "." && seg != ".." {
            let s = seg.trim_end_matches(['.', ' ']);
            // Strip NTFS ADS suffix (`bigtiny.db::$DATA` -> `bigtiny.db`).
            s.split_once(':').map(|(head, _)| head).unwrap_or(s)
        } else {
            seg
        };
        match seg {
            "" | "." => continue,
            ".." => {
                stack.pop();
            }
            s => stack.push(s),
        }
    }
    norm(&format!("{drive}/{}", stack.join("/")))
}

/// The first path a tool call names that is the engine's own state under its
/// data root, if any: the at-rest key, the handshake (whose registration
/// token reclaims any app's key), a SQLite database (every app's sessions,
/// beliefs and memories, and the sealed provider keys), or an app's
/// `allowed-dirs.json` (writing which would grant the model new folders).
///
/// The data root itself is an allowed directory, because chat folders and
/// caches live under it, so containment alone admits all of these. They are
/// never legitimate tool targets, read or write, and a model that reaches for
/// one is following an injected instruction rather than the user, so the
/// caller denies outright instead of asking. Off Windows the key file is
/// plain hex, which makes this the difference between "a model can read a
/// file" and "a model can decrypt every stored provider key".
///
/// Best-effort like the rest of this module: it sees the same path-shaped
/// arguments and shell tokens `check_containment` does, and no more.
pub fn daemon_internal_path(args: &Value, data_dir: &str) -> Option<String> {
    if data_dir.trim().is_empty() {
        return None;
    }
    let root = norm(data_dir);
    let root_real = canonicalize_nearest(&root);
    let mut candidates = extract_candidate_paths(args);
    // Include sandbox `workspace` and `module_path` so Python cannot mount
    // `data_dir` or read `encryption.key`/`bigtiny.db` even when `cwd` is an
    // ancestor of `data_dir`.
    for key in ["workspace", "module_path"] {
        if let Some(v) = args.get(key).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
            candidates.push(v.to_string());
        }
    }
    for key in &["command", "cmd", "script"] {
        if let Some(value) = args.get(*key).and_then(|v| v.as_str()) {
            candidates.extend(extract_shell_paths(value));
            // Also scan with quotes and Windows `^` stripped (catches
            // `"C:\...\BigTinyV2\big"tiny.db` and `^`-obfuscated paths),
            // and extract any `file://` URL paths.
            let stripped: String = value
                .chars()
                .filter(|c| !matches!(c, '"' | '\'' | '^'))
                .collect();
            candidates.extend(extract_shell_paths(&stripped));
            for m in URL_RE.find_iter(value) {
                if let Some(p) = strip_file_url_prefix(m.as_str()) {
                    candidates.push(p.to_string());
                }
            }
            if cfg!(windows) {
                for tok in stripped.split_whitespace() {
                    if tok.starts_with('\\') && !tok.starts_with("\\\\") {
                        candidates.push(tok.to_string());
                    }
                    if let Some(alias) = msys_drive_alias(tok) {
                        candidates.push(alias);
                    }
                }
            }
        }
    }
    candidates.into_iter().find(|candidate| {
        let mut t = candidate.replace('\\', "/");
        if let Some(rest) = strip_file_url_prefix(&t) {
            t = rest.to_string();
        }
        let mut to_check = vec![t.clone()];
        if let Some(alias) = msys_drive_alias(&t) {
            to_check.push(alias);
        }
        let cwd_base = args
            .get("cwd")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(norm)
            .unwrap_or_else(|| root.clone());
        to_check.into_iter().any(|c| {
            let is_abs = ABSOLUTE_DRIVE_RE.is_match(&c) || c.starts_with('/');
            if !is_abs {
                return false;
            }
            let base = if cfg!(windows) && c.starts_with('/') && !c.starts_with("//") {
                &cwd_base
            } else {
                &root
            };
            let resolved = lexical_resolve(base, &c);
            let real = canonicalize_nearest(&resolved);
            let inner = resolved
                .strip_prefix(&format!("{root}/"))
                .or_else(|| real.strip_prefix(&format!("{root_real}/")));
            let Some(inner) = inner else {
                return false;
            };
            let name = inner.rsplit('/').next().unwrap_or(inner);
            let at_root = !inner.contains('/');
            (at_root && (name.starts_with("encryption.key") || name.starts_with("daemon.json")))
                || name == "allowed-dirs.json"
                || [".db", ".db-wal", ".db-shm", ".db-journal"]
                    .iter()
                    .any(|ext| name.ends_with(ext))
        })
    })
}

/// Structured-argument paths a tool call is asking to touch. Only covers
/// argument key names actually seen in tool schemas we know about (BigTiny's
/// own built-ins plus kitty-tools) — a tool whose schema uses some other key
/// name for a path (`src`, `output_path`, etc.) still isn't caught here, and
/// falls through to `check_containment`'s empty-candidates default (see its
/// doc comment) rather than being denied. Broadened defense-in-depth, not a
/// closed list: extend it whenever a new path-shaped key name shows up in a
/// registered MCP server's schema.
pub fn extract_candidate_paths(args: &Value) -> Vec<String> {
    let mut found = Vec::new();
    let obj = match args.as_object() {
        Some(o) => o,
        None => return found,
    };

    for key in &[
        "path",
        "file_path",
        "directory",
        "dir",
        "folder",
        "src",
        "source",
        "source_path",
        "target",
        "target_path",
        "dest",
        "dest_path",
        "destination",
        "from",
        "to",
        "output_path",
        "input_path",
        "filename",
        "filepath",
        // A working directory is a path like any other. (`lean_shell`'s own
        // `cwd` is judged by `agent::shell_scope`, which fills it in.)
        "cwd",
        "working_dir",
    ] {
        if let Some(value) = obj.get(*key).and_then(|v| v.as_str()) {
            if !value.is_empty() {
                found.push(value.to_string());
            }
        }
    }

    // Every element, not just the first — a call like
    // `{"paths": ["/allowed/x", "/etc/passwd"]}` must have both checked.
    if let Some(paths) = obj.get("paths").and_then(|v| v.as_array()) {
        for p in paths {
            if let Some(s) = p.as_str() {
                if !s.is_empty() {
                    found.push(s.to_string());
                }
            }
        }
    }

    found
}

/// `scheme://...` tokens in a shell command. Stripped before path
/// extraction: the drive-letter alternative in the extraction regex
/// otherwise matches the `s://` tail of `https://…` (and the `//host`
/// remnant matches the relative-path alternative), so a write-class command
/// containing an absolute URL (`curl https://…`, `git clone https://…`) was
/// hard-denied with no approval path. URLs are not filesystem paths.
static URL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"[A-Za-z][A-Za-z0-9+.-]*://[^\s"']+"#).unwrap());

/// Quoted Windows paths, bare drive-letter paths, and relative paths.
///
/// `Lazy` like its three neighbours in this file. This was recompiled once
/// per tool call, and a turn runs its tool calls concurrently, so every one
/// of them paid to build the same regex from scratch.
static SHELL_PATH_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#""([A-Za-z]:[^"]+)"|'([A-Za-z]:[^']+)'|([A-Za-z]:[\\/][^\s"\']+)|(\.{0,2}/[^\s\"']+)"#,
    )
    .unwrap()
});

/// A Windows command switch (`/d`, `/s`, `/q`, `/ab`), which the extraction
/// regex's POSIX-absolute alternative otherwise reads as a filesystem path.
///
/// This cost a real, reproducible failure: `lean_shell` is write-class, so a
/// path it "touches" outside the allowed set is *hard-denied* with no approval
/// path (`loop_::execute_one_tool_call`). `cd /d C:\chat\dir && …` therefore
/// extracted `/d`, found it outside every allowed directory, and refused the
/// command — telling the model it had tried to write somewhere it shouldn't
/// when it had done nothing of the kind. The model, correctly believing the
/// directory was allowed, retried variations until the turn was exhausted.
///
/// Deliberately narrow: one or two alphanumerics and nothing else. Real
/// single-segment absolutes worth guarding (`/etc`, `/bin`, `/usr`) are three
/// or more characters and still match, so this gives up no containment that
/// matters on either platform.
static WIN_SWITCH_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^/[A-Za-z0-9]{1,2}$").unwrap());

/// Best-effort extraction of literal filesystem paths from a shell command string.
fn extract_shell_paths(command: &str) -> Vec<String> {
    let scrubbed = URL_RE.replace_all(command, " ");
    SHELL_PATH_RE
        .captures_iter(&scrubbed)
        .filter_map(|caps| {
            caps.iter()
                .skip(1)
                .find(|c| c.is_some())
                .flatten()
                .map(|m| m.as_str().to_string())
        })
        .filter(|p| !WIN_SWITCH_RE.is_match(p))
        .collect()
}

/// True if every path this tool call touches resolves inside at least one of
/// `allowed_dirs`. There's no tool-schema registry here to tell a
/// non-filesystem call (a calculator, a web search) apart from a filesystem
/// call whose path arg just used a key name `extract_candidate_paths`
/// doesn't recognize — widen that function's key list before relying on
/// this as a hard boundary for a new tool with unusual argument names.
///
/// `strict` governs what happens when *no* path candidates are found at
/// all: `false` fails **open** (returns `true`) — the desktop default (see
/// `AgentConfig::sandbox_strict`), appropriate when an escalation on every
/// unrecognized call would be pure friction for a single user who *is* the
/// security boundary. `true` fails **closed** (returns `false`, forcing
/// `loop_.rs::execute_one_tool_call`'s HITL escalation) — for a host where
/// the daemon's own data root is the boundary, a false-positive escalation
/// is the safer failure mode than a silent bypass.
pub fn check_containment(args: &Value, allowed_dirs: &[String], strict: bool) -> bool {
    let mut candidates = extract_candidate_paths(args);

    for key in &["command", "cmd", "script"] {
        if let Some(value) = args
            .as_object()
            .and_then(|o| o.get(*key))
            .and_then(|v| v.as_str())
        {
            if !value.is_empty() {
                candidates.extend(extract_shell_paths(value));
            }
        }
    }

    if candidates.is_empty() {
        return !strict;
    }

    // Every app's calls pass here, limited or not: only `~`, which the tool
    // servers do expand, is set apart. `outside_paths` looks for more.
    candidates.iter().all(|p| {
        let home = p == "~" || p.starts_with("~/") || p.starts_with("~\\");
        !home && path_within_any(allowed_dirs, p)
    })
}

/// A path that starts at some home folder or environment variable: `~/x`,
/// `~name/x`, `%USERPROFILE%\x`, `$HOME/x`. Whoever opens it may expand it, so
/// it is never the folder of that name that joining it on would make of it.
/// Not a file that merely starts so (`~$draft.docx`, `$total.csv`).
fn is_home_relative(path: &str) -> bool {
    static HOME_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(
            r"^(?:~$|~[A-Za-z0-9._-]*[/\\]|%[A-Za-z_][A-Za-z0-9_()]*%|\$(?:env:)?[A-Za-z_][A-Za-z0-9_]*[/\\]|\$\{[^}]+\}|\$(?:HOME|USERPROFILE)$)",
        )
        .unwrap()
    });
    HOME_RE.is_match(path.trim())
}

/// The paths a call names that lie outside `allowed_dirs`. A relative one is
/// taken from the call's own `cwd` when that is absolute, and given back so.
pub fn outside_paths(args: &Value, allowed_dirs: &[String]) -> Vec<String> {
    let cwd = ["cwd", "working_dir"]
        .iter()
        .find_map(|k| args.get(*k).and_then(Value::as_str))
        .filter(|c| is_absolute(c));
    extract_candidate_paths(args)
        .into_iter()
        .map(|p| match cwd {
            Some(base) if !is_absolute(&p) && !is_home_relative(&p) => {
                lexical_resolve(&norm(base), &p)
            }
            _ => p,
        })
        .filter(|p| is_home_relative(p) || !path_within_any(allowed_dirs, p))
        .collect()
}

fn is_absolute(path: &str) -> bool {
    let path = path.replace('\\', "/");
    ABSOLUTE_DRIVE_RE.is_match(&path) || path.starts_with('/')
}

/// Whether a path a call names is in one of `scope`'s protected folders, or
/// is a folder holding one (which a search or a listing would walk into).
/// A home-relative path counts: where it leads is not known here.
pub fn reaches_protected(paths: &[String], scope: &shell_policy::Scope) -> bool {
    paths.iter().any(|p| {
        if is_home_relative(p) {
            return true;
        }
        let p = match scope.write.first() {
            Some(base) if !is_absolute(p) => lexical_resolve(base, p),
            _ => p.clone(),
        };
        if path_within_any(&scope.exempt, &p) {
            return false;
        }
        path_within_any(&scope.protected, &p)
            || (std::path::Path::new(&p).is_dir()
                && scope
                    .protected
                    .iter()
                    .any(|prot| path_within_any(std::slice::from_ref(&p), prot)))
    })
}

/// Home directory for the current user — `USERPROFILE` on Windows, `HOME`
/// elsewhere, with `KITTY_PLUGIN_HOME` taking priority over both. BigTiny
/// deliberately doesn't pull in a `dirs`-style crate just for this; these env
/// vars are the standard, and the paths built from them (the kitty-web/
/// kitty-tools cache dirs below) only need to *match* what those crates
/// themselves compute.
///
/// `KITTY_PLUGIN_HOME` has to come first because it's the one override that
/// actually changes the answer on Android: bionic's `getpwuid` reports `/data`
/// for `$HOME` there, which is unwritable and shared by every app on the
/// device, so `bigtiny_env.rs`'s `daemon_env` sets `KITTY_PLUGIN_HOME` to
/// Kitty's real app data dir before the daemon starts (see that env var's own
/// doc comment in `kitty-tools`' `paths.rs`, which resolves `home_dir()` in
/// exactly this order). Without checking it here too, this function and
/// `kitty-tools::paths::home_dir` disagreed about where "home" was on
/// Android — the cache dir the engine allowed never matched the
/// directory `kitty-tools` actually writes its cache under
/// (`~/.cache/lean-goose-mcp`), so every read of the daemon's own cached
/// scrape/search files failed containment and was force-escalated to a human
/// approval, on every single call.
pub(crate) fn home_dir() -> Option<std::path::PathBuf> {
    // A closure, not the bare `std::env::var_os` function item: that's
    // generic over `K: AsRef<OsStr>`, and rustc can't unify it with the
    // `impl Fn(&str) -> _` this function wants for every lifetime (a known
    // higher-ranked-trait-bound inference gap around generic function items).
    resolve_home(|key: &str| std::env::var_os(key))
}

/// The resolution order itself, taking its environment lookup as a parameter
/// so the priority order is testable without mutating real process
/// environment variables — `cargo test` runs this crate's tests in parallel
/// within one binary, and `std::env::set_var` isn't safe against a
/// concurrent reader (see `bigtiny_embedded.rs`'s own comment on that).
/// Mirrors `kitty-tools`' `paths::resolve_home`.
fn resolve_home(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<std::path::PathBuf> {
    // Filtered on the *string* form, not just non-empty `OsString`: Android
    // sets some of these to whitespace/empty rather than leaving them unset
    // (same reasoning as `kitty-tools::paths::resolve_home`, which this
    // mirrors).
    ["KITTY_PLUGIN_HOME", "USERPROFILE", "HOME"]
        .into_iter()
        .find_map(|key| env(key).filter(|v| v.to_str().is_none_or(|s| !s.trim().is_empty())))
        .map(std::path::PathBuf::from)
}

/// The effective allowed-directory set for a session.
/// Argument keys that name a filesystem path in kitty-tools' surface.
///
/// `cwd` is here as well as in `extract_candidate_paths` because a relative
/// working directory has to be resolved against the session's own before it can
/// be judged: unqualified, `lean_shell_ro` with `cwd: "src"` would be checked as
/// the literal string `src` and denied, while the model reasonably meant the
/// `src` inside the folder it is working in.
const PATH_ARG_KEYS: [&str; 2] = ["path", "cwd"];

/// Tools whose `path` argument is *optional*, and whose own default when it is
/// omitted is the tool process's working directory.
///
/// Rewriting only keys that are already present leaves exactly one hole, and
/// it is the one the model falls into first: `lean_analyze_workspace` with no
/// arguments at all. kitty-tools then defaults it to `"."`, which resolves
/// against the MCP child's inherited working directory — Kitty's launch
/// folder — so "show me what's here" answered with the app's own install
/// directory, and the model concluded it had no access to anything. Inserting
/// the session's `cwd` for these is the same correction the present-key path
/// already makes, applied to the absent-key case.
///
/// Deliberately a list, not "every `lean_` tool": inserting a `path` into a
/// tool that takes none would fail its schema validation.
const OPTIONAL_PATH_TOOLS: [&str; 2] = ["lean_analyze_workspace", "lean_file_search"];

/// Tools whose `cwd` is optional and defaults to the session's working
/// folder: the shell, which otherwise runs in the tool process's own folder
/// (Kitty's launch folder), so `dir` listed the wrong place and a relative
/// write landed outside the chat's folder unseen. With `cwd` filled in, the
/// shell's judgement (`agent::shell_scope`) has a folder to check too.
const OPTIONAL_CWD_TOOLS: [&str; 2] = ["lean_shell", "lean_shell_ro"];

/// Rewrite a relative `path` argument to be relative to the *session's*
/// working directory, returning whether anything changed.
///
/// kitty-tools resolves a relative path — including the `"."` that
/// `lean_analyze_workspace` uses as its default — against its own process
/// working directory. That process is an MCP child spawned without
/// `current_dir`, so it inherits Kitty's launch directory: listing `"."`
/// returned Kitty's app-data folder rather than the folder the user chose.
/// The session's `cwd` lives in its metadata and never reached the tool
/// process in any form, so there was no way for the model to get this right
/// except by guessing absolute paths.
///
/// Rewriting here rather than in kitty-tools is deliberate. The tool process
/// is shared by every session, so "the working directory" cannot be a
/// property of it; only the daemon knows which session a call belongs to. It
/// also keeps kitty-tools' own home-relative resolution intact, which Android
/// depends on.
///
/// Scoped to `lean_*` tools, `doc_open` and the `path` key: that is kitty-tools'
/// naming convention, and a third-party MCP server is free to use "path" for
/// something that is not a filesystem path at all (a JSON pointer, an API
/// route). Absolute and home-relative (`~`) paths are left exactly as written
/// — the model meant those literally.
pub fn qualify_relative_path_args(tool_name: &str, args: &mut Value, cwd: &str) -> bool {
    if cwd.is_empty() {
        return false;
    }
    if SANDBOX_TOOLS.contains(&tool_name) {
        return qualify_sandbox_args(tool_name, args, cwd);
    }
    if !tool_name.starts_with("lean_")
        && tool_name != "doc_open"
        && tool_name != crate::google::actions::DRIVE_SAVE
    {
        return false;
    }
    let Some(obj) = args.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    for key in PATH_ARG_KEYS {
        let Some(raw) = obj.get(key).and_then(|v| v.as_str()) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.starts_with('~') {
            continue;
        }
        // `has_root` as well as `is_absolute`: on Windows a POSIX-style
        // "/foo" is rooted but not absolute (no drive prefix), and joining it
        // onto the cwd would silently invent a path the model never asked for.
        let p = std::path::Path::new(trimmed);
        if p.is_absolute() || p.has_root() {
            continue;
        }
        let rel = trimmed
            .trim_start_matches("./")
            .trim_start_matches(".\\")
            .trim_end_matches('/')
            .trim_end_matches('\\');
        // Deliberately NOT `norm`: that case-folds on Windows for
        // *comparison* purposes, and this string is handed straight to the
        // tool as a real path — lowercasing the user's folder name in every
        // result and error message would be gratuitous noise. Only separators
        // and a trailing slash need normalizing here.
        let base = cwd.replace('\\', "/");
        let base = base.trim_end_matches('/');
        let qualified = if rel.is_empty() || rel == "." {
            base.to_string()
        } else {
            format!("{base}/{}", rel.replace('\\', "/"))
        };
        obj.insert(key.to_string(), Value::String(qualified));
        changed = true;
    }
    // The absent-key case (see `OPTIONAL_PATH_TOOLS`). Runs after the loop so
    // an explicitly supplied `path` — relative or absolute — always wins.
    if OPTIONAL_PATH_TOOLS.contains(&tool_name) && !obj.get("path").is_some_and(|v| v.is_string()) {
        obj.insert(
            "path".to_string(),
            Value::String(cwd.replace('\\', "/").trim_end_matches('/').to_string()),
        );
        changed = true;
    }
    if OPTIONAL_CWD_TOOLS.contains(&tool_name)
        && !obj
            .get("cwd")
            .and_then(Value::as_str)
            .is_some_and(|c| !c.trim().is_empty())
    {
        obj.insert(
            "cwd".to_string(),
            Value::String(cwd.replace('\\', "/").trim_end_matches('/').to_string()),
        );
        changed = true;
    }
    changed
}

/// The sandbox tools (kitty-wasm) and the folders they are handed.
///
/// `workspace` is mounted read-write into the guest at `/work`, so it is held
/// to a write tool's rule: inside the session's allowed folders or refused
/// ([`workspace_outside`]). Before, nothing here or in the apps' approval
/// checks read it, and kitty-wasm itself only required it to be inside the
/// home folder, so a call could mount the whole home folder read-write and
/// run code that changed anything in it, approved without asking.
/// `module_path` is read and compiled, so like any read outside the session's
/// folders it asks first ([`module_outside`]).
///
/// Neither key joins `extract_candidate_paths`: other servers use
/// "workspace" for things that are not folders (a team or an account).
pub const SANDBOX_TOOLS: [&str; 2] = ["execute_math_python", "wasm_run_module"];

/// A sandbox tool's non-empty string argument `key`.
fn sandbox_arg<'a>(tool_name: &str, args: &'a Value, key: &str) -> Option<&'a str> {
    if !SANDBOX_TOOLS.contains(&tool_name) {
        return None;
    }
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Whether a sandbox tool asks to mount a folder outside `allowed_dirs` (or
/// inside a read-only `chat_stores` folder, or with an ADS suffix).
pub fn workspace_outside(tool_name: &str, args: &Value, allowed_dirs: &[String]) -> bool {
    sandbox_arg(tool_name, args, "workspace")
        .is_some_and(|w| has_windows_ads(w) || !path_within_any(allowed_dirs, w))
}

/// Whether `wasm_run_module` asks to run a module outside `allowed_dirs`.
pub fn module_outside(tool_name: &str, args: &Value, allowed_dirs: &[String]) -> bool {
    sandbox_arg(tool_name, args, "module_path")
        .is_some_and(|m| has_windows_ads(m) || !path_within_any(allowed_dirs, m))
}

/// `raw` made absolute against `cwd`, or `None` when it already is (or is
/// home-relative) and should be left as written.
fn qualified_against(raw: &str, cwd: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('~') {
        return None;
    }
    let p = std::path::Path::new(trimmed);
    if p.is_absolute() || p.has_root() {
        return None;
    }
    let rel = trimmed
        .trim_start_matches("./")
        .trim_start_matches(".\\")
        .trim_end_matches('/')
        .trim_end_matches('\\');
    let base = cwd.replace('\\', "/");
    let base = base.trim_end_matches('/');
    Some(if rel.is_empty() || rel == "." {
        base.to_string()
    } else {
        format!("{base}/{}", rel.replace('\\', "/"))
    })
}

/// [`qualify_relative_path_args`] for the sandbox tools: a relative
/// `workspace` or `module_path` is made absolute against the session's
/// working directory, and `execute_math_python` without a `workspace` gets
/// that directory, so the chat's files are at `/work` without the model
/// having to know it must ask. Only when the directory exists: kitty-wasm
/// refuses a missing one, and a call that would have worked without a mount
/// must not start failing because of the default.
fn qualify_sandbox_args(tool_name: &str, args: &mut Value, cwd: &str) -> bool {
    let Some(obj) = args.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    for key in ["workspace", "module_path"] {
        let Some(q) = obj
            .get(key)
            .and_then(Value::as_str)
            .and_then(|raw| qualified_against(raw, cwd))
        else {
            continue;
        };
        obj.insert(key.to_string(), Value::String(q));
        changed = true;
    }
    let has_workspace = obj
        .get("workspace")
        .and_then(Value::as_str)
        .is_some_and(|w| !w.trim().is_empty());
    if tool_name == "execute_math_python" && !has_workspace && std::path::Path::new(cwd).is_dir() {
        obj.insert(
            "workspace".to_string(),
            Value::String(cwd.replace('\\', "/").trim_end_matches('/').to_string()),
        );
        changed = true;
    }
    changed
}

///
/// `chat_stores` is the session's own chat folder under each of Kitty's tool
/// servers ([`chat_store_dirs`]). The engine's data root used to be here
/// instead, and with it every app's plugin home: each session could read and
/// write every other chat's and app's downloads, saved searches and
/// scratchpad, and the engine's logs, without asking.
/// Writable folders for a session (excludes read-only `chat_stores`, which
/// must not be mounted read-write as a Python `workspace`).
pub fn writable_dirs_for_session(metadata: &Value) -> Vec<String> {
    allowed_dirs_for_session(metadata, &[])
}

pub fn allowed_dirs_for_session(metadata: &Value, chat_stores: &[String]) -> Vec<String> {
    let mut dirs = Vec::new();

    if let Some(chat_dir) = metadata.get("chat_dir").and_then(|v| v.as_str()) {
        dirs.push(chat_dir.to_string());
    }
    dirs.extend(chat_stores.iter().cloned());

    // The session's working directory is always writable. This used to be
    // gated on `metadata.mode == "agentic"`, but the chat/agent mode was
    // removed (H1) — with no mode stamped, that gate silently stopped allowing
    // the cwd at all, so a model's file tools could no longer create artifacts
    // in the chat folder. Allowing cwd unconditionally is the widening H1
    // intended ("cwd is always allowed"); the folder is the session's own
    // private per-chat directory (or a folder the user explicitly chose), so
    // writing there is exactly what tool calls are for.
    if let Some(cwd) = metadata.get("cwd").and_then(|v| v.as_str()) {
        dirs.push(cwd.to_string());
    }

    // Every working folder set during this session, not just the current one.
    //
    // `cwd` holds only the folder in force *now*, so switching the pill used to
    // silently revoke the previous one — mid-task, with no notice, and with the
    // model's next read of a file it had been working on turning into an
    // approval prompt. A user who points Kitty at a second folder is adding a
    // place to work, not withdrawing the first. Accumulated (union, never
    // pruned) by `routes::chat::update_config`, and revocable one entry at a
    // time from the working-directory pill.
    if let Some(paths) = metadata.get("working_dirs").and_then(|v| v.as_array()) {
        for p in paths {
            if let Some(s) = p.as_str() {
                if !s.is_empty() {
                    dirs.push(s.to_string());
                }
            }
        }
    }

    // Files the user explicitly attached to a turn (drag-and-drop / paste). Each
    // is an absolute path that is, by construction, outside the session's
    // chat_dir/cwd — so without this it would force a HITL approval every time
    // the model reached for it, which is exactly the friction users hit ("models
    // can't find attached files without approval"). The user handing us the file
    // *is* the authorization; an exact file path added here allows reading that
    // one file (`path_within_any`'s `resolved == base` case) without widening to
    // its directory. Accumulated in metadata by `run_inner`, so an attachment
    // stays reachable on later turns too.
    if let Some(paths) = metadata.get("attached_paths").and_then(|v| v.as_array()) {
        for p in paths {
            if let Some(s) = p.as_str() {
                if !s.is_empty() {
                    dirs.push(s.to_string());
                }
            }
        }
    }

    // Normalised and de-duplicated. `cwd` is almost always also `chat_dir`, and
    // a folder can be both the working directory and an attachment, so the raw
    // list repeats itself — which makes `path_within_any` do the same
    // comparison several times per tool call, and makes the "you may write to
    // {first two}" denial message list one directory twice. `norm` is the same
    // function containment compares with, so de-duplicating on it cannot change
    // which paths are allowed.
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|d| !d.is_empty() && seen.insert(norm(d)));

    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The regression this module exists to prevent: on Android,
    /// `KITTY_PLUGIN_HOME` must win over `USERPROFILE`/`HOME` (bionic's
    /// `$HOME` there is the unhelpful, unwritable `/data`), or this crate's
    /// notion of "home" disagrees with `kitty-tools`'/`kitty-web`'s — and every
    /// read of their own cache files (`~/.cache/lean-goose-mcp/...`) fails
    /// containment and is force-escalated to a human approval, every time.
    #[test]
    fn kitty_plugin_home_wins_over_userprofile_and_home() {
        let env = |key: &str| match key {
            "KITTY_PLUGIN_HOME" => {
                Some(std::ffi::OsString::from("/data/user/0/com.kitty.app/Kitty"))
            }
            "HOME" => Some(std::ffi::OsString::from("/data")),
            "USERPROFILE" => Some(std::ffi::OsString::from(r"C:\Users\someone")),
            _ => None,
        };
        assert_eq!(
            resolve_home(env),
            Some(std::path::PathBuf::from("/data/user/0/com.kitty.app/Kitty"))
        );
    }

    /// Android sets some of these to the empty string rather than leaving
    /// them unset — a blank override must not shadow a real fallback.
    #[test]
    fn a_blank_kitty_plugin_home_is_skipped_not_used() {
        let env = |key: &str| match key {
            "KITTY_PLUGIN_HOME" => Some(std::ffi::OsString::from("   ")),
            "HOME" => Some(std::ffi::OsString::from("/home/real")),
            _ => None,
        };
        assert_eq!(
            resolve_home(env),
            Some(std::path::PathBuf::from("/home/real"))
        );
    }

    /// With no `KITTY_PLUGIN_HOME` set at all (every non-Android host),
    /// resolution falls through to `USERPROFILE`/`HOME` exactly as before —
    /// the desktop path this change must not disturb.
    #[test]
    fn resolution_falls_through_to_userprofile_and_home_when_unset() {
        let env = |key: &str| match key {
            "USERPROFILE" => Some(std::ffi::OsString::from(r"C:\Users\someone")),
            _ => None,
        };
        assert_eq!(
            resolve_home(env),
            Some(std::path::PathBuf::from(r"C:\Users\someone"))
        );
    }

    #[test]
    fn the_engines_own_files_are_recognized() {
        let root = "/srv/bigtiny";
        let hit = |args: serde_json::Value| daemon_internal_path(&args, root);
        for path in [
            "/srv/bigtiny/encryption.key",
            "/srv/bigtiny/encryption.key.dpapi",
            "/srv/bigtiny/daemon.json",
            "/srv/bigtiny/bigtiny.db",
            "/srv/bigtiny/bigtiny.db-wal",
            "/srv/bigtiny/apps/kitty/pathway.db",
            "/srv/bigtiny/apps/kitty/allowed-dirs.json",
            "/srv/bigtiny/apps/kitty/chats/../../../encryption.key",
        ] {
            assert_eq!(hit(json!({"path": path})).as_deref(), Some(path), "{path}");
        }
        assert!(hit(json!({"command": "cat /srv/bigtiny/encryption.key"})).is_some());

        // The chat folders and caches under the same root stay reachable.
        for path in [
            "/srv/bigtiny/apps/kitty/chats/notes.md",
            "/srv/bigtiny/apps/kitty/plugin-home/daemon.json",
            "/srv/bigtiny/daemon.log",
            "/home/user/project/app.db",
            "/srv/bigtiny-other/encryption.key",
        ] {
            assert_eq!(hit(json!({"path": path})), None, "{path}");
        }
        assert_eq!(daemon_internal_path(&json!({"path": "/x/encryption.key"}), ""), None);
    }

    #[test]
    fn test_path_within_any_simple() {
        let bases = vec!["/home/user/project".to_string()];
        assert!(path_within_any(&bases, "/home/user/project/src/main.rs"));
        assert!(!path_within_any(&bases, "/home/user/other/main.rs"));
    }

    #[test]
    fn test_path_within_any_with_traversal() {
        let bases = vec!["/home/user/project".to_string()];
        assert!(!path_within_any(
            &bases,
            "/home/user/project/../other/main.rs"
        ));
        assert!(path_within_any(
            &bases,
            "/home/user/project/src/../../project/file.rs"
        ));
    }

    #[test]
    fn test_path_within_any_relative() {
        let bases = vec!["/home/user/project".to_string()];
        assert!(path_within_any(&bases, "src/main.rs"));
    }

    #[test]
    fn test_extract_candidate_paths() {
        let args = json!({
            "path": "/home/user/test.txt",
            "file_path": "/home/user/other.txt"
        });
        let paths = extract_candidate_paths(&args);
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0], "/home/user/test.txt");
    }

    #[test]
    fn test_check_containment_allowed() {
        let args = json!({
            "path": "/home/user/project/src/main.rs"
        });
        let dirs = vec!["/home/user/project".to_string()];
        assert!(check_containment(&args, &dirs, false));
        assert!(check_containment(&args, &dirs, true));
    }

    #[test]
    fn test_check_containment_denied() {
        let args = json!({
            "path": "/etc/passwd"
        });
        let dirs = vec!["/home/user/project".to_string()];
        assert!(!check_containment(&args, &dirs, false));
        assert!(!check_containment(&args, &dirs, true));
    }

    #[test]
    fn test_allowed_dirs_for_session() {
        // No `mode` in metadata (the chat/agent mode was removed) — the cwd
        // must still be allowed so tool calls can write artifacts into the
        // chat folder.
        let metadata = json!({
            "chat_dir": "/home/user/chat",
            "cwd": "/home/user/work"
        });
        let store = "/apps/kitty/plugin-home/.cache/kitty-chats/s1".to_string();
        let dirs = allowed_dirs_for_session(&metadata, std::slice::from_ref(&store));
        assert!(dirs.contains(&"/home/user/chat".to_string()));
        assert!(dirs.contains(&store));
        assert!(
            dirs.contains(&"/home/user/work".to_string()),
            "cwd must be writable regardless of mode, got {dirs:?}"
        );
    }

    #[test]
    fn test_allowed_dirs_hold_neither_os_temp_nor_shared_caches() {
        let metadata = json!({"chat_dir": "/home/user/chat"});
        let dirs = allowed_dirs_for_session(&metadata, &[]);

        // The OS temp dir is NOT granted. Nothing in kitty-tools writes there
        // outside its own tests, so the grant covered none of our own work
        // while handing the model every other process's temp files.
        let temp = std::env::temp_dir().to_string_lossy().replace('\\', "/");
        assert!(
            !dirs.contains(&temp),
            "the OS temp dir must not be granted wholesale, got {dirs:?}"
        );
        // Nor any folder every chat shares.
        assert!(
            !dirs.iter().any(|d| d.contains(".cache/")),
            "no shared cache may be granted, got {dirs:?}"
        );
        assert_eq!(dirs, vec!["/home/user/chat".to_string()]);
    }

    /// A chat reaches its own downloads and searches, and no other chat's.
    #[test]
    fn a_chat_reaches_its_own_folder_and_no_other() {
        let homes = [std::path::Path::new("/apps/kitty/plugin-home")];
        let mine = chat_store_dirs(homes, "chat-a");
        assert_eq!(
            mine,
            vec!["/apps/kitty/plugin-home/.cache/kitty-chats/chat-a"]
        );
        let dirs = allowed_dirs_for_session(&json!({"chat_dir": "/c"}), &mine);
        assert!(path_within_any(
            &dirs,
            "/apps/kitty/plugin-home/.cache/kitty-chats/chat-a/downloads/x.pdf"
        ));
        for other in [
            "/apps/kitty/plugin-home/.cache/kitty-chats/chat-b/downloads/x.pdf",
            "/apps/kitty/plugin-home/.cache/kitty-chats/chat-a2/downloads/x.pdf",
            "/apps/kitty/plugin-home/.cache/lean-goose-mcp/x.pdf",
            "/apps/bacon/plugin-home/.cache/kitty-chats/chat-a/downloads/x.pdf",
        ] {
            assert!(
                !path_within_any(&dirs, other),
                "{other} must not be allowed"
            );
        }
    }

    #[test]
    fn a_session_works_in_its_parents_chat_folder() {
        assert_eq!(tool_scope(&json!({}), "root-1"), "root-1");
        let mut child = json!({"cwd": "/c"});
        inherit_tool_scope(&json!({}), "root-1", &mut child);
        assert_eq!(tool_scope(&child, "child-9"), "root-1");
        // A grandchild (a branch of a branch) keeps the original chat.
        let mut grandchild = json!({});
        inherit_tool_scope(&child, "child-9", &mut grandchild);
        assert_eq!(tool_scope(&grandchild, "g-3"), "root-1");
    }

    #[test]
    fn a_scope_is_always_a_plain_folder_name() {
        assert_eq!(safe_scope("3f2a-b_c"), "3f2a-b_c");
        for raw in ["../x", "a/b", "C:\\x", "", &"x".repeat(65)] {
            let s = safe_scope(raw);
            assert!(s.starts_with('h') && s.len() == 17, "{raw:?} -> {s}");
        }
        assert_eq!(safe_scope("../x"), safe_scope("../x"), "stable");
    }

    #[test]
    fn test_check_containment_checks_every_paths_array_element() {
        let args = json!({
            "paths": ["/home/user/project/ok.rs", "/etc/passwd"]
        });
        let dirs = vec!["/home/user/project".to_string()];
        assert!(!check_containment(&args, &dirs, false));
    }

    #[test]
    fn test_extract_candidate_paths_recognizes_common_alt_key_names() {
        let args = json!({"src": "/a", "dest": "/b", "output_path": "/c"});
        let paths = extract_candidate_paths(&args);
        assert_eq!(
            paths,
            vec!["/a".to_string(), "/b".to_string(), "/c".to_string()]
        );
    }

    #[test]
    fn test_check_containment_no_paths_fails_open_by_default() {
        let args = json!({
            "operation": "calculate",
            "x": 1,
            "y": 2
        });
        let dirs = vec!["/home/user/project".to_string()];
        assert!(check_containment(&args, &dirs, false));
    }

    #[test]
    fn test_check_containment_no_paths_fails_closed_when_strict() {
        let args = json!({
            "operation": "calculate",
            "x": 1,
            "y": 2
        });
        let dirs = vec!["/home/user/project".to_string()];
        assert!(!check_containment(&args, &dirs, true));
    }

    /// Regression: the shell-path regex matched the `s://` tail of
    /// `https://…` as a drive-letter path (and `//host` as a relative one),
    /// so a write-class shell command containing an absolute URL was
    /// hard-denied with no approval path. URLs must be stripped before path
    /// extraction.
    #[test]
    fn test_extract_shell_paths_ignores_absolute_urls() {
        assert!(extract_shell_paths("curl https://example.com").is_empty());
        assert!(extract_shell_paths("git clone https://github.com/org/repo.git").is_empty());
        assert!(
            extract_shell_paths("curl -X POST 'https://api.example.com/v1' -d '{}'").is_empty()
        );
    }

    /// Real Windows paths in a command must still be extracted — including
    /// alongside a URL in the same command.
    #[test]
    fn test_extract_shell_paths_still_finds_real_paths() {
        let paths = extract_shell_paths(r"curl -o C:\Users\x\out.txt https://example.com");
        assert_eq!(paths, vec!["C:\\Users\\x\\out.txt".to_string()]);

        let paths = extract_shell_paths(r#"type "C:\Users\x\file.txt""#);
        assert_eq!(paths, vec!["C:\\Users\\x\\file.txt".to_string()]);
    }

    /// The containment-level view of the URL fix: `curl https://…` produces
    /// no path candidates at all, so the desktop (non-strict) default fails
    /// open instead of hard-denying.
    #[test]
    fn test_check_containment_url_only_shell_command_is_not_denied() {
        let args = json!({"command": "curl https://example.com"});
        let dirs = vec!["C:\\chat".to_string()];
        assert!(check_containment(&args, &dirs, false));
    }

    /// `norm` case-folds only on Windows, where the filesystem itself is
    /// case-insensitive.
    #[cfg(windows)]
    #[test]
    fn test_norm_lowercases_on_windows() {
        assert_eq!(norm("C:\\Users\\Foo\\"), "c:/users/foo");
    }

    /// On case-sensitive hosts (Android/Linux) folding case made two
    /// different directories compare equal — fail-open containment.
    #[cfg(not(windows))]
    #[test]
    fn test_norm_preserves_case_on_case_sensitive_hosts() {
        assert_eq!(norm("/home/User/Project/"), "/home/User/Project");
        let bases = vec!["/home/User/project".to_string()];
        assert!(!path_within_any(&bases, "/home/user/project/evil"));
    }

    /// The bug this exists for: `lean_analyze_workspace` defaults `path` to
    /// "." and kitty-tools resolves that against its own process working
    /// directory — Kitty's launch folder — so the model was shown app-data
    /// instead of the folder the user chose, did not recognize it, and kept
    /// guessing.
    #[test]
    fn a_bare_dot_becomes_the_session_working_directory() {
        let mut args = json!({"path": "."});
        assert!(qualify_relative_path_args(
            "lean_analyze_workspace",
            &mut args,
            "C:/Users/me/Labs"
        ));
        assert_eq!(args["path"], json!("C:/Users/me/Labs"));
    }

    /// The hole the bare-dot fix left open. `lean_analyze_workspace`'s `path`
    /// is optional, and `qualify_relative_path_args` only ever rewrote keys
    /// that were already present — so a model calling it with *no arguments*
    /// bypassed the correction entirely and got kitty-tools' own default of
    /// `"."`, resolved against the tool process's inherited working directory
    /// (Kitty's install folder). "Show me what's here" answered with the app's
    /// own directory, and the model concluded it had access to nothing.
    #[test]
    fn an_omitted_optional_path_becomes_the_session_working_directory() {
        let mut args = json!({});
        assert!(qualify_relative_path_args(
            "lean_analyze_workspace",
            &mut args,
            "C:/Users/me/Labs"
        ));
        assert_eq!(args["path"], json!("C:/Users/me/Labs"));
    }

    /// An explicitly supplied path always wins over the inserted default,
    /// whether it is relative (qualified against cwd) or absolute (untouched).
    #[test]
    fn an_explicit_path_is_never_overwritten_by_the_default() {
        let mut rel = json!({"path": "src"});
        qualify_relative_path_args("lean_analyze_workspace", &mut rel, "C:/proj");
        assert_eq!(rel["path"], json!("C:/proj/src"));

        // A drive letter makes a path absolute only on Windows.
        let elsewhere = if cfg!(windows) {
            "D:/elsewhere"
        } else {
            "/elsewhere"
        };
        let mut abs = json!({"path": elsewhere});
        qualify_relative_path_args("lean_analyze_workspace", &mut abs, "C:/proj");
        assert_eq!(abs["path"], json!(elsewhere));
    }

    /// Only tools that actually take an optional `path` get one inserted:
    /// adding the key to a tool with no such argument would fail its schema.
    #[test]
    fn no_path_is_invented_for_tools_that_take_none() {
        let mut args = json!({"query": "cats"});
        assert!(!qualify_relative_path_args(
            "lean_web_search",
            &mut args,
            "C:/proj"
        ));
        assert!(args.get("path").is_none());

        let mut shell = json!({"command": "dir"});
        qualify_relative_path_args("lean_shell", &mut shell, "C:/proj");
        assert!(shell.get("path").is_none());
    }

    /// Windows command switches are not filesystem paths. `lean_shell` is
    /// write-class, so a "path" it touches outside the allowed set is
    /// *hard-denied* with no approval route — which meant a plain
    /// `cd /d <allowed dir>` was refused as an attempted out-of-scope write.
    #[test]
    fn windows_switches_are_not_extracted_as_paths() {
        let allowed = vec!["C:/Users/me/chats/abc".to_string()];
        for command in [
            r"cd /d C:\Users\me\chats\abc && dir",
            "dir /s C:/Users/me/chats/abc",
            "del /q C:/Users/me/chats/abc/tmp.txt",
        ] {
            assert!(
                check_containment(&json!({ "command": command }), &allowed, false),
                "{command:?} must not be read as touching a path outside the allowed set"
            );
        }
    }

    /// The narrowness of that exclusion: a real single-segment absolute path is
    /// three or more characters and must still be extracted and judged.
    #[test]
    fn real_absolute_paths_are_still_extracted() {
        let allowed = vec!["C:/Users/me/chats/abc".to_string()];
        for command in ["cat /etc/passwd", "rm -rf /usr/local", "cp x /bin/sh"] {
            assert!(
                !check_containment(&json!({ "command": command }), &allowed, false),
                "{command:?} must still be caught as reaching outside"
            );
        }
    }

    #[test]
    fn a_page_is_saved_only_for_a_session_with_both_document_tools() {
        let tools = |names: &[&str]| -> Vec<crate::models::mcp::ToolDefinition> {
            names
                .iter()
                .map(|n| {
                    serde_json::from_value(json!({
                        "name": n, "description": "", "input_schema": {}, "server_id": "s"
                    }))
                    .unwrap()
                })
                .collect()
        };
        assert!(offers_docs(&tools(&[
            "doc_find",
            "doc_open",
            "doc_read",
            "lean_web_scrape"
        ])));
        // `/deepresearch`'s stage, or a chat whose tools server is off.
        assert!(!offers_docs(&tools(&[
            "lean_doc_search",
            "lean_web_scrape"
        ])));
        assert!(!offers_docs(&tools(&["doc_open", "lean_web_scrape"])));
    }

    /// `target` is on the list of path arguments, and `doc_read`'s is a
    /// section or passage: it must never look like a place outside the chat.
    #[test]
    fn a_section_target_is_never_taken_for_a_path_outside_the_chat() {
        let dir = tempfile::tempdir().unwrap();
        let allowed = vec![dir.path().to_string_lossy().into_owned()];
        for target in ["s2.1", "s2-s5", "p12-p15", "p12,p40", "next", "§3"] {
            let args = json!({"document": "d1a2b3", "target": target});
            assert!(check_containment(&args, &allowed, true), "{target}");
        }
        let mut open = json!({"path": "work/notes.md"});
        assert!(qualify_relative_path_args(
            "doc_open",
            &mut open,
            "C:/Chats/one"
        ));
        assert_eq!(open["path"], "C:/Chats/one/work/notes.md");
        let mut read = json!({"document": "d1a2b3", "target": "s2"});
        assert!(!qualify_relative_path_args(
            "doc_read",
            &mut read,
            "C:/Chats/one"
        ));
    }

    #[test]
    fn relative_paths_are_qualified_and_separators_normalized() {
        for (input, want) in [
            ("src", "C:/proj/src"),
            ("./src", "C:/proj/src"),
            ("src/main.rs", "C:/proj/src/main.rs"),
            (r"src\main.rs", "C:/proj/src/main.rs"),
            ("", "C:/proj"),
        ] {
            let mut args = json!({ "path": input });
            qualify_relative_path_args("lean_file_read", &mut args, "C:/proj");
            assert_eq!(args["path"], json!(want), "input {input:?}");
        }
    }

    /// An absolute or home-relative path is what the model literally meant;
    /// silently reparenting it under the cwd would invent a path nobody asked
    /// for and turn a clear "not found" into a confusing one.
    /// A path whose start someone else expands leads nobody knows where; a file
    /// that merely starts with the same character does not.
    #[test]
    fn a_path_from_a_home_or_a_variable_is_outside() {
        let allowed = vec!["/chat".to_string()];
        let outside = |p: &str| !outside_paths(&json!({ "path": p }), &allowed).is_empty();
        for p in [
            "~",
            "~/x",
            "~bob/x",
            "~\\x",
            "%USERPROFILE%\\x",
            "%ProgramFiles(x86)%",
            "$HOME/x",
            "$HOME",
            "$env:USERPROFILE\\x",
            "${HOME}/x",
        ] {
            assert!(outside(p), "{p}");
        }
        for p in [
            "~$draft.docx",
            "$total.csv",
            "100%.txt",
            "a/~b",
            "50% off%.md",
        ] {
            assert!(!outside(p), "{p}");
        }
        // For an app that sets no limits, only `~` is set apart.
        let contained = |p: &str| check_containment(&json!({ "path": p }), &allowed, false);
        assert!(!contained("~/x"));
        assert!(contained("$HOME/x"));
    }

    /// A relative path is where the call's own folder puts it.
    #[test]
    fn a_relative_path_is_taken_from_the_call_s_own_folder() {
        let allowed = vec!["/chat".to_string()];
        let args = json!({"cwd": "/chat/a", "src": "../../etc/x", "dest": "../b"});
        assert_eq!(outside_paths(&args, &allowed), vec!["/etc/x".to_string()]);
    }

    #[test]
    fn absolute_and_home_relative_paths_are_left_alone() {
        for input in [
            "/etc/hosts",
            "~/notes.md",
            // Drive letters and shares are absolute only on Windows.
            #[cfg(windows)]
            "C:/elsewhere/file.txt",
            #[cfg(windows)]
            r"\\server\share\f.txt",
        ] {
            let mut args = json!({ "path": input });
            assert!(
                !qualify_relative_path_args("lean_file_read", &mut args, "C:/proj"),
                "input {input:?} must not be rewritten"
            );
            assert_eq!(args["path"], json!(input));
        }
    }

    /// Scoped to kitty-tools' `lean_` namespace: a third-party MCP server is
    /// free to use "path" for a JSON pointer or an API route, and rewriting
    /// that into a filesystem path would corrupt the call.
    #[test]
    fn other_servers_arguments_are_untouched() {
        let mut args = json!({"path": "/users/me"});
        assert!(!qualify_relative_path_args(
            "github_get",
            &mut args,
            "C:/proj"
        ));
        assert_eq!(args["path"], json!("/users/me"));

        // No cwd to qualify against is also a no-op, not a panic.
        let mut args = json!({"path": "."});
        assert!(!qualify_relative_path_args("lean_file_read", &mut args, ""));
    }

    /// A `cwd` argument is a path like any other: without it as a recognised
    /// key, a tool run in a folder would carry no path candidates at all and
    /// `check_containment` would fall open.
    #[test]
    fn test_a_cwd_argument_is_containment_checked() {
        let allowed = vec!["/home/user/project".to_string()];
        assert!(check_containment(
            &json!({"command": "ls", "cwd": "/home/user/project/src"}),
            &allowed,
            false
        ));
        assert!(
            !check_containment(&json!({"command": "ls", "cwd": "/etc"}), &allowed, false),
            "a cwd outside the allowed set must not pass containment"
        );
    }

    /// Switching the working folder adds, never revokes. A model mid-task in
    /// the first folder must not silently lose it when the user points the pill
    /// somewhere else.
    #[test]
    fn test_working_dirs_accumulate_across_a_folder_change() {
        let metadata = json!({
            "chat_dir": "/home/user/chat",
            "cwd": "/home/user/second",
            "working_dirs": ["/home/user/first", "/home/user/second"],
        });
        let dirs = allowed_dirs_for_session(&metadata, &[]);
        assert!(
            path_within_any(&dirs, "/home/user/first/notes.md"),
            "the previous working folder must stay reachable, got {dirs:?}"
        );
        assert!(path_within_any(&dirs, "/home/user/second/notes.md"));
    }

    /// An attached *file* allows that file alone. Widening to its directory
    /// would turn "the user handed me this document" into "the user handed me
    /// their whole Downloads folder".
    #[test]
    fn test_an_attached_file_does_not_widen_to_its_directory() {
        let metadata = json!({
            "chat_dir": "/home/user/chat",
            "attached_paths": ["/home/user/docs/report.pdf"],
        });
        let dirs = allowed_dirs_for_session(&metadata, &[]);
        assert!(path_within_any(&dirs, "/home/user/docs/report.pdf"));
        assert!(
            !path_within_any(&dirs, "/home/user/docs/private.pdf"),
            "a sibling of an attached file must not be readable, got {dirs:?}"
        );
    }

    /// An attached *directory* does widen to its subtree — that is what
    /// dropping a folder means, and the companion to the test above.
    #[test]
    fn test_an_attached_directory_widens_to_its_subtree() {
        let metadata = json!({
            "chat_dir": "/home/user/chat",
            "attached_paths": ["/home/user/project"],
        });
        let dirs = allowed_dirs_for_session(&metadata, &[]);
        assert!(path_within_any(&dirs, "/home/user/project/src/main.rs"));
    }

    /// `cwd` is almost always also `chat_dir`, and a folder is often both the
    /// working directory and an attachment. Repeats cost a redundant comparison
    /// per tool call and make the "you may write to {first two}" denial name one
    /// directory twice.
    #[test]
    fn test_allowed_dirs_are_deduplicated() {
        let metadata = json!({
            "chat_dir": "/home/user/chat",
            "cwd": "/home/user/chat",
            "working_dirs": ["/home/user/chat"],
            "attached_paths": ["/home/user/chat"],
        });
        let dirs = allowed_dirs_for_session(&metadata, &[]);
        let chat_entries = dirs
            .iter()
            .filter(|d| d.contains("/home/user/chat"))
            .count();
        assert_eq!(chat_entries, 1, "expected one entry, got {dirs:?}");
    }

    /// The chat's folder is opened to Python without the model asking.
    #[test]
    fn python_gets_the_session_folder_as_its_workspace() {
        let dir = std::env::temp_dir().join(format!("bt-sbx-ws-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_string_lossy().replace('\\', "/");

        let mut args = json!({"code": "result = 1"});
        assert!(qualify_relative_path_args(
            "execute_math_python",
            &mut args,
            &cwd
        ));
        assert_eq!(args["workspace"], cwd.as_str());

        // A null or empty one counts as absent.
        let mut args = json!({"code": "1", "workspace": null});
        qualify_relative_path_args("execute_math_python", &mut args, &cwd);
        assert_eq!(args["workspace"], cwd.as_str());

        // A relative one is made absolute; an absolute one is left alone.
        let mut args = json!({"code": "1", "workspace": "data"});
        qualify_relative_path_args("execute_math_python", &mut args, &cwd);
        assert_eq!(args["workspace"], format!("{cwd}/data"));
        let mut args = json!({"code": "1", "workspace": "/elsewhere"});
        assert!(!qualify_relative_path_args(
            "execute_math_python",
            &mut args,
            &cwd
        ));
        assert_eq!(args["workspace"], "/elsewhere");

        // wasm_run_module gets its paths qualified but no default mount.
        let mut args = json!({"module_path": "tool.wasm"});
        qualify_relative_path_args("wasm_run_module", &mut args, &cwd);
        assert_eq!(args["module_path"], format!("{cwd}/tool.wasm"));
        assert!(args.get("workspace").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A folder that does not exist is not mounted by default: kitty-wasm
    /// would refuse the call, which worked before without a mount.
    #[test]
    fn a_missing_session_folder_is_not_mounted() {
        let mut args = json!({"code": "1"});
        assert!(!qualify_relative_path_args(
            "execute_math_python",
            &mut args,
            "/definitely/not/a/folder/here"
        ));
        assert!(args.get("workspace").is_none());
    }

    #[test]
    fn a_workspace_outside_the_sessions_folders_is_caught() {
        let allowed = vec!["/home/user/chat".to_string()];
        let inside = json!({"code": "1", "workspace": "/home/user/chat/data"});
        let outside = json!({"code": "1", "workspace": "/home/user"});
        assert!(!workspace_outside("execute_math_python", &inside, &allowed));
        assert!(workspace_outside("execute_math_python", &outside, &allowed));
        assert!(workspace_outside("wasm_run_module", &outside, &allowed));
        // No mount, nothing to check.
        assert!(!workspace_outside(
            "execute_math_python",
            &json!({"code": "1"}),
            &allowed
        ));
        // Another server's "workspace" is not a folder.
        assert!(!workspace_outside(
            "slack_post",
            &json!({"workspace": "acme"}),
            &allowed
        ));

        let module = json!({"module_path": "/opt/tools/x.wasm"});
        assert!(module_outside("wasm_run_module", &module, &allowed));
        let module = json!({"module_path": "/home/user/chat/x.wasm"});
        assert!(!module_outside("wasm_run_module", &module, &allowed));
    }
}
