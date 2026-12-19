//! Whether a shell command only reads, and which paths it reaches.
//!
//! `lean_shell` is one tool for both looking and changing. Each call is sorted
//! here into a [`Kind`]:
//!
//! - **Read**: exactly one command from the OS's read list ([`read_programs`]),
//!   with no chaining, redirection, substitution or variable, and none of the
//!   options that write, run something else, or follow links out of a folder.
//!   That form is narrow enough that every path it names is known.
//! - **Write**: anything else. Its paths are found in the text as well as they
//!   can be ([`write_paths`]). That is a guardrail, not a sandbox: a command
//!   that runs a program (`python script.py`) can reach anything the program
//!   does, and only what the command line itself names is seen.
//!
//! [`judge`] then checks the paths against a [`Scope`]: the chat's folders,
//! where reads may look, and the protected places. The answer is whether a
//! person must be asked, and why. Nothing is ever refused here: the engine
//! asks, and an unattended run refuses what it cannot ask about.
//!
//! The parse is an allowlist, and the metacharacter check comes first: a
//! permitted first word must not be able to carry a second command behind a
//! `;`. Characters that chain or expand are refused anywhere in a read, even
//! inside quotes, because `cmd /c` has its own rules for stripping quotes and
//! being wrong there is a silent write. A command refused as a read is not an
//! error: it is judged as a write.

use std::path::Path;

/// Which shell a command runs in: `cmd /c` on Windows, `/bin/sh -c` elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Windows,
    Unix,
}

impl Os {
    /// The OS this was built for.
    pub const fn current() -> Os {
        if cfg!(windows) {
            Os::Windows
        } else {
            Os::Unix
        }
    }
}

/// What a command does, as far as can be known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Read,
    Write,
}

/// Commands `cmd` has built in, or Windows ships, that only read.
const WINDOWS_NATIVE: [&str; 7] = ["dir", "type", "tree", "where", "findstr", "fc", "find"];

/// Readers that are programs of their own: always there on Linux and macOS
/// (apart from `tree` and `rg`), on Windows only when Git's Unix tools or
/// ripgrep are installed.
const UNIX_READERS: [&str; 12] = [
    "ls", "cat", "head", "tail", "wc", "grep", "find", "stat", "file", "du", "tree", "rg",
];

/// Every command a read may start with on `os`. Whether it is installed does
/// not matter here: a missing one just fails. [`available_read_programs`] is
/// the list worth advertising.
pub fn read_programs(os: Os) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    if os == Os::Windows {
        out.extend(WINDOWS_NATIVE);
    }
    for p in UNIX_READERS {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// The read commands this system actually has, in a stable order: on Windows
/// `cmd`'s own plus any Unix reader found on `path_env`; elsewhere the Unix
/// readers found on `path_env`.
pub fn available_read_programs(os: Os, path_env: Option<&str>) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    if os == Os::Windows {
        out.extend(WINDOWS_NATIVE);
    }
    for p in UNIX_READERS {
        if out.contains(&p) {
            continue;
        }
        if on_path(p, os, path_env) {
            out.push(p);
        }
    }
    out
}

/// Whether `program` is a file in one of `path_env`'s folders.
pub fn on_path(program: &str, os: Os, path_env: Option<&str>) -> bool {
    let Some(path_env) = path_env else {
        return false;
    };
    let sep = if os == Os::Windows { ';' } else { ':' };
    let names: Vec<String> = if os == Os::Windows {
        vec![format!("{program}.exe"), format!("{program}.com")]
    } else {
        vec![program.to_string()]
    };
    path_env
        .split(sep)
        .filter(|d| !d.trim().is_empty())
        .any(|dir| {
            names
                .iter()
                .any(|n| Path::new(dir.trim()).join(n).is_file())
        })
}

