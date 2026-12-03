//! Whether a command the model wants to run on a server only looks.
//!
//! `ssh_inspect` calls that pass run at once, without asking; anything else
//! goes to the user. So this errs one way only: a command it cannot read is
//! not read-only. It is a lexical check over a known list (each stage of a
//! pipeline must be a command that cannot change anything, used in a way
//! that cannot), not a shell parser, and anything clever (`;`, `&&`, command
//! substitution, a redirect to a file, `sudo`) is simply not on it.

/// Redirects that write nowhere: discarding errors, or folding them into
/// the output.
const HARMLESS_REDIRECTS: [&str; 3] = ["2>/dev/null", "2>&1", ">/dev/null"];

/// Commands that read and print, whatever their arguments.
const READERS: &[&str] = &[
    "cat",
    "head",
    "tail",
    "less",
    "more",
    "ls",
    "stat",
    "file",
    "wc",
    "grep",
    "egrep",
    "fgrep",
    "zgrep",
    "zcat",
    "rg",
    "sort",
    "uniq",
    "cut",
    "tr",
    "column",
    "diff",
    "cmp",
    "md5sum",
    "sha1sum",
    "sha256sum",
    "readlink",
    "realpath",
    "basename",
    "dirname",
    "which",
    "whereis",
    "echo",
    "date",
    "uptime",
    "uname",
    "hostname",
    "whoami",
    "id",
    "groups",
    "w",
    "who",
    "last",
    "df",
    "du",
    "free",
    "lsblk",
    "findmnt",
    "ps",
    "pgrep",
    "pstree",
    "lscpu",
    "lsmem",
    "lsusb",
    "lspci",
    "ss",
    "netstat",
    "nproc",
    "getent",
    "tree",
    "lsof",
    "vmstat",
    "iostat",
    "dig",
    "nslookup",
    "host",
    "ping",
    "tracepath",
    "lsb_release",
    "timedatectl",
    "localectl",
    "hostnamectl",
    "loginctl",
    "dpkg-query",
    "rpm",
    "nl",
    "fold",
    "jq",
    "yq",
    "xxd",
    "od",
    "strings",
    "test",
    "true",
    "printf",
    "locale",
    "arch",
    "sw_vers",
];

/// `find` actions that delete, run or write.
const FIND_WRITES: &[&str] = &[
    "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fprintf", "-fls",
];

/// A `sed -n` script that only prints lines: `'1,40p'`, `'$p'`, `'/re/p'`.
fn sed_prints_only(script: &str) -> bool {
    let s = script.trim_matches(|c| c == '\'' || c == '"');
    let Some(addr) = s.strip_suffix('p') else {
        return false;
    };
    let numeric = addr
        .chars()
        .all(|c| c.is_ascii_digit() || c == ',' || c == '$');
    let pattern = addr.starts_with('/')
        && addr.ends_with('/')
        && addr.len() >= 2
        && !addr[1..addr.len() - 1].contains('/');
    numeric || pattern
}

fn first_word_and_rest(segment: &str) -> Option<(&str, Vec<&str>)> {
    let mut words = segment.split_whitespace();
    let first = words.next()?;
    Some((first, words.collect()))
}

/// The words of `args` that are not flags.
fn plain(args: &[&str]) -> Vec<String> {
    args.iter()
        .filter(|a| !a.starts_with('-'))
        .map(|a| a.trim_matches(|c| c == '"' || c == '\'').to_string())
        .collect()
}

fn subcommand_in(args: &[&str], allowed: &[&str]) -> bool {
    plain(args)
        .first()
        .is_some_and(|s| allowed.contains(&s.as_str()))
}

