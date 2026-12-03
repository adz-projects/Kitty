//! What a script's files would change on the server, for its card.
//!
//! A `run_ssh_script` call carries whole files (a config, a compose file, a
//! unit) that its script installs with `install`, `cp`, `mv` or `cat >`.
//! [`targets`] reads the script for where each one goes; [`fetch`] reads the
//! server's current copy of each, in one read-only connection; [`line_diff`]
//! compares them. The card then shows the changed lines rather than the
//! whole file. A destination Kitty cannot read from the script (a variable,
//! a path built at run time) is listed as unknown, never guessed.

use std::time::Duration;

use base64::Engine as _;
use serde::Serialize;

use super::exe;

/// Largest server file Kitty fetches to compare.
const MAX_REMOTE_BYTES: u64 = 256 * 1024;

/// Most lines × lines the comparison does; past it the card shows only the
/// line counts.
const MAX_DIFF_CELLS: usize = 4_000_000;

/// Lines of unchanged text kept around each change.
const CONTEXT: usize = 3;

/// A word of a shell line, its quotes taken off. A naive split: it is for
/// finding paths, not for running anything.
fn words(line: &str) -> Vec<String> {
    line.split_whitespace()
        .map(|w| w.trim_matches(|c| c == '"' || c == '\'').to_string())
        .collect()
}

/// A destination Kitty can name on the server: absolute or in the home
/// folder, of plain characters, without `..`.
fn plain_path(p: &str) -> bool {
    let rest = p
        .strip_prefix('/')
        .or_else(|| p.strip_prefix("~/"))
        .or_else(|| p.strip_prefix("$HOME/"));
    rest.is_some_and(|r| {
        !r.split('/').any(|seg| seg == "..")
            && r.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '@' | '+')
            })
    }) && p.len() <= 400
}

/// A source word that names one of the uploaded files.
fn file_named<'a>(word: &str, names: &'a [String]) -> Option<&'a String> {
    let w = word.strip_prefix("./").unwrap_or(word);
    names.iter().find(|n| n.as_str() == w)
}

/// Where the script puts each uploaded file: `(file, destination)`, the
/// destination `None` when the script does not say it plainly. A file the
/// script never installs is left out.
pub fn targets(script: &str, names: &[String]) -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    let mut add = |name: &String, dest: Option<String>| {
        if !out.iter().any(|(n, d)| n == name && *d == dest) {
            out.push((name.clone(), dest));
        }
    };
    let joined = script.replace("\\\r\n", " ").replace("\\\n", " ");
    for line in joined.lines() {
        let line = line.split(" #").next().unwrap_or(line);
        let mut w = words(line);
        while w.first().is_some_and(|x| x == "sudo") {
            w.remove(0);
        }
        let Some(cmd) = w.first().cloned() else {
            continue;
        };
        match cmd.as_str() {
            "install" | "cp" | "mv" => {
                let mut plain = Vec::new();
                let mut target_dir = None;
                let mut i = 1;
                while i < w.len() {
                    let a = &w[i];
                    if cmd == "install" && matches!(a.as_str(), "-m" | "-o" | "-g") {
                        i += 2;
                        continue;
                    }
                    if a == "-t" || a == "--target-directory" {
                        target_dir = w.get(i + 1).cloned();
                        i += 2;
                        continue;
                    }
                    if let Some(d) = a.strip_prefix("--target-directory=") {
                        target_dir = Some(d.to_string());
                    } else if !a.starts_with('-') {
                        plain.push(a.clone());
                    }
                    i += 1;
                }
                let (sources, dest) = match target_dir {
                    Some(d) => (
                        plain.as_slice(),
                        Some(format!("{}/", d.trim_end_matches('/'))),
                    ),
                    None => match plain.split_last() {
                        Some((last, rest)) if !rest.is_empty() => (rest, Some(last.clone())),
                        _ => continue,
                    },
                };
                for src in sources {
                    if let Some(name) = file_named(src, names) {
                        let dest = dest.as_ref().filter(|d| plain_path(d)).map(|d| {
                            if d.ends_with('/') || sources.len() > 1 {
                                format!("{}/{name}", d.trim_end_matches('/'))
                            } else {
                                d.clone()
                            }
                        });
                        add(name, dest);
                    }
                }
            }
            // `cat file > dest`, `cat file | tee dest`.
            "cat" => {
                let Some(name) = w.get(1).and_then(|s| file_named(s, names)) else {
                    continue;
                };
                let dest = w
                    .iter()
                    .position(|x| x == ">" || x == "tee")
                    .and_then(|i| w[i + 1..].iter().find(|x| !x.starts_with('-')))
                    .or_else(|| {
                        w.iter()
                            .find_map(|x| x.strip_prefix('>').filter(|r| !r.is_empty()).map(|_| x))
                    })
                    .map(|d| d.trim_start_matches('>').to_string())
                    .filter(|d| plain_path(d));
                add(name, dest);
            }
            _ => {}
        }
    }
    // Uploaded files the script names some other way.
    for name in names {
        if !out.iter().any(|(n, _)| n == name)
            && joined
                .split(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                .any(|w| w.strip_prefix("./").unwrap_or(w) == name)
        {
            out.push((name.clone(), None));
        }
    }
    out
}