/// On Windows, whether `find` on `path_env` is Unix `find` (Git's) rather than
/// Windows' text search: the first folder holding either decides, as it does
/// for `cmd`. System32 is normally first, so normally not.
pub fn unix_find_first(path_env: Option<&str>) -> bool {
    let Some(path_env) = path_env else {
        return false;
    };
    for dir in path_env.split(';').filter(|d| !d.trim().is_empty()) {
        let dir = Path::new(dir.trim());
        if dir.join("find.exe").is_file() {
            let lower = dir.to_string_lossy().to_ascii_lowercase();
            return !lower.contains("system32") && !lower.contains("syswow64");
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

/// A command that passed as a read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadCall {
    /// The command, lower-cased on Windows and without `.exe`.
    pub program: String,
    /// Every argument that names a file or folder, as written.
    pub paths: Vec<String>,
}

/// Characters that chain, redirect, substitute or expand.
fn forbidden_chars(os: Os) -> &'static [char] {
    match os {
        // `^` escapes, `%` expands a variable. `!` is left: delayed expansion
        // is off under `cmd /c`.
        Os::Windows => &['&', '|', '<', '>', '^', '%', '\n', '\r'],
        Os::Unix => &[';', '&', '|', '<', '>', '`', '$', '(', ')', '\n', '\r'],
    }
}

/// Options that write a file or run something else. Matched against the
/// option's name (before any `=`).
fn write_options(program: &str) -> &'static [&'static str] {
    match program {
        "rg" => &["--pre", "--pre-glob", "--hostname-bin"],
        "tree" => &["-o"],
        "file" => &["-C", "--compile", "-f", "--files-from"],
        "find" => &["-files0-from"],
        // A list of files read from a file can name anything.
        "wc" | "du" => &["--files0-from"],
        _ => &[],
    }
}

/// `find`'s actions that write or run, matched as prefixes so every spelling
/// of the family (`-fprint0`, `-execdir`, `-okdir`) is caught.
const FIND_WRITE_ACTIONS: [&str; 6] = ["-delete", "-exec", "-ok", "-fprint", "-fls", "-fprintf"];

/// Options that follow links, and so can read outside the folder named.
fn follow_options(program: &str) -> (&'static [&'static str], &'static [char]) {
    match program {
        "grep" => (&["--dereference-recursive"], &['R']),
        "rg" => (&["--follow"], &['L']),
        "du" => (&["--dereference"], &['L']),
        "ls" => (&["--dereference"], &['L']),
        "tree" => (&[], &['l']),
        "find" => (&["-L", "-H", "-follow"], &[]),
        _ => (&[], &[]),
    }
}

/// How one program's arguments are read: which take a value that is not a
/// path, which take a path, and whether the first plain argument is a pattern.
struct ArgSpec {
    pattern_first: bool,
    /// Options whose presence means the pattern came with them, so every
    /// plain argument is a path.
    pattern_options: &'static [&'static str],
    value_options: &'static [&'static str],
    path_options: &'static [&'static str],
}