/// Whether one stage of a pipeline only reads.
fn stage_reads(segment: &str) -> bool {
    let Some((cmd, args)) = first_word_and_rest(segment) else {
        return false;
    };
    // `/usr/bin/cat` is `cat`.
    let cmd = cmd.rsplit('/').next().unwrap_or(cmd);
    match cmd {
        // awk can `system()` and write with `>`, which the redirect check
        // has already refused; `system` and `print >` remain.
        "awk" => !segment.contains("system") && !segment.contains("getline"),
        // Only `sed -n '<lines>p' file`: sed can also write (`w`), run
        // commands (`e`) and edit in place (`-i`).
        "sed" => {
            args.first() == Some(&"-n") && args.get(1).is_some_and(|script| sed_prints_only(script))
        }
        "env" | "printenv" => args.is_empty(),
        "tail" => !args
            .iter()
            .any(|a| *a == "-f" || *a == "-F" || *a == "--follow"),
        "find" => !args.iter().any(|a| FIND_WRITES.contains(a)),
        // `-o FILE` writes the result to a file.
        "sort" | "tree" => !args
            .iter()
            .any(|a| a.starts_with("-o") || a.starts_with("--output")),
        // `uniq IN OUT` writes OUT.
        "uniq" => plain(&args).len() <= 1,
        "jq" => true,
        // `yq -i` edits in place.
        "yq" => !args
            .iter()
            .any(|a| *a == "-i" || a.starts_with("--inplace")),
        "ip" => {
            let p = plain(&args);
            matches!(
                p.first().map(String::as_str),
                Some("a" | "addr" | "address" | "r" | "route" | "l" | "link" | "n" | "neigh")
            ) && !p.iter().skip(1).any(|w| {
                matches!(
                    w.as_str(),
                    "add" | "del" | "delete" | "set" | "flush" | "change" | "replace" | "append"
                )
            })
        }
        "systemctl" => subcommand_in(
            &args,
            &[
                "status",
                "show",
                "cat",
                "list-units",
                "list-unit-files",
                "list-timers",
                "list-sockets",
                "list-dependencies",
                "is-active",
                "is-enabled",
                "is-failed",
                "get-default",
            ],
        ),
        "journalctl" => !args.iter().any(|a| {
            a.starts_with("--vacuum")
                || *a == "--rotate"
                || *a == "--flush"
                || *a == "-f"
                || *a == "--follow"
                || *a == "--setup-keys"
                || *a == "--relinquish-var"
        }),
        "docker" | "podman" => {
            let p = plain(&args);
            let sub = p.first().map(String::as_str);
            let sub2 = p.get(1).map(String::as_str);
            match sub {
                Some(
                    "ps" | "images" | "inspect" | "version" | "info" | "top" | "port" | "diff"
                    | "history",
                ) => true,
                Some("logs") => !args.iter().any(|a| *a == "-f" || *a == "--follow"),
                Some("stats") => args.contains(&"--no-stream"),
                Some("image" | "container" | "network" | "volume" | "context" | "plugin") => {
                    matches!(sub2, Some("ls" | "list" | "inspect"))
                }
                Some("system") => matches!(sub2, Some("df" | "info")),
                Some("compose") => {
                    matches!(
                        sub2,
                        Some("ps" | "ls" | "config" | "version" | "images" | "top")
                    ) || (sub2 == Some("logs")
                        && !args.iter().any(|a| *a == "-f" || *a == "--follow"))
                }
                _ => false,
            }
        }
        "apt" => subcommand_in(
            &args,
            &["list", "show", "policy", "search", "depends", "rdepends"],
        ),
        "apt-cache" => subcommand_in(
            &args,
            &[
                "policy", "show", "search", "depends", "rdepends", "madison", "showpkg",
            ],
        ),
        "dpkg" => args.first().is_some_and(|a| {
            matches!(
                *a,
                "-l" | "-L"
                    | "-s"
                    | "-S"
                    | "-p"
                    | "--list"
                    | "--listfiles"
                    | "--status"
                    | "--search"
                    | "--print-architecture"
                    | "--get-selections"
            )
        }),
        "dnf" | "yum" => subcommand_in(&args, &["list", "info", "search", "repolist", "provides"]),
        "snap" => subcommand_in(&args, &["list", "info", "services"]),
        "brew" => {
            subcommand_in(
                &args,
                &["list", "info", "outdated", "config", "deps", "leaves"],
            ) || args == ["services", "list"]
                || args == ["--version"]
        }
        "launchctl" => subcommand_in(&args, &["list", "print", "print-disabled"]),
        "apk" => subcommand_in(&args, &["info", "search", "list", "policy"]),
        "pacman" => args.first().is_some_and(|a| a.starts_with("-Q")),
        "crontab" => args == ["-l"],
        "ufw" => args.first() == Some(&"status"),
        "nginx" => args
            .iter()
            .all(|a| matches!(*a, "-t" | "-T" | "-v" | "-V" | "-q")),
        "curl" => args.iter().all(|a| {
            if let Some(long) = a.strip_prefix("--") {
                matches!(
                    long,
                    "head"
                        | "silent"
                        | "show-error"
                        | "include"
                        | "location"
                        | "insecure"
                        | "fail"
                        | "max-time"
                        | "connect-timeout"
                        | "verbose"
                )
            } else if let Some(short) = a.strip_prefix('-') {
                !short.is_empty() && short.chars().all(|c| "sSIiLkfvm".contains(c))
            } else {
                true
            }
        }),
        "rpm" => args.first().is_some_and(|a| a.starts_with("-q")),
        _ => READERS.contains(&cmd),
    }
}

