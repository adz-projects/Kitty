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
        .map(|d| d.trim().trim_matches('"'))
        .filter(|d| !d.is_empty())
        .any(|dir| names.iter().any(|n| Path::new(dir).join(n).is_file()))
}

/// On Windows, whether `find` on `path_env` is Unix `find` (Git's) rather than
/// Windows' text search: the first folder holding either decides, as it does
/// for `cmd`. System32 is normally first, so normally not.
pub fn unix_find_first(path_env: Option<&str>) -> bool {
    let Some(path_env) = path_env else {
        return false;
    };
    for dir in path_env
        .split(';')
        .map(|d| d.trim().trim_matches('"'))
        .filter(|d| !d.is_empty())
    {
        let dir = Path::new(dir);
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
        // `{` and `}`: bash expands braces even in sh mode (`/bin/sh` on macOS).
        Os::Unix => &[';', '&', '|', '<', '>', '`', '$', '(', ')', '{', '}', '\n', '\r'],
    }
}

/// Find a forbidden character in `s`. On Unix, POSIX single quotes `'...'`
/// suppress every metacharacter except line breaks, so `rg 'foo|bar'` and
/// `grep -E 'a{2,4}'` are allowed as reads. On Windows, forbidden characters
/// are refused everywhere (even inside quotes) because `cmd /c` can strip
/// quotes unpredictably.
fn find_forbidden_char(s: &str, os: Os) -> Option<char> {
    let bad = forbidden_chars(os);
    if os == Os::Windows {
        return s.chars().find(|c| bad.contains(c));
    }
    let mut in_single = false;
    let mut escaped = false;
    for c in s.chars() {
        if c == '\n' || c == '\r' {
            return Some(c);
        }
        if in_single {
            if c == '\'' {
                in_single = false;
            }
            continue;
        }
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if c == '\'' {
            in_single = true;
            continue;
        }
        if bad.contains(&c) {
            return Some(c);
        }
    }
    None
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

/// Short option characters that write or run something else (for cluster checks
/// like `tree -ao out.txt`, `file -bf list.txt`, `file -bC`).
fn write_short_options(program: &str) -> &'static [char] {
    match program {
        "tree" => &['o'],
        "file" => &['C', 'f'],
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
        "du" => (&["--dereference", "--dereference-args"], &['L', 'H']),
        "ls" => (&["--dereference"], &['L', 'H']),
        "file" => (&["--dereference"], &['L']),
        "stat" => (&["--dereference"], &['L']),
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
                "--include",
                "--exclude",
                "--exclude-dir",
                "--binary-files",
            ],
            path_options: &["-f", "--file", "--exclude-from"],
        },
        "rg" => ArgSpec {
            pattern_first: true,
            pattern_options: &["-e", "--regexp", "-f", "--file", "--files", "--generate"],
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
                "--after-context",
                "--before-context",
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
/// quotes when `single_quotes` is true, and backslash escapes when
/// `backslash_escape` is true. `None` for an unbalanced quote.
fn words_with(s: &str, single_quotes: bool, backslash_escape: bool) -> Option<Vec<Word>> {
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
                    if backslash_escape && d == '\\' {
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
            '\'' if single_quotes => {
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
            '\\' if backslash_escape => {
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

fn words(s: &str, os: Os) -> Option<Vec<Word>> {
    words_with(s, os == Os::Unix, os == Os::Unix)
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
    parse_read(command, os, unix_find).map(|(call, _)| call)
}

fn arg_takes_value(spec: &ArgSpec, opt: &str) -> bool {
    spec.value_options.contains(&opt) || spec.path_options.contains(&opt)
}

fn short_takes_value(spec: &ArgSpec, ch: char) -> bool {
    spec.value_options
        .iter()
        .chain(spec.path_options.iter())
        .any(|o| {
            let mut cs = o.chars();
            cs.next() == Some('-') && cs.next() == Some(ch) && cs.next().is_none()
        })
}

/// Whether a read command traverses subdirectories recursively (so a protected
/// folder inside one of its target paths could be read even without a wildcard).
fn is_recursive_read(program: &str, args: &[Word], windows_native: bool) -> bool {
    match program {
        "tree" | "du" | "rg" => true,
        "find" => !windows_native,
        "grep" => {
            let mut i = 0;
            let spec = unix_spec("grep");
            while i < args.len() {
                let t = args[i].text.as_str();
                if t == "--" {
                    break;
                }
                if t == "--recursive" || t == "--directories=recurse" {
                    return true;
                }
                if t == "--directories" || t == "-d" {
                    if args.get(i + 1).is_some_and(|n| n.text == "recurse") {
                        return true;
                    }
                    i += 2;
                    continue;
                }
                if let Some(rest) = t.strip_prefix("-d") {
                    if !rest.is_empty() {
                        if rest == "recurse" {
                            return true;
                        }
                        i += 1;
                        continue;
                    }
                }
                if t.starts_with("--") {
                    i += if arg_takes_value(&spec, t) { 2 } else { 1 };
                    continue;
                }
                if t.starts_with('-') && t.len() > 1 {
                    let mut takes_next = false;
                    for (pos, ch) in t[1..].char_indices() {
                        if ch == 'r' || ch == 'R' {
                            return true;
                        }
                        if short_takes_value(&spec, ch) {
                            // Rest of this token is the option value (or next arg if at end).
                            takes_next = pos + ch.len_utf8() == t.len() - 1;
                            break;
                        }
                    }
                    i += if takes_next { 2 } else { 1 };
                    continue;
                }
                i += 1;
            }
            false
        }
        "ls" => {
            let mut i = 0;
            let spec = unix_spec("ls");
            while i < args.len() {
                let t = args[i].text.as_str();
                if t == "--" {
                    break;
                }
                if t == "--recursive" {
                    return true;
                }
                if t.starts_with("--") {
                    i += if arg_takes_value(&spec, t) { 2 } else { 1 };
                    continue;
                }
                if t.starts_with('-') && t.len() > 1 {
                    let mut takes_next = false;
                    for (pos, ch) in t[1..].char_indices() {
                        if ch == 'R' {
                            return true;
                        }
                        if short_takes_value(&spec, ch) {
                            takes_next = pos + ch.len_utf8() == t.len() - 1;
                            break;
                        }
                    }
                    i += if takes_next { 2 } else { 1 };
                    continue;
                }
                i += 1;
            }
            false
        }
        "dir" | "findstr" if windows_native => args.iter().any(|a| {
            windows_switch_any(&a.text)
                .is_some_and(|(n, _)| n.eq_ignore_ascii_case("s"))
        }),
        "where" if windows_native => args.iter().any(|a| {
            windows_switch_any(&a.text)
                .is_some_and(|(n, _)| n.eq_ignore_ascii_case("r"))
        }),
        _ => false,
    }
}

/// A Windows switch starting with `/` (or `-` for `findstr`), quoted or not.
fn windows_switch_any(arg: &str) -> Option<(&str, &str)> {
    windows_switch(arg).or_else(|| {
        let body = arg.strip_prefix('-')?;
        let (name, value) = match body.split_once(':') {
            Some((n, v)) => (n, v),
            None => (body, ""),
        };
        if name.is_empty()
            || !name.chars().all(|c| c.is_ascii_alphanumeric())
            || (value.is_empty() && body.contains(['/', '\\']))
        {
            return None;
        }
        Some((name, value))
    })
}

/// Internal version of [`as_read`] that also reports whether the command is
/// recursive.
fn parse_read(command: &str, os: Os, unix_find: bool) -> Result<(ReadCall, bool), String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err("the command is empty".into());
    }
    if let Some(bad) = find_forbidden_char(trimmed, os) {
        let shown = match bad {
            '\n' => "a line break".to_string(),
            '\r' => "a carriage return".to_string(),
            c => format!("`{c}`"),
        };
        return Err(format!(
            "it contains {shown}, which chains, redirects or expands"
        ));
    }
    let mut ws = words(trimmed, os).ok_or("a quote is not closed")?;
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
    let windows_native = os == Os::Windows
        && WINDOWS_NATIVE.contains(&program.as_str())
        && !(program == "find" && unix_find);

    // Git's MSYS2 tools on Windows honour single quotes without backslash escapes.
    if os == Os::Windows && !windows_native && trimmed.contains('\'') {
        ws = words_with(trimmed, true, false).ok_or("a quote is not closed")?;
    }
    let args = &ws[1..];

    // On Windows, `cmd.exe` splits unquoted arguments at `,`, `;` and `=` for
    // its own commands (so `type a.txt,C:\...\secret` prints both files).
    if windows_native {
        for a in args {
            if a.quoted {
                continue;
            }
            // Allow `;` only inside `findstr /d:dir1;dir2`.
            let is_findstr_d = program == "findstr"
                && windows_switch_any(&a.text)
                    .is_some_and(|(n, _)| n.eq_ignore_ascii_case("d"));
            if let Some(bad) = a.text.chars().find(|&c| {
                c == ',' || c == '=' || (c == ';' && !is_findstr_d)
            }) {
                return Err(format!(
                    "it contains `{bad}`, which cmd splits arguments on"
                ));
            }
        }
        // `findstr /f:list.txt` (or `-f:list.txt`, quoted or not) reads
        // arbitrary files listed inside `list.txt`.
        if program == "findstr" {
            for a in args {
                if let Some((name, _)) = windows_switch_any(&a.text) {
                    if name.eq_ignore_ascii_case("f") {
                        return Err(format!(
                            "`findstr {}` reads a list of files from a file",
                            a.text
                        ));
                    }
                }
            }
        }
        // `where` expands `$VAR:` environment variables.
        if program == "where" && args.iter().any(|a| a.text.contains('$')) {
            return Err("`where` with `$` may expand an environment variable".into());
        }
    }

    // Options that write or run, and options that follow links.
    let writes = write_options(&program);
    let write_short = write_short_options(&program);
    let (follow_long, follow_short) = follow_options(&program);
    let spec = unix_spec(&program);
    // Quoted or not: the shell removes the quotes before the program reads
    // its options, so `find . "-delete"` deletes.
    let mut i = 0usize;
    let mut options_done = false;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        if !windows_native && !options_done && a.text == "--" {
            options_done = true;
            continue;
        }
        if !windows_native && options_done {
            continue;
        }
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
        if !windows_native && a.text.starts_with('-') && !a.text.starts_with("--") && a.text.len() > 1 {
            let cluster = &a.text[1..];
            // Walk short-option cluster char by char, stopping if a flag
            // consumes the rest of the token as its value (`-efoo`, `-fpat`).
            let mut consumes_next = false;
            let mut chars = cluster.chars().peekable();
            while let Some(ch) = chars.next() {
                if write_short.contains(&ch) {
                    return Err(format!("`{program} {}` can write or run something", a.text));
                }
                if follow_short.contains(&ch) {
                    return Err(format!(
                        "`{program} {}` follows links out of the folder",
                        a.text
                    ));
                }
                let flag = format!("-{ch}");
                if spec.path_options.contains(&flag.as_str())
                    || spec.value_options.contains(&flag.as_str())
                {
                    if chars.peek().is_none() {
                        consumes_next = true;
                    }
                    break;
                }
            }
            if consumes_next {
                i += 1;
            }
        } else if !windows_native
            && a.text.starts_with("--")
            && !a.text.contains('=')
            && (spec.path_options.contains(&name) || spec.value_options.contains(&name))
        {
            i += 1;
        }
    }

    let recursive = is_recursive_read(&program, args, windows_native);
    let paths = if windows_native {
        windows_paths(&program, args)
    } else if program == "find" {
        find_paths(args)
    } else {
        unix_paths(&program, args)
    };
    Ok((ReadCall { program, paths }, recursive))
}

/// The path arguments of a Windows-native reader.
fn windows_paths(program: &str, args: &[Word]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut pattern_pending = matches!(program, "findstr" | "find");
    let mut next_is_path = false;
    // `findstr /c:"text"` and `/g:file` (or `-c:` / `-g:`, quoted or not) give
    // the pattern as a switch.
    if program == "findstr"
        && args.iter().any(|a| {
            windows_switch_any(&a.text)
                .is_some_and(|(n, _)| n.eq_ignore_ascii_case("c") || n.eq_ignore_ascii_case("g"))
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
        let sw = if program == "findstr" {
            windows_switch_any(&a.text)
        } else {
            windows_switch(&a.text)
        };
        if let Some((name, value)) = sw {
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

/// Whether a short-option cluster (like `-iefoo`, `-if`, `--files`) supplies
/// the pattern directly so every plain argument is a path.
fn supplies_pattern(spec: &ArgSpec, arg: &str) -> bool {
    let name = arg.split('=').next().unwrap_or_default();
    if spec.pattern_options.contains(&name) {
        return true;
    }
    if !arg.starts_with('-') || arg.starts_with("--") || arg.len() <= 1 {
        return false;
    }
    for ch in arg[1..].chars() {
        let flag = format!("-{ch}");
        if spec.pattern_options.contains(&flag.as_str()) {
            return true;
        }
        // Any option that takes a value/path consumes the rest of the cluster.
        if spec.path_options.contains(&flag.as_str())
            || spec.value_options.contains(&flag.as_str())
        {
            return false;
        }
    }
    false
}

/// The path arguments of a Unix-style reader (also Git's on Windows).
fn unix_paths(program: &str, args: &[Word]) -> Vec<String> {
    let spec = unix_spec(program);
    let mut paths = Vec::new();
    let mut pattern_pending = spec.pattern_first
        && !args.iter().any(|a| supplies_pattern(&spec, &a.text));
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
            if !a.text.starts_with("--") {
                // Parse short-option cluster character by character (`-if pat`,
                // `-iefoo`, `-fFILE`, `-nA 3`).
                let mut chars = a.text[1..].char_indices();
                while let Some((off, ch)) = chars.next() {
                    let flag = format!("-{ch}");
                    let rest = &a.text[1 + off + ch.len_utf8()..];
                    if spec.path_options.contains(&flag.as_str()) {
                        if !rest.is_empty() {
                            paths.push(rest.to_string());
                        } else if let Some(v) = args.get(i) {
                            paths.push(v.text.clone());
                            i += 1;
                        }
                        break;
                    }
                    if spec.value_options.contains(&flag.as_str()) {
                        if rest.is_empty() {
                            i += 1;
                        }
                        break;
                    }
                }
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
        if !in_expression {
            // Pre-path flags that do not start the expression (`find -P /etc`).
            if matches!(a.as_str(), "-P" | "-O0" | "-O1" | "-O2" | "-O3") {
                continue;
            }
            if a == "-D" {
                i += 1;
                continue;
            }
            if a.starts_with('-') || a == "(" || a == "!" {
                in_expression = true;
            }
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
    for seg in command_segments(command) {
        let ws = loose_words(&seg, os);
        // Check `cd`, `chdir`, `pushd`, `Set-Location` (and `sl`) for bare
        // invocations (go home unseen) or variable/`-` targets.
        if let Some(first) = ws.first() {
            let cmd = first.text.to_ascii_lowercase();
            // Commands that read a list of target files from another file
            // (which the model could write inside the chat folder first).
            if matches!(cmd.as_str(), "findstr" | "findstr.exe")
                && ws[1..].iter().any(|w| {
                    windows_switch_any(&w.text)
                        .is_some_and(|(n, _)| n.eq_ignore_ascii_case("f"))
                })
            {
                unresolved.push("findstr /f: (reads paths from a file)".into());
            }
            if matches!(cmd.as_str(), "wc" | "du" | "find" | "file")
                && ws[1..].iter().any(|w| {
                    let name = w.text.split('=').next().unwrap_or_default();
                    matches!(name, "--files0-from" | "-files0-from" | "--files-from")
                        || (cmd == "file"
                            && w.text.starts_with('-')
                            && !w.text.starts_with("--")
                            && w.text[1..].contains('f'))
                })
            {
                unresolved.push(format!("{cmd} (reads paths from a file)"));
            }
            if matches!(cmd.as_str(), "where" | "where.exe")
                && ws[1..].iter().any(|w| w.text.contains('$'))
            {
                unresolved.push("where (environment variable)".into());
            }
            let is_cd = matches!(
                cmd.as_str(),
                "cd" | "chdir" | "pushd" | "set-location" | "sl"
            );
            if is_cd {
                let mut rest = ws[1..].iter().filter(|w| {
                    let l = w.text.to_ascii_lowercase();
                    !matches!(l.as_str(), "/d" | "-p" | "-l" | "-path" | "-literalpath")
                });
                match rest.next() {
                    None => {
                        unresolved.push(format!("{cmd} (home directory)"));
                        continue;
                    }
                    Some(target) => {
                        let t = target.text.trim();
                        if t == "-"
                            || t == "--"
                            || t == "~"
                            || has_env_var(t, os)
                            || (os == Os::Windows && is_bare_or_relative_drive(t))
                        {
                            unresolved.push(t.to_string());
                        }
                    }
                }
            }
            // Bare drive change on Windows (`D: & del *`).
            if os == Os::Windows && is_bare_or_relative_drive(first.text.trim()) {
                unresolved.push(first.text.trim().to_string());
            }
        }
        for word in ws {
            if os == Os::Windows && word.has_caret_escape {
                unresolved.push(word.text.clone());
                continue;
            }
            // A bare drive (`D:`) or drive-relative (`D:x`) as a top-level
            // shell word, or a quoted path-shaped one (NOT split out from
            // inside a quoted script like `python -c "if x: print(1)"`).
            let quoted_drive_relative = word.was_quoted
                && !word.text.chars().any(|c| {
                    c.is_whitespace() || matches!(c, ';' | '|' | '<' | '>' | '\'' | '"' | '=')
                });
            if os == Os::Windows
                && (!word.was_quoted || quoted_drive_relative)
                && is_bare_or_relative_drive(&word.text)
            {
                if !unresolved.iter().any(|u| u == &word.text) {
                    unresolved.push(word.text.clone());
                }
                continue;
            }
            let has_shell_meta = word.text.chars().any(|c| {
                matches!(
                    c,
                    ';' | '|' | '<' | '>' | '\n' | '\r' | '`' | '$' | '%' | '"' | '='
                )
            });
            let has_delims = has_shell_meta
                || word.text.chars().any(|c| {
                    matches!(
                        c,
                        '&' | ',' | '+' | '\'' | '(' | ')' | '{' | '}'
                    )
                });
            // Keep the whole word for a clean path (possibly with spaces), or
            // for a quoted path containing harmless path punctuation like
            // `OneDrive (Work)` or `Program Files (x86)`. Anything else is
            // split so every path inside it is inspected.
            let quoted_clean_path = word.was_quoted && looks_like_path(&word.text, os) && !has_shell_meta;
            let pieces: Vec<String> = if (looks_like_path(&word.text, os) && !has_delims) || quoted_clean_path {
                vec![word.text.clone()]
            } else {
                word.text
                    .split(|c: char| {
                        c.is_whitespace()
                            || matches!(
                                c,
                                '\'' | '"' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '+'
                            )
                    })
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect()
            };
            for piece in pieces {
                let piece = piece.trim_matches(|c| matches!(c, '\'' | '"' | ',' | ';' | '(' | ')'));
                // Handle `file://` URLs: never skip them, extract the path.
                let piece = if let Some(rest) = strip_file_url(piece, os) {
                    rest
                } else {
                    piece
                };
                // `--output=C:\x`, `-OutFile:C:\x`, `/log:C:\x`
                let candidate = match piece.split_once(['=', ':']) {
                    Some((k, v))
                        if !v.is_empty()
                            && (k.starts_with('-')
                                || (os == Os::Windows && k.starts_with('/'))) =>
                    {
                        v
                    }
                    _ => attached_value(piece).unwrap_or(piece),
                };
                // `dd of=/outside`, and in `cmd`, where `=` separates words,
                // `a.txt=C:\outside`.
                if let Some((left, right)) = piece.split_once('=') {
                    if !left.starts_with('-') && !left.starts_with('/') {
                        inspect_write_candidate(left, os, &mut paths, &mut unresolved);
                        inspect_write_candidate(right, os, &mut paths, &mut unresolved);
                        continue;
                    }
                }
                inspect_write_candidate(candidate, os, &mut paths, &mut unresolved);
            }
        }
    }
    (paths, unresolved)
}

/// The path written straight after a one-letter option: `cp -t/srv/share`.
fn attached_value(word: &str) -> Option<&str> {
    let b = word.as_bytes();
    if b.len() < 3 || b[0] != b'-' || !b[1].is_ascii_alphabetic() {
        return None;
    }
    let value = &word[2..];
    ["/", "\\", "~", ".."]
        .iter()
        .any(|p| value.starts_with(p))
        .then_some(value)
}

fn inspect_write_candidate(
    candidate: &str,
    os: Os,
    paths: &mut Vec<String>,
    unresolved: &mut Vec<String>,
) {
    let candidate = match strip_file_url(candidate, os) {
        Some(rest) => rest,
        None => candidate,
    };
    if candidate.is_empty() || candidate.contains("://") {
        return;
    }
    if os == Os::Windows && (candidate == "~" || candidate.starts_with("~\\") || candidate.starts_with("~/")) {
        if !unresolved.iter().any(|u| u == candidate) {
            unresolved.push(candidate.to_string());
        }
        return;
    }
    if has_env_var(candidate, os) {
        // On Windows, PowerShell `$env:` / `$HOME` / `${...}` always ask when
        // they contain a path separator or refer to known home/env prefixes;
        // `%DATE%` without a separator is left alone for `echo %DATE% > log.txt`.
        let ps_home_var = os == Os::Windows
            && (candidate.to_ascii_lowercase().starts_with("$env:")
                || candidate.to_ascii_lowercase().starts_with("$home")
                || candidate.contains("${"));
        if candidate.contains(['/', '\\']) || ps_home_var {
            if !unresolved.iter().any(|u| u == candidate) {
                unresolved.push(candidate.to_string());
            }
        }
        return;
    }
    if looks_like_path(candidate, os) && !paths.iter().any(|p| p == candidate) {
        paths.push(candidate.to_string());
    }
}

fn has_env_var(s: &str, os: Os) -> bool {
    match os {
        Os::Windows => s.matches('%').count() >= 2 || s.contains('$'),
        Os::Unix => s.contains('$'),
    }
}

fn is_bare_or_relative_drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || !matches!(b[2], b'\\' | b'/'))
        && !s.contains("://")
}

/// Strip a `file://` (or `file://localhost`) URL prefix, returning the local
/// path portion.
fn strip_file_url(s: &str, os: Os) -> Option<&str> {
    let lower = s.get(..7)?.to_ascii_lowercase();
    if lower != "file://" {
        return None;
    }
    let rest = &s[7..];
    let rest = if rest
        .get(..9)
        .is_some_and(|p| p.eq_ignore_ascii_case("localhost"))
        && rest.as_bytes().get(9).is_none_or(|&b| b == b'/')
    {
        &rest[9..]
    } else {
        rest
    };
    if os == Os::Windows {
        // `file:///C:/foo` -> `C:/foo`
        let b = rest.as_bytes();
        if b.len() >= 4 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' && b[3] == b'/'
        {
            return Some(&rest[1..]);
        }
    }
    Some(rest)
}

/// Split a command line into top-level segments separated by unquoted `;`, `&`,
/// `|`, `\n`, `\r`, keeping quoted text intact.
fn command_segments(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in s.chars() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            cur.push(c);
            continue;
        }
        if c == '"' || c == '\'' {
            quote = Some(c);
            cur.push(c);
            continue;
        }
        if matches!(c, ';' | '&' | '|' | '\n' | '\r') {
            if !cur.trim().is_empty() {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
            continue;
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

// ---------------------------------------------------------------------------
// Effect
// ---------------------------------------------------------------------------

/// What a command can do, for an app that grants the three separately.
///
/// [`Kind`] asks only "is this one plain read?". This looks at every part of
/// a command line and reports the most any of them can do, so `mkdir out` and
/// `dir > list.txt` are told apart from `python build.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Effect {
    /// Reads only: a read, or reads piped into one another.
    Read,
    /// Creates or copies files, with commands that can do nothing else.
    Write,
    /// Moves or deletes files, or runs a program or script: anything this
    /// module does not know to be a read or a plain write.
    Execute,
}

/// Commands that change nothing by themselves (a redirection still writes).
const NEUTRAL: [&str; 9] = [
    "echo", "cd", "chdir", "pushd", "popd", "rem", "cls", "ver", "printf",
];

/// Commands that create or copy files and can do nothing else.
const WRITERS: [&str; 7] = ["mkdir", "md", "copy", "xcopy", "cp", "touch", "tee"];

/// The most `command` can do. Unknown means [`Effect::Execute`].
pub fn effect(command: &str, os: Os, unix_find: bool) -> Effect {
    if parse_read(command, os, unix_find).is_ok() {
        return Effect::Read;
    }
    // Substitution runs a command of its own; `^` on Windows and quoting tricks
    // can hide one.
    if ["`", "$(", "<(", ">("].iter().any(|s| command.contains(s))
        || (os == Os::Windows && command.contains('^'))
    {
        return Effect::Execute;
    }
    let plain = drop_harmless_redirects(command, os);
    let mut most = Effect::Read;
    let mut any = false;
    for seg in effect_segments(&plain, os) {
        any = true;
        most = most.max(segment_effect(&seg, os, unix_find));
        if most == Effect::Execute {
            break;
        }
    }
    if any {
        most
    } else {
        Effect::Execute
    }
}

/// Whether a command line holds more than one command, or runs one inside
/// another. How such a line starts says nothing about the rest of it.
pub fn is_compound(command: &str, os: Os) -> bool {
    ["`", "$(", "<(", ">("].iter().any(|s| command.contains(s))
        || effect_segments(&drop_harmless_redirects(command, os), os).len() > 1
}

fn segment_effect(seg: &str, os: Os, unix_find: bool) -> Effect {
    let redirected = seg.contains('>');
    let raised = |e: Effect| if redirected { e.max(Effect::Write) } else { e };
    let words = loose_words(seg, os);
    let Some(first) = words.first() else {
        return Effect::Execute;
    };
    let name = match os {
        Os::Windows => first.text.to_ascii_lowercase(),
        Os::Unix => first.text.clone(),
    };
    let name = match os {
        Os::Windows => name.strip_suffix(".exe").unwrap_or(&name),
        Os::Unix => name.as_str(),
    };
    if NEUTRAL.contains(&name) {
        return raised(Effect::Read);
    }
    if WRITERS.contains(&name) {
        return Effect::Write;
    }
    // A read, with at most one redirection after it. Anything following the
    // redirection's target is refused: `find . > x -delete` still deletes.
    let (head, tail) = match seg.find(['<', '>']) {
        Some(i) => seg.split_at(i),
        None => (seg, ""),
    };
    let head = match head.char_indices().next_back() {
        // `1>` and `2>`: the digit belongs to the redirection.
        Some((i, '0'..='9')) if head[..i].ends_with(char::is_whitespace) && !tail.is_empty() => {
            &head[..i]
        }
        _ => head,
    };
    let targets = loose_words(tail, os).len();
    let redirections = tail
        .split(|c: char| c != '<' && c != '>')
        .filter(|r| !r.is_empty())
        .count();
    if targets == redirections && as_read(head.trim(), os, unix_find).is_ok() {
        return raised(Effect::Read);
    }
    Effect::Execute
}

/// Without `2>&1` and redirections to the null device, which write nothing.
fn drop_harmless_redirects(command: &str, os: Os) -> String {
    let null = match os {
        Os::Windows => "nul",
        Os::Unix => "/dev/null",
    };
    let chars: Vec<char> = command.chars().collect();
    let mut out = String::with_capacity(command.len());
    let mut i = 0;
    while i < chars.len() {
        let mut j = i;
        if chars[j].is_ascii_digit() && (j == 0 || chars[j - 1].is_whitespace()) {
            j += 1;
        }
        if chars.get(j) == Some(&'>') {
            let mut k = j + 1;
            if chars.get(k) == Some(&'&') && chars.get(k + 1).is_some_and(char::is_ascii_digit) {
                out.push(' ');
                i = k + 2;
                continue;
            }
            if chars.get(k) == Some(&'>') {
                k += 1;
            }
            while chars.get(k).is_some_and(|c| *c == ' ') {
                k += 1;
            }
            let end = k + null.len();
            let word: String = chars[k.min(chars.len())..end.min(chars.len())]
                .iter()
                .collect();
            let ends = chars
                .get(end)
                .is_none_or(|c| c.is_whitespace() || matches!(c, '&' | '|' | ';' | ')'));
            if word.eq_ignore_ascii_case(null) && ends {
                out.push(' ');
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// The commands of a line, split so that none can hide in another's quotes.
/// On Windows quotes are not trusted at all (`'` is no quote to `cmd`, and
/// `cmd /c` may strip the outer pair), so a separator inside them splits too:
/// the odd half is then unknown, and counts as running a program.
fn effect_segments(command: &str, os: Os) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        if os == Os::Unix {
            if c == '\\' && quote != Some('\'') {
                cur.push(c);
                cur.extend(chars.next());
                continue;
            }
            match quote {
                Some(q) if c == q => quote = None,
                None if c == '"' || c == '\'' => quote = Some(c),
                _ => {}
            }
        }
        let separator = matches!(c, '&' | '|' | '\n' | '\r') || (os == Os::Unix && c == ';');
        if separator && quote.is_none() {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out.retain(|s| !s.trim().is_empty());
    out
}

#[derive(Debug, Clone)]
struct LooseWord {
    text: String,
    was_quoted: bool,
    has_caret_escape: bool,
}

/// Words of a command segment split at whitespace and redirection/grouping
/// characters (`< > ( )`), concatenating adjacent quoted and unquoted
/// fragments so `.^.` or `'.'./secret` cannot hide `..` by splitting words.
fn loose_words(s: &str, os: Os) -> Vec<LooseWord> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut was_quoted = false;
    let mut has_caret_escape = false;
    let mut quote: Option<char> = None;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if os == Os::Unix && q == '"' && c == '\\' {
                if let Some(&next) = chars.peek() {
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        cur.push(next);
                        chars.next();
                        continue;
                    }
                }
                cur.push(c);
            } else {
                cur.push(c);
            }
            continue;
        }
        if c == '"' || (c == '\'' && os == Os::Unix) {
            in_word = true;
            was_quoted = true;
            quote = Some(c);
            continue;
        }
        if os == Os::Windows && c == '^' {
            in_word = true;
            has_caret_escape = true;
            if let Some(next) = chars.next() {
                cur.push(next);
            }
            continue;
        }
        if os == Os::Unix && c == '\\' {
            in_word = true;
            if let Some(next) = chars.next() {
                cur.push(next);
            }
            continue;
        }
        if c.is_whitespace() || matches!(c, '&' | '|' | '<' | '>' | ';' | '(' | ')') {
            if in_word {
                if !cur.trim().is_empty() {
                    out.push(LooseWord {
                        text: std::mem::take(&mut cur),
                        was_quoted,
                        has_caret_escape,
                    });
                } else {
                    cur.clear();
                }
                in_word = false;
                was_quoted = false;
                has_caret_escape = false;
            }
            continue;
        }
        in_word = true;
        cur.push(c);
    }
    if in_word && !cur.trim().is_empty() {
        out.push(LooseWord {
            text: cur,
            was_quoted,
            has_caret_escape,
        });
    }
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
    // Windows rooted path with a leading single backslash (`\Users\x`).
    if os == Os::Windows && w.starts_with('\\') {
        return true;
    }
    if w.starts_with('/') {
        return !(os == Os::Windows && windows_switch(w).is_some());
    }
    if w == "~" || w.starts_with("~/") || (os == Os::Windows && w.starts_with("~\\")) {
        return true;
    }
    w.split(['/', '\\']).any(|seg| seg == "..")
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// `arg` as an absolute, normalized path, or `None` when it cannot be known
/// (a drive-relative `C:x`, `~user`, a hidden-file wildcard in `sh`, brace
/// expansion, or wildcard followed by `..`).
pub fn resolve(arg: &str, cwd: &str, os: Os, home: Option<&str>) -> Option<String> {
    let mut a = arg.to_string();
    if os == Os::Windows && (a.starts_with("\\\\?\\") || a.starts_with("\\\\.\\")) {
        return None;
    }
    // Bash expands braces even in sh mode (`/bin/sh` on macOS).
    if os == Os::Unix && (a.contains('{') || a.contains('}')) {
        return None;
    }
    // Windows alternate data streams (`file::$DATA`, `file:stream`).
    if os == Os::Windows && has_windows_ads(&a) {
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
    // Reject if the suffix after the wildcard contains a `..` segment.
    if let Some(at) = a.find(['*', '?', '[']) {
        let tail = &a[at..];
        if tail.split(['/', '\\']).any(|seg| seg == "..") {
            return None;
        }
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
    Some(normalize_os(&absolute, os))
}

fn has_windows_ads(p: &str) -> bool {
    let b = p.as_bytes();
    let start = if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        2
    } else {
        0
    };
    p[start..].contains(':')
}

fn has_wildcard(p: &str) -> bool {
    p.contains(['*', '?', '['])
}

/// If `p` is an MSYS2 POSIX drive path on Windows (`/c/Users/...`), return
/// the equivalent drive path (`C:/Users/...`).
fn msys_drive_alias(p: &str) -> Option<String> {
    let u = p.replace('\\', "/");
    let b = u.as_bytes();
    if b.len() >= 3
        && b[0] == b'/'
        && b[1].is_ascii_alphabetic()
        && (b[2] == b'/' || b.len() == 2)
    {
        return Some(format!("{}:{}", (b[1] as char).to_ascii_uppercase(), &u[2..]));
    }
    None
}

/// Canonicalize the nearest existing ancestor of `path` on the current OS so
/// Windows 8.3 short names (`SSH~1`) and NTFS junctions resolve to their real
/// paths. Falls back to lexical normalization when nothing exists on disk.
fn canonicalize_if_current(path: &str, os: Os) -> String {
    if os != Os::current() {
        return path.to_string();
    }
    let p = Path::new(path);
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = p.to_path_buf();
    loop {
        if let Ok(real) = std::fs::canonicalize(&cur) {
            let mut out = real;
            for seg in missing.into_iter().rev() {
                out.push(seg);
            }
            let s = out.to_string_lossy().replace('\\', "/");
            let s = if os == Os::Windows {
                if let Some(rest) = s.strip_prefix("//?/UNC/") {
                    format!("//{rest}")
                } else {
                    s.strip_prefix("//?/").unwrap_or(&s).to_string()
                }
            } else {
                s
            };
            return normalize_os(&s, os);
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

/// Separators unified, `.` and `..` folded, no trailing slash (except root).
/// On Windows, also strip trailing dots and spaces from segments (Win32 does).
fn normalize_os(p: &str, os: Os) -> String {
    let unc = p.starts_with("//");
    let rooted = p.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        let seg = if os == Os::Windows && seg != "." && seg != ".." {
            seg.trim_end_matches(['.', ' '])
        } else {
            seg
        };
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

fn fold_norm(s: &str, os: Os) -> String {
    let n = normalize_os(&s.replace('\\', "/"), os);
    let n = if n == "/" {
        n
    } else {
        n.trim_end_matches('/').to_string()
    };
    if os == Os::Windows {
        n.to_lowercase()
    } else {
        n
    }
}

/// Whether `target` is `base` or inside it. Lexical; case-insensitive on
/// Windows, whose file names are.
pub fn within(base: &str, target: &str, os: Os) -> bool {
    let (b, t) = (fold_norm(base, os), fold_norm(target, os));
    within_folded(&b, &t)
}

fn within_folded(b: &str, t: &str) -> bool {
    if b.is_empty() {
        return false;
    }
    if b == "/" {
        return t.starts_with('/');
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
    [
        ".ssh",
        ".gnupg",
        ".aws",
        ".kube",
        ".azure",
        ".docker",
        ".netrc",
        ".git-credentials",
        ".npmrc",
        ".config/gh",
    ]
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
    let (kind, program, raw, mut unresolved, not_read, recursive) =
        match parse_read(command, os, unix_find) {
            Ok((call, rec)) => (Kind::Read, Some(call.program), call.paths, Vec::new(), None, rec),
            Err(why) => {
                let (p, u) = write_paths(command, os);
                (Kind::Write, None, p, u, Some(why), false)
            }
        };
    // Track (resolved_path, can_expand_children) so wildcard targets and
    // recursive readers also trigger the reverse-`within` check against
    // protected folders.
    let mut targets: Vec<(String, bool)> = Vec::new();
    let push_target = |targets: &mut Vec<(String, bool)>, r: String, expands: bool| {
        let real = canonicalize_if_current(&r, os);
        targets.push((real, expands));
    };
    match cwd.as_deref() {
        Some(c) => {
            // Only mark `cwd` as expanding when the command has no explicit
            // target paths (so `rg TODO src` does not falsely flag protected
            // siblings of `src` under `cwd`).
            push_target(&mut targets, c.to_string(), recursive && raw.is_empty());
            for p in &raw {
                let expands = recursive || has_wildcard(p);
                match resolve(p, c, os, home) {
                    Some(r) => push_target(&mut targets, r, expands),
                    None => unresolved.push(p.clone()),
                }
                if os == Os::Windows {
                    if let Some(alias) = msys_drive_alias(p) {
                        if let Some(r) = resolve(&alias, c, os, home) {
                            push_target(&mut targets, r, expands);
                        }
                    }
                }
            }
        }
        None => {
            concerns.push(Concern::NoFolder);
            for p in &raw {
                let expands = recursive || has_wildcard(p);
                if is_absolute(p, os) {
                    if let Some(r) = resolve(p, "/", os, home) {
                        push_target(&mut targets, r, expands);
                    }
                }
                if os == Os::Windows {
                    if let Some(alias) = msys_drive_alias(p) {
                        if let Some(r) = resolve(&alias, "/", os, home) {
                            push_target(&mut targets, r, expands);
                        }
                    }
                }
            }
        }
    }
    // Pre-normalize scope folders once per judgement (and canonicalize on the
    // current OS so junctions/8.3 names match consistently).
    let fold_list = |dirs: &[String]| -> Vec<String> {
        dirs.iter()
            .map(|d| fold_norm(&canonicalize_if_current(d, os), os))
            .collect()
    };
    let s_write = fold_list(&scope.write);
    let s_read_extra = fold_list(&scope.read_extra);
    let s_protected = fold_list(&scope.protected);
    let s_exempt = fold_list(&scope.exempt);
    let inside = |dirs: &[String], t: &str| dirs.iter().any(|d| within_folded(d, t));
    for (t, expands) in targets {
        let tf = fold_norm(&t, os);
        let hits_protected = inside(&s_protected, &tf) && !inside(&s_exempt, &tf);
        // Reverse `within`: when a wildcard or recursive reader targets an
        // ancestor of a protected folder (e.g. `cat /home/*/.ssh/id_rsa` or
        // `dir /s C:\Users\me`), flag it even though the ancestor itself is not
        // protected.
        let reaches_protected = !hits_protected
            && expands
            && !inside(&s_exempt, &tf)
            && s_protected
                .iter()
                .any(|prot| !prot.is_empty() && within_folded(&tf, prot) && !inside(&s_exempt, prot));
        let concern = if hits_protected || reaches_protected {
            Some(Concern::Protected(t))
        } else {
            match kind {
                Kind::Write if !inside(&s_write, &tf) => Some(Concern::WriteOutside(t)),
                Kind::Read
                    if !scope.read_anywhere
                        && !inside(&s_write, &tf)
                        && !inside(&s_read_extra, &tf) =>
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