fn unix_spec(program: &str) -> ArgSpec {
    let none: &'static [&'static str] = &[];
    match program {
        "grep" => ArgSpec {
            pattern_first: true,
            pattern_options: &["-e", "--regexp", "-f", "--file"],
            value_options: &[
                "-e",
                "--regexp",
                "-m",
                "--max-count",
                "-A",
                "-B",
                "-C",
                "--context",
                "--after-context",
                "--before-context",
                "-d",
                "--directories",
                "-D",
                "--devices",
                "--label",
                "--color",
                "--colour",
                "--include",
                "--exclude",
                "--exclude-dir",
                "--binary-files",
            ],
            path_options: &["-f", "--file", "--exclude-from"],
        },
        "rg" => ArgSpec {
            pattern_first: true,
            pattern_options: &["-e", "--regexp", "-f", "--file"],
            value_options: &[
                "-e",
                "--regexp",
                "-g",
                "--glob",
                "--iglob",
                "-t",
                "--type",
                "-T",
                "--type-not",
                "-m",
                "--max-count",
                "-A",
                "-B",
                "-C",
                "--context",
                "-M",
                "--max-columns",
                "-j",
                "--threads",
                "--max-depth",
                "-d",
                "--max-filesize",
                "-E",
                "--encoding",
                "--sort",
                "--sortr",
                "-r",
                "--replace",
                "--color",
                "--colors",
                "--type-add",
                "--path-separator",
                "--context-separator",
            ],
            path_options: &["-f", "--file", "--ignore-file"],
        },
        "head" | "tail" => ArgSpec {
            pattern_first: false,
            pattern_options: none,
            value_options: &["-n", "-c", "--lines", "--bytes"],
            path_options: none,
        },
        "ls" => ArgSpec {
            pattern_first: false,
            pattern_options: none,
            value_options: &["-I", "-w", "-T", "--ignore", "--hide", "--width"],
            path_options: none,
        },
        "stat" => ArgSpec {
            pattern_first: false,
            pattern_options: none,
            value_options: &["-c", "--format", "--printf"],
            path_options: none,
        },
        "file" => ArgSpec {
            pattern_first: false,
            pattern_options: none,
            value_options: &["-F", "--separator", "-e", "--exclude", "-P", "--parameter"],
            path_options: &["-m", "--magic-file"],
        },
        "du" => ArgSpec {
            pattern_first: false,
            pattern_options: none,
            value_options: &[
                "-d",
                "--max-depth",
                "-B",
                "--block-size",
                "-t",
                "--threshold",
                "--exclude",
                "--time-style",
            ],
            path_options: &["-X", "--exclude-from"],
        },
        "tree" => ArgSpec {
            pattern_first: false,
            pattern_options: none,
            value_options: &[
                "-L",
                "-P",
                "-I",
                "--charset",
                "--filelimit",
                "--timefmt",
                "--sort",
            ],
            path_options: &["--fromfile"],
        },
        _ => ArgSpec {
            pattern_first: false,
            pattern_options: none,
            value_options: none,
            path_options: none,
        },
    }
}

/// One word of a command line, with its quotes removed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    text: String,
    quoted: bool,
}

/// Split on whitespace, honouring quotes: double quotes on both, single
/// quotes and backslash escapes in `sh`. `None` for an unbalanced quote.
fn words(s: &str, os: Os) -> Option<Vec<Word>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut in_word = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_word = true;
                quoted = true;
                let mut closed = false;
                while let Some(d) = chars.next() {
                    if d == '"' {
                        closed = true;
                        break;
                    }
                    if os == Os::Unix && d == '\\' {
                        if let Some(&e) = chars.peek() {
                            if matches!(e, '"' | '\\') {
                                cur.push(e);
                                chars.next();
                                continue;
                            }
                        }
                    }
                    cur.push(d);
                }
                if !closed {
                    return None;
                }
            }
            '\'' if os == Os::Unix => {
                in_word = true;
                quoted = true;
                let mut closed = false;
                for d in chars.by_ref() {
                    if d == '\'' {
                        closed = true;
                        break;
                    }
                    cur.push(d);
                }
                if !closed {
                    return None;
                }
            }
            '\\' if os == Os::Unix => {
                in_word = true;
                cur.push(chars.next()?);
            }
            c if c.is_whitespace() => {
                if in_word {
                    out.push(Word {
                        text: std::mem::take(&mut cur),
                        quoted,
                    });
                    in_word = false;
                    quoted = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        out.push(Word { text: cur, quoted });
    }
    Some(out)
}

/// A Windows switch (`/s`, `/a:-d`, `/a-d`, `/off`), not a path: letters,
/// digits and `-` up to an optional `:value`, with no further separator.
fn windows_switch(arg: &str) -> Option<(&str, &str)> {
    let body = arg.strip_prefix('/')?;
    let (name, value) = match body.split_once(':') {
        Some((n, v)) => (n, v),
        None => (body, ""),
    };
    if name.is_empty()
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        || name.contains('/')
        || (value.is_empty() && body.contains(['/', '\\']))
    {
        return None;
    }
    Some((name, value))
}