/// Whether `command`, run by the server's shell, only reads.
pub fn is_read_only(command: &str) -> bool {
    let mut c = command.trim().to_string();
    if c.is_empty() || c.contains('\n') || c.contains('\r') {
        return false;
    }
    for r in HARMLESS_REDIRECTS {
        c = c.replace(r, " ");
    }
    if c.contains([';', '&', '`', '>', '<'])
        || c.contains("$(")
        || c.contains("||")
        || c.contains("sudo")
        || c.contains(" su ")
        || c.starts_with("su ")
    {
        return false;
    }
    c.split('|').all(|segment| {
        let s = segment.trim();
        // A leading `VAR=value` changes what the command does.
        !s.is_empty()
            && !s.split_whitespace().next().is_some_and(|w| w.contains('='))
            && stage_reads(s)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looking_around_is_read_only() {
        for c in [
            "cat /etc/nginx/nginx.conf",
            "ls -la /etc/nginx/sites-enabled",
            "docker ps -a",
            "docker compose ls",
            "docker logs --tail 50 web",
            "docker image ls",
            "systemctl status nginx --no-pager",
            "systemctl --no-pager list-units --type=service",
            "journalctl -u nginx -n 100 --no-pager",
            "apt list --installed 2>/dev/null | grep nginx",
            "dpkg -l | grep -i docker",
            "ss -tlnp",
            "ip addr",
            "df -h",
            "find /etc/nginx -name '*.conf'",
            "grep -rn server_name /etc/nginx 2>&1 | head -50",
            "curl -sI http://localhost:8080",
            "uname -a",
            "crontab -l",
            "awk '{print $1}' /etc/passwd",
            "sed -n '1,40p' /etc/ssh/sshd_config",
            "sort /etc/passwd | uniq",
            "sw_vers",
            "brew list --versions",
            "brew services list",
            "launchctl list | grep nginx",
            "launchctl print system/com.openssh.sshd",
        ] {
            assert!(is_read_only(c), "{c} should be read-only");
        }
    }

    #[test]
    fn anything_that_could_change_the_server_is_not() {
        for c in [
            "",
            "rm -rf /tmp/x",
            "sudo cat /etc/shadow",
            "cat /etc/hosts; rm x",
            "ls && reboot",
            "echo hi > /etc/motd",
            "cat x | tee /etc/y",
            "echo $(reboot)",
            "echo `reboot`",
            "find / -name x -delete",
            "find / -exec rm {} +",
            "sed -i 's/a/b/' /etc/x",
            "docker run -d nginx",
            "docker rm web",
            "docker compose up -d",
            "docker logs -f web",
            "systemctl restart nginx",
            "apt install nginx",
            "apt-get update",
            "ip addr add 10.0.0.2/24 dev eth0",
            "curl -o /tmp/x http://e.com",
            "curl -X POST http://e.com",
            "tail -f /var/log/syslog",
            "PATH=/tmp ls",
            "awk 'BEGIN{system(\"reboot\")}'",
            "sort -o /etc/passwd /tmp/x",
            "ls\nreboot",
            "su - root",
            "bash -c 'ls'",
            "python3 -c 'print(1)'",
            "crontab -r",
            "sed 's/a/b/w /etc/x' f",
            "sed -n '1e reboot' f",
            "uniq a b",
            "yq -i .a=1 f.yaml",
            "brew install nginx",
            "brew services start nginx",
            "launchctl load /Library/LaunchDaemons/x.plist",
            "launchctl kickstart -k system/x",
        ] {
            assert!(!is_read_only(c), "{c} should not be read-only");
        }
    }
}