/// One line of a comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiffLine {
    /// `same`, `add`, `del`, or `gap` (unchanged lines left out).
    pub kind: &'static str,
    pub text: String,
}

/// The changed lines between `old` and `new`, with [`CONTEXT`] lines around
/// each change. `None` when the files are too large to compare.
pub fn line_diff(old: &str, new: &str) -> Option<Vec<DiffLine>> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    // Common ends first: most edits touch a few lines of a long file.
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..]
        .iter()
        .rev()
        .zip(b[head..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (ma, mb) = (&a[head..a.len() - tail], &b[head..b.len() - tail]);
    if ma.len().saturating_mul(mb.len()) > MAX_DIFF_CELLS {
        return None;
    }
    // Longest common subsequence over the middle.
    let (n, m) = (ma.len(), mb.len());
    let mut lcs = vec![0u32; (n + 1) * (m + 1)];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * (m + 1) + j] = if ma[i] == mb[j] {
                lcs[(i + 1) * (m + 1) + j + 1] + 1
            } else {
                lcs[(i + 1) * (m + 1) + j].max(lcs[i * (m + 1) + j + 1])
            };
        }
    }
    let mut all: Vec<DiffLine> = a[..head]
        .iter()
        .map(|t| DiffLine {
            kind: "same",
            text: t.to_string(),
        })
        .collect();
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && ma[i] == mb[j] {
            all.push(DiffLine {
                kind: "same",
                text: ma[i].to_string(),
            });
            i += 1;
            j += 1;
        } else if j < m && (i == n || lcs[i * (m + 1) + j + 1] >= lcs[(i + 1) * (m + 1) + j]) {
            all.push(DiffLine {
                kind: "add",
                text: mb[j].to_string(),
            });
            j += 1;
        } else {
            all.push(DiffLine {
                kind: "del",
                text: ma[i].to_string(),
            });
            i += 1;
        }
    }
    all.extend(a[a.len() - tail..].iter().map(|t| DiffLine {
        kind: "same",
        text: t.to_string(),
    }));
    // Keep the changes and their context; fold the rest into gaps.
    let changed: Vec<usize> = (0..all.len()).filter(|&k| all[k].kind != "same").collect();
    let keep = |k: usize| {
        changed
            .iter()
            .any(|&c| k + CONTEXT >= c && k <= c + CONTEXT)
    };
    let mut out = Vec::new();
    let mut skipped = 0;
    for (k, line) in all.into_iter().enumerate() {
        if keep(k) {
            if skipped > 0 {
                out.push(DiffLine {
                    kind: "gap",
                    text: format!("{skipped} unchanged line(s)"),
                });
                skipped = 0;
            }
            out.push(line);
        } else {
            skipped += 1;
        }
    }
    if skipped > 0 && !out.is_empty() {
        out.push(DiffLine {
            kind: "gap",
            text: format!("{skipped} unchanged line(s)"),
        });
    }
    Some(out)
}

/// The server's copy of a destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remote {
    /// Not there: the file would be new.
    Missing { path: String },
    /// There, but the login user cannot read it.
    Unreadable { path: String },
    /// Over [`MAX_REMOTE_BYTES`].
    Large { path: String },
    /// Its bytes.
    File { path: String, bytes: Vec<u8> },
}