/// `Ok` with the call when `command` is a read on `os`, else why it is not.
///
/// `unix_find` says which `find` runs on Windows (see [`unix_find_first`]);
/// it is ignored elsewhere.
pub fn as_read(command: &str, os: Os, unix_find: bool) -> Result<ReadCall, String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err("the command is empty".into());
    }
    if let Some(bad) = trimmed.chars().find(|c| forbidden_chars(os).contains(c)) {
        let shown = match bad {
            '\n' => "a line break".to_string(),
            '\r' => "a carriage return".to_string(),
            c => format!("`{c}`"),
        };
        return Err(format!(
            "it contains {shown}, which chains, redirects or expands"
        ));
    }
    let ws = words(trimmed, os).ok_or("a quote is not closed")?;
    let Some(first) = ws.first() else {
        return Err("the command is empty".into());
    };
    if first.quoted || first.text.contains(['/', '\\']) {
        return Err(format!("`{}` is not a bare command name", first.text));
    }
    let mut program = first.text.clone();
    if os == Os::Windows {
        program = program.to_ascii_lowercase();
        for ext in [".exe", ".com"] {
            if let Some(p) = program.strip_suffix(ext) {
                program = p.to_string();
            }
        }
    }
    if !read_programs(os).contains(&program.as_str()) {
        return Err(format!("`{program}` is not one of the read commands"));
    }
    let args = &ws[1..];

    // Options that write or run, and options that follow links.
    let writes = write_options(&program);
    let (follow_long, follow_short) = follow_options(&program);
    // Quoted or not: the shell removes the quotes before the program reads
    // its options, so `find . "-delete"` deletes.
    for a in args {
        let name = a.text.split('=').next().unwrap_or_default();
        if writes.contains(&name) {
            return Err(format!("`{program} {}` can write or run something", a.text));
        }
        if program == "find"
            && FIND_WRITE_ACTIONS
                .iter()
                .any(|w| a.text.to_ascii_lowercase().starts_with(w))
        {
            return Err(format!("`find {}` can change or run something", a.text));
        }
        if follow_long.contains(&name) {
            return Err(format!(
                "`{program} {}` follows links out of the folder",
                a.text
            ));
        }
        if !follow_short.is_empty() && a.text.starts_with('-') && !a.text.starts_with("--") {
            let cluster = &a.text[1..];
            if cluster.chars().any(|c| follow_short.contains(&c)) {
                return Err(format!(
                    "`{program} {}` follows links out of the folder",
                    a.text
                ));
            }
        }
    }

    let windows_native = os == Os::Windows
        && WINDOWS_NATIVE.contains(&program.as_str())
        && !(program == "find" && unix_find);
    let paths = if windows_native {
        windows_paths(&program, args)
    } else if program == "find" {
        find_paths(args)
    } else {
        unix_paths(&program, args)
    };
    Ok(ReadCall { program, paths })
}

/// The path arguments of a Windows-native reader.
fn windows_paths(program: &str, args: &[Word]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut pattern_pending = matches!(program, "findstr" | "find");
    let mut next_is_path = false;
    // `findstr /c:"text"` and `/g:file` give the pattern as a switch.
    if program == "findstr"
        && args.iter().any(|a| {
            !a.quoted && {
                let l = a.text.to_ascii_lowercase();
                l.starts_with("/c:") || l.starts_with("/g:")
            }
        })
    {
        pattern_pending = false;
    }
    for a in args {
        if next_is_path {
            paths.push(a.text.clone());
            next_is_path = false;
            continue;
        }
        if !a.quoted {
            if let Some((name, value)) = windows_switch(&a.text) {
                let name = name.to_ascii_lowercase();
                match (program, name.as_str()) {
                    ("findstr", "f" | "g") if !value.is_empty() => paths.push(value.to_string()),
                    ("findstr", "d") => paths.extend(
                        value
                            .split(';')
                            .filter(|d| !d.is_empty())
                            .map(str::to_string),
                    ),
                    ("where", "r") => next_is_path = true,
                    _ => {}
                }
                continue;
            }
        }
        if pattern_pending {
            pattern_pending = false;
            continue;
        }
        if program == "where" {
            // `where pattern` names no path; `where dir:pattern` does.
            if let Some((dir, _)) = a.text.rsplit_once(':') {
                if dir.contains(['\\', '/']) || dir.len() > 1 {
                    paths.push(dir.to_string());
                }
            }
            continue;
        }
        paths.push(a.text.clone());
    }
    paths
}

/// The path arguments of a Unix-style reader (also Git's on Windows).
fn unix_paths(program: &str, args: &[Word]) -> Vec<String> {
    let spec = unix_spec(program);
    let mut paths = Vec::new();
    let mut pattern_pending = spec.pattern_first
        && !args.iter().any(|a| {
            let name = a.text.split('=').next().unwrap_or_default();
            spec.pattern_options.contains(&name)
                || spec
                    .pattern_options
                    .iter()
                    .any(|o| o.len() == 2 && a.text.starts_with(o) && a.text.len() > 2)
        });
    let mut i = 0;
    let mut options_done = false;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        // Quotes don't stop a word being an option, as above.
        if !options_done && a.text == "--" {
            options_done = true;
            continue;
        }
        if !options_done && a.text.starts_with('-') && a.text.len() > 1 {
            // `-fFILE`: a short path option with its value attached.
            if let Some(o) = spec
                .path_options
                .iter()
                .find(|o| o.len() == 2 && a.text.starts_with(**o) && a.text.len() > 2)
            {
                paths.push(a.text[o.len()..].to_string());
                continue;
            }
            let (name, inline) = match a.text.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (a.text.as_str(), None),
            };
            let takes_path = spec.path_options.contains(&name);
            let takes_value = spec.value_options.contains(&name);
            if takes_path {
                match inline {
                    Some(v) => paths.push(v.to_string()),
                    None => {
                        if let Some(v) = args.get(i) {
                            paths.push(v.text.clone());
                            i += 1;
                        }
                    }
                }
            } else if takes_value && inline.is_none() {
                i += 1;
            } else if let Some(v) = inline {
                // An unknown `--option=value`: a value with a separator in it
                // is checked as a path, to be safe.
                if v.contains(['/', '\\']) {
                    paths.push(v.to_string());
                }
            }
            continue;
        }
        if pattern_pending {
            pattern_pending = false;
            continue;
        }
        paths.push(a.text.clone());
    }
    paths
}

/// `find`'s starting points (before the expression), plus the files its
/// tests compare against (`-newer x`).
fn find_paths(args: &[Word]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut in_expression = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i].text;
        i += 1;
        if !in_expression && (a.starts_with('-') || a == "(" || a == "!") {
            in_expression = true;
        }
        if !in_expression {
            paths.push(a.clone());
            continue;
        }
        let l = a.to_ascii_lowercase();
        if l.starts_with("-newer") || l == "-anewer" || l == "-cnewer" || l == "-samefile" {
            if let Some(v) = args.get(i) {
                paths.push(v.text.clone());
                i += 1;
            }
        }
    }
    if paths.is_empty() {
        paths.push(".".into());
    }
    paths
}

// ---------------------------------------------------------------------------
// Writes
// ---------------------------------------------------------------------------