/// The read-only script that reports each destination: `@@kitty <i> <state>
/// <path>`, then the file in base64 for a readable one. A destination that
/// is a folder means the file goes inside it, as `cp` and `install` take it.
pub fn fetch_script(items: &[(String, String)]) -> String {
    let mut s = String::new();
    for (i, (name, dest)) in items.iter().enumerate() {
        let dest = match dest.strip_prefix("~/") {
            Some(rest) => format!("$HOME/{rest}"),
            None => dest.clone(),
        };
        s.push_str(&format!(
            "D=\"{dest}\"; if [ -d \"$D\" ]; then D=\"$D/{name}\"; fi; \
             if [ ! -e \"$D\" ]; then echo \"@@kitty {i} missing $D\"; \
             elif [ ! -r \"$D\" ]; then echo \"@@kitty {i} unreadable $D\"; \
             elif [ \"$(wc -c < \"$D\")\" -gt {MAX_REMOTE_BYTES} ]; then echo \"@@kitty {i} large $D\"; \
             else echo \"@@kitty {i} file $D\"; base64 < \"$D\"; fi; "
        ));
    }
    s.push_str("echo @@kitty end");
    s
}

/// Read what [`fetch_script`] printed: one [`Remote`] per item, in order.
pub fn parse_fetch(out: &str, count: usize) -> Option<Vec<Option<Remote>>> {
    if !out.contains("@@kitty end") {
        return None;
    }
    let mut found: Vec<Option<Remote>> = vec![None; count];
    let mut current: Option<(usize, String, String)> = None;
    let flush = |cur: Option<(usize, String, String)>, found: &mut Vec<Option<Remote>>| {
        if let Some((i, path, b64)) = cur {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64.as_bytes())
                .unwrap_or_default();
            if let Some(slot) = found.get_mut(i) {
                *slot = Some(Remote::File { path, bytes });
            }
        }
    };
    for line in out.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("@@kitty ") {
            flush(current.take(), &mut found);
            let mut parts = rest.splitn(3, ' ');
            let (Some(i), Some(state)) = (parts.next(), parts.next()) else {
                continue;
            };
            let Ok(i) = i.parse::<usize>() else {
                continue;
            };
            let path = parts.next().unwrap_or("").to_string();
            let remote = match state {
                "missing" => Some(Remote::Missing { path }),
                "unreadable" => Some(Remote::Unreadable { path }),
                "large" => Some(Remote::Large { path }),
                "file" => {
                    current = Some((i, path, String::new()));
                    None
                }
                _ => None,
            };
            if let (Some(r), Some(slot)) = (remote, found.get_mut(i)) {
                *slot = Some(r);
            }
        } else if let Some((_, _, b64)) = current.as_mut() {
            b64.push_str(line.trim());
        }
    }
    flush(current, &mut found);
    Some(found)
}