/// The paths a non-read command names, as well as they can be found, and
/// those that depend on a variable and so cannot be judged.
///
/// Only paths that could leave the working folder are returned: absolute
/// ones, home-relative ones and relative ones that climb (`..`). A plain
/// relative path is inside the working folder, which is checked on its own.
pub fn write_paths(command: &str, os: Os) -> (Vec<String>, Vec<String>) {
    let mut paths = Vec::new();
    let mut unresolved = Vec::new();
    for word in loose_words(command, os) {
        // The whole word, for a quoted path with spaces; else each piece.
        // A quoted path with spaces is one piece; anything else (a script
        // passed to `python -c`, `powershell -Command`) is split at spaces,
        // quotes, commas and brackets, so the paths inside it are seen.
        let pieces: Vec<String> = if looks_like_path(&word, os) {
            vec![word.clone()]
        } else {
            word.split(|c: char| {
                c.is_whitespace()
                    || matches!(c, '\'' | '"' | ',' | '(' | ')' | '[' | ']' | '{' | '}')
            })
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect()
        };
        for piece in pieces {
            let piece = piece.trim_matches(|c| matches!(c, '\'' | '"' | ',' | ';' | '(' | ')'));
            // `--output=C:\x`, `-OutFile:C:\x`
            let candidate = match piece.split_once(['=', ':']) {
                Some((k, v)) if k.starts_with('-') && !v.is_empty() => v,
                _ => piece,
            };
            if candidate.is_empty() || candidate.contains("://") {
                continue;
            }
            let has_var = match os {
                Os::Windows => candidate.matches('%').count() >= 2,
                Os::Unix => candidate.contains('$'),
            };
            if has_var {
                if candidate.contains(['/', '\\']) {
                    unresolved.push(candidate.to_string());
                }
                continue;
            }
            if looks_like_path(candidate, os) && !paths.iter().any(|p| p == candidate) {
                paths.push(candidate.to_string());
            }
        }
    }
    (paths, unresolved)
}

/// Words of a command line split at whitespace and at the characters that
/// join commands (`& | < > ;` and parentheses), quotes kept together.
fn loose_words(s: &str, os: Os) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in s.chars() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
                out.push(std::mem::take(&mut cur));
            } else {
                cur.push(c);
            }
            continue;
        }
        if c == '"' || (c == '\'' && os == Os::Unix) {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            quote = Some(c);
            continue;
        }
        if c.is_whitespace() || matches!(c, '&' | '|' | '<' | '>' | ';' | '(' | ')' | '^') {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out.retain(|w| !w.trim().is_empty());
    out
}

/// Whether a word of a non-read command is a path that could leave the
/// working folder. A `/` starts a path only at the start of a word, so
/// `Mozilla/5.0` and `text/html` are not paths, and on Windows a switch
/// (`/d`, `/a:-d`, `/a-d`) is not one either.
fn looks_like_path(w: &str, os: Os) -> bool {
    let b = w.as_bytes();
    let drive =
        b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/');
    if drive || w.starts_with("\\\\") {
        return true;
    }
    if w.starts_with('/') {
        return !(os == Os::Windows && windows_switch(w).is_some());
    }
    if os == Os::Unix && (w == "~" || w.starts_with("~/")) {
        return true;
    }
    w.split(['/', '\\']).any(|seg| seg == "..")
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// `arg` as an absolute, normalized path, or `None` when it cannot be known
/// (a drive-relative `C:x`, `~user`, a hidden-file wildcard in `sh`).
pub fn resolve(arg: &str, cwd: &str, os: Os, home: Option<&str>) -> Option<String> {
    let mut a = arg.to_string();
    if os == Os::Windows && (a.starts_with("\\\\?\\") || a.starts_with("\\\\.\\")) {
        return None;
    }
    if os == Os::Unix {
        if a == "~" || a.starts_with("~/") {
            a = format!("{}{}", home?, &a[1..]);
        } else if a.starts_with('~') {
            return None;
        }
    }
    // A wildcard: check the folder it is in. In `sh`, `.*` can expand to `..`.
    if let Some(at) = a
        .find(['*', '?'])
        .or_else(|| if os == Os::Unix { a.find('[') } else { None })
    {
        let head = &a[..at];
        let name_start = head.rfind(['/', '\\']).map(|i| i + 1).unwrap_or(0);
        if os == Os::Unix && a[name_start..].starts_with('.') {
            return None;
        }
        a = if name_start == 0 {
            ".".to_string()
        } else {
            head[..name_start].to_string()
        };
    }
    let unified = a.replace('\\', "/");
    let b = unified.as_bytes();
    let absolute = match os {
        Os::Windows => {
            if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                if b.len() == 2 || b[2] != b'/' {
                    return None;
                }
                unified.clone()
            } else if unified.starts_with("//") {
                if unified.starts_with("//?/") || unified.starts_with("//./") {
                    return None;
                }
                unified.clone()
            } else if unified.starts_with('/') {
                // Rooted on the working folder's drive.
                let c = cwd.replace('\\', "/");
                let drive = c.get(..2).filter(|d| d.ends_with(':'))?;
                format!("{drive}{unified}")
            } else {
                format!("{}/{unified}", cwd.replace('\\', "/"))
            }
        }
        Os::Unix => {
            if unified.starts_with('/') {
                unified.clone()
            } else {
                format!("{}/{unified}", cwd.replace('\\', "/"))
            }
        }
    };
    Some(normalize(&absolute))
}

/// Separators unified, `.` and `..` folded, no trailing slash.
fn normalize(p: &str) -> String {
    let unc = p.starts_with("//");
    let rooted = p.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                // Never above the root or a drive.
                if parts.len() > 1 || (parts.len() == 1 && !parts[0].ends_with(':') && !unc) {
                    parts.pop();
                }
            }
            s => parts.push(s),
        }
    }
    let body = parts.join("/");
    if unc {
        format!("//{body}")
    } else if rooted {
        format!("/{body}")
    } else if parts.len() == 1 && body.ends_with(':') {
        format!("{body}/")
    } else {
        body
    }
}

/// Whether `target` is `base` or inside it. Lexical; case-insensitive on
/// Windows, whose file names are.
pub fn within(base: &str, target: &str, os: Os) -> bool {
    let fold = |s: &str| {
        let n = normalize(&s.replace('\\', "/"));
        let n = n.trim_end_matches('/').to_string();
        if os == Os::Windows {
            n.to_lowercase()
        } else {
            n
        }
    };
    let (b, t) = (fold(base), fold(target));
    if b.is_empty() {
        return false;
    }
    t == b || t.starts_with(&format!("{b}/"))
}

// ---------------------------------------------------------------------------
// Judging
// ---------------------------------------------------------------------------

/// Where a session's shell commands may go without asking.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    /// Read and write: the chat's folder, its working folder and every folder
    /// it has worked in.
    pub write: Vec<String>,
    /// Read only: files attached to the chat, the chat's own tool folders.
    pub read_extra: Vec<String>,
    /// Reads may look anywhere outside the protected places.
    pub read_anywhere: bool,
    /// Always ask, whatever the setting.
    pub protected: Vec<String>,
    /// Never protected, even inside a protected place: the chat's own
    /// folders (its tool folder sits under the protected tool-folder root).
    pub exempt: Vec<String>,
    /// For `~` in `sh`.
    pub home: Option<String>,
}

/// The secret folders under a home folder that are always protected.
pub fn default_protected(home: &str) -> Vec<String> {
    [".ssh", ".gnupg", ".aws"]
        .iter()
        .map(|d| format!("{}/{d}", home.replace('\\', "/").trim_end_matches('/')))
        .collect()
}

/// Why a command needs a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Concern {
    /// No working folder to run in, so its relative paths mean nothing.
    NoFolder,
    ReadOutside(String),
    WriteOutside(String),
    Protected(String),
    /// A path that depends on a variable, or cannot otherwise be worked out.
    Unresolved(String),
}

/// A command's kind and what, if anything, needs a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgement {
    pub kind: Kind,
    pub program: Option<String>,
    pub concerns: Vec<Concern>,
    /// For a write, why it did not pass as a read.
    pub not_read: Option<String>,
}

impl Judgement {
    pub fn needs_person(&self) -> bool {
        !self.concerns.is_empty()
    }