/// Read the server's copies of `items` (`(file name, destination)`), through
/// `sudo -n` when `as_root` (the host needs no sudo password).
pub async fn fetch(
    alias: &str,
    items: &[(String, String)],
    as_root: bool,
) -> Result<Vec<Option<Remote>>, String> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let script = fetch_script(items);
    let command = format!("{}sh -c '{script}'", if as_root { "sudo -n " } else { "" });
    let mut cmd = exe::command("ssh")?;
    cmd.args(exe::NON_INTERACTIVE).arg(alias).arg(command);
    let out = exe::run(cmd, Duration::from_secs(60)).await?;
    if out.code == Some(255) {
        return Err(exe::explain_failure(&out.stderr));
    }
    parse_fetch(&out.stdout, items.len()).ok_or_else(|| {
        format!(
            "Kitty could not read the files on the server: {}",
            out.stderr.trim()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn install_cp_mv_and_cat_name_their_destinations() {
        let script = "#!/usr/bin/env bash\nset -euo pipefail\n\
            install -m 644 app.conf /etc/nginx/sites-available/app\n\
            sudo install -D -o root -g root -m 600 env /srv/app/.env  # secrets\n\
            cp ./compose.yml /srv/app/\n\
            mv unit.service \\\n  /etc/systemd/system/app.service\n\
            cat motd > /etc/motd\n\
            cat hosts | tee -a /etc/hosts\n\
            install -m 644 -t /etc/cron.d job\n\
            cp script.sh \"$DIR/script.sh\"\n\
            bash ./setup.sh\n";
        let got = targets(
            script,
            &names(&[
                "app.conf",
                "env",
                "compose.yml",
                "unit.service",
                "motd",
                "hosts",
                "job",
                "script.sh",
                "setup.sh",
                "unused.txt",
            ]),
        );
        let dest = |n: &str| {
            got.iter()
                .find(|(x, _)| x == n)
                .map(|(_, d)| d.clone())
                .unwrap_or_else(|| panic!("{n} missing from {got:?}"))
        };
        assert_eq!(
            dest("app.conf").as_deref(),
            Some("/etc/nginx/sites-available/app")
        );
        assert_eq!(dest("env").as_deref(), Some("/srv/app/.env"));
        assert_eq!(dest("compose.yml").as_deref(), Some("/srv/app/compose.yml"));
        assert_eq!(
            dest("unit.service").as_deref(),
            Some("/etc/systemd/system/app.service")
        );
        assert_eq!(dest("motd").as_deref(), Some("/etc/motd"));
        assert_eq!(dest("hosts").as_deref(), Some("/etc/hosts"));
        assert_eq!(dest("job").as_deref(), Some("/etc/cron.d/job"));
        assert_eq!(dest("script.sh"), None, "a variable is not guessed");
        assert_eq!(dest("setup.sh"), None, "run, not installed");
        assert!(!got.iter().any(|(n, _)| n == "unused.txt"));
    }

    #[test]
    fn a_destination_must_be_a_plain_path() {
        assert!(plain_path("/etc/nginx/nginx.conf"));
        assert!(plain_path("~/app/config.yml"));
        assert!(plain_path("$HOME/.config/x"));
        for bad in [
            "relative/x",
            "/etc/../shadow",
            "/etc/$(id)",
            "/a b",
            "/a;b",
            "$DIR/x",
        ] {
            assert!(!plain_path(bad), "{bad}");
        }
    }

    #[test]
    fn a_diff_keeps_changes_and_their_context() {
        let old: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let new = old.replace("line 10\n", "line ten\n") + "line 21\n";
        let d = line_diff(&old, &new).unwrap();
        let kinds: Vec<&str> = d.iter().map(|l| l.kind).collect();
        assert_eq!(kinds.first(), Some(&"gap"));
        assert!(d.contains(&DiffLine {
            kind: "del",
            text: "line 10".into()
        }));
        assert!(d.contains(&DiffLine {
            kind: "add",
            text: "line ten".into()
        }));
        assert!(d.contains(&DiffLine {
            kind: "add",
            text: "line 21".into()
        }));
        assert!(d.iter().filter(|l| l.kind == "same").count() <= 4 * CONTEXT);
        assert!(line_diff("a\nb\n", "a\nb\n").unwrap().is_empty());
    }

    #[test]
    fn the_fetch_output_reads_back() {
        let items = vec![
            ("a.conf".to_string(), "/etc/a".to_string()),
            ("b".to_string(), "~/b".to_string()),
            ("c".to_string(), "/root/c".to_string()),
        ];
        let s = fetch_script(&items);
        assert!(!s.contains('\''), "it is quoted whole for sh -c");
        assert!(s.contains("D=\"$HOME/b\""));
        let out = "@@kitty 0 file /etc/a\naGVsbG8K\n@@kitty 1 missing /home/u/b\n\
                   @@kitty 2 unreadable /root/c\n@@kitty end\n";
        let got = parse_fetch(out, 3).unwrap();
        assert_eq!(
            got[0],
            Some(Remote::File {
                path: "/etc/a".into(),
                bytes: b"hello\n".to_vec()
            })
        );
        assert_eq!(
            got[1],
            Some(Remote::Missing {
                path: "/home/u/b".into()
            })
        );
        assert!(matches!(got[2], Some(Remote::Unreadable { .. })));
        assert!(
            parse_fetch("@@kitty 0 missing /x\n", 1).is_none(),
            "cut off"
        );
    }
}