    /// One sentence for the approval card and the model.
    pub fn reason(&self) -> Option<String> {
        if self.concerns.is_empty() {
            return None;
        }
        let pick = |want: fn(&Concern) -> Option<&String>| -> String {
            self.concerns
                .iter()
                .filter_map(want)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        };
        let protected = pick(|c| match c {
            Concern::Protected(p) => Some(p),
            _ => None,
        });
        let write_out = pick(|c| match c {
            Concern::WriteOutside(p) => Some(p),
            _ => None,
        });
        let read_out = pick(|c| match c {
            Concern::ReadOutside(p) => Some(p),
            _ => None,
        });
        let unresolved = pick(|c| match c {
            Concern::Unresolved(p) => Some(p),
            _ => None,
        });
        let mut parts: Vec<String> = Vec::new();
        if self.concerns.contains(&Concern::NoFolder) {
            parts.push("it has no working folder to run in".into());
        }
        if !protected.is_empty() {
            parts.push(format!("it reaches a protected folder ({protected})"));
        }
        if !write_out.is_empty() {
            parts.push(format!(
                "it may change files outside this chat's folders ({write_out})"
            ));
        }
        if !read_out.is_empty() {
            parts.push(format!("it reads outside this chat's folders ({read_out})"));
        }
        if !unresolved.is_empty() {
            parts.push(format!(
                "it names a path that can't be worked out before it runs ({unresolved})"
            ));
        }
        Some(parts.join("; "))
    }
}

/// Classify `command` and check every path it reaches against `scope`.
///
/// `cwd` is the folder it runs in; relative paths are taken from it.
pub fn judge(
    command: &str,
    cwd: Option<&str>,
    scope: &Scope,
    os: Os,
    unix_find: bool,
) -> Judgement {
    let home = scope.home.as_deref();
    let cwd = cwd
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .and_then(|c| resolve(c, "/", os, home).filter(|_| is_absolute(c, os)));
    let mut concerns = Vec::new();
    let (kind, program, raw, mut unresolved, not_read) = match as_read(command, os, unix_find) {
        Ok(call) => (Kind::Read, Some(call.program), call.paths, Vec::new(), None),
        Err(why) => {
            let (p, u) = write_paths(command, os);
            (Kind::Write, None, p, u, Some(why))
        }
    };
    let mut targets: Vec<String> = Vec::new();
    match cwd.as_deref() {
        Some(c) => {
            targets.push(c.to_string());
            for p in &raw {
                match resolve(p, c, os, home) {
                    Some(r) => targets.push(r),
                    None => unresolved.push(p.clone()),
                }
            }
        }
        None => {
            concerns.push(Concern::NoFolder);
            for p in &raw {
                if is_absolute(p, os) {
                    if let Some(r) = resolve(p, "/", os, home) {
                        targets.push(r);
                    }
                }
            }
        }
    }
    let inside = |dirs: &[String], t: &str| dirs.iter().any(|d| within(d, t, os));
    for t in targets {
        let concern = if inside(&scope.protected, &t) && !inside(&scope.exempt, &t) {
            Some(Concern::Protected(t))
        } else {
            match kind {
                Kind::Write if !inside(&scope.write, &t) => Some(Concern::WriteOutside(t)),
                Kind::Read
                    if !scope.read_anywhere
                        && !inside(&scope.write, &t)
                        && !inside(&scope.read_extra, &t) =>
                {
                    Some(Concern::ReadOutside(t))
                }
                _ => None,
            }
        };
        if let Some(c) = concern {
            if !concerns.contains(&c) {
                concerns.push(c);
            }
        }
    }
    for u in unresolved {
        let c = Concern::Unresolved(u);
        if !concerns.contains(&c) {
            concerns.push(c);
        }
    }
    Judgement {
        kind,
        program,
        concerns,
        not_read,
    }
}

fn is_absolute(p: &str, os: Os) -> bool {
    let u = p.replace('\\', "/");
    let b = u.as_bytes();
    match os {
        Os::Windows => {
            (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/')
                || u.starts_with("//")
        }
        Os::Unix => u.starts_with('/'),
    }
}

#[cfg(test)]
mod tests;
