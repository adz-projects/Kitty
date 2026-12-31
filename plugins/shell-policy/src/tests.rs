use super::*;

const W: Os = Os::Windows;
const U: Os = Os::Unix;

fn read(cmd: &str, os: Os) -> ReadCall {
    as_read(cmd, os, false).unwrap_or_else(|e| panic!("{cmd:?} should read: {e}"))
}

fn not_read(cmd: &str, os: Os) -> String {
    as_read(cmd, os, false)
        .err()
        .unwrap_or_else(|| panic!("{cmd:?} should not pass as a read"))
}

fn win_scope() -> Scope {
    Scope {
        write: vec!["C:/chats/c1".into()],
        read_extra: vec![
            "C:/Users/me/.cache/kitty-chats/c1".into(),
            "D:/inbox/attached.pdf".into(),
        ],
        read_anywhere: false,
        protected: vec![
            "C:/Users/me/.cache/kitty-chats".into(),
            "C:/Users/me/AppData/Roaming/BigTinyV2".into(),
            "C:/Users/me/.ssh".into(),
        ],
        exempt: vec![
            "C:/Users/me/.cache/kitty-chats/c1".into(),
            "C:/chats/c1".into(),
        ],
        home: Some("C:/Users/me".into()),
    }
}

fn unix_scope() -> Scope {
    Scope {
        write: vec!["/home/me/chats/c1".into()],
        read_extra: vec![],
        read_anywhere: false,
        protected: default_protected("/home/me"),
        exempt: vec!["/home/me/chats/c1".into()],
        home: Some("/home/me".into()),
    }
}

const WCWD: Option<&str> = Some("C:\\chats\\c1");
const UCWD: Option<&str> = Some("/home/me/chats/c1");

// --- what passes as a read -------------------------------------------------

#[test]
fn the_readers_pass_as_reads_on_their_os() {
    for cmd in [
        "dir",
        "dir /s /b *.md",
        "type notes.txt",
        "tree /f",
        "where python",
        "fc a.txt b.txt",
    ] {
        assert_eq!(read(cmd, W).program, cmd.split_whitespace().next().unwrap());
    }
    for cmd in [
        "ls -la",
        "cat a.txt",
        "head -n 5 a.txt",
        "grep -rn TODO .",
        "find . -name '*.rs'",
        "rg -i todo src",
    ] {
        read(cmd, U);
    }
    // Case and .exe do not matter to cmd.
    assert_eq!(read("FINDSTR.EXE /i x a.txt", W).program, "findstr");
}

#[test]
fn chaining_redirection_and_expansion_are_not_reads() {
    for cmd in [
        "dir & del x",
        "type a > b",
        "dir | sort",
        "type %USERPROFILE%\\x",
        "dir ^& del x",
    ] {
        not_read(cmd, W);
    }
    for cmd in [
        "ls; rm -rf /",
        "cat a > b",
        "ls | sort",
        "cat $HOME/x",
        "cat `which x`",
        "ls $(pwd)",
        "ls\nrm x",
    ] {
        not_read(cmd, U);
    }
    // Even inside quotes: cmd's own quote stripping can unquote them.
    not_read("findstr \"a&b\" x.txt", W);
}

#[test]
fn programs_off_the_list_or_named_by_path_are_not_reads() {
    assert!(not_read("rm -rf x", U).contains("not one of the read commands"));
    assert!(not_read("/usr/bin/ls", U).contains("bare command"));
    assert!(not_read("\"dir\"", W).contains("bare command"));
    not_read("powershell Get-Content x", W);
}

#[test]
fn options_that_write_or_run_are_not_reads_quoted_or_not() {
    for cmd in [
        "find . -delete",
        "find . \"-delete\"",
        "find . -execdir rm {} +",
        "find . -fprint0 out",
        "rg --pre ./x foo",
        "rg --pre=./x foo",
        "tree -o out.txt",
        "file -C -m magic",
        "wc --files0-from=list",
    ] {
        not_read(cmd, U);
    }
}

#[test]
fn options_that_follow_links_are_not_reads() {
    for cmd in [
        "grep -R foo .",
        "grep -nR foo .",
        "rg -L foo",
        "rg --follow foo",
        "find -L .",
        "du -L .",
        "tree -l",
        "ls -RL",
    ] {
        let why = not_read(cmd, U);
        assert!(why.contains("follows links"), "{cmd}: {why}");
    }
    // Lower-case -r is fine for grep.
    read("grep -rn foo .", U);
}

#[test]
fn an_unclosed_quote_is_not_a_read() {
    assert!(not_read("cat 'a", U).contains("quote"));
    assert!(not_read("type \"a", W).contains("quote"));
}

// --- which arguments are paths --------------------------------------------

#[test]
fn a_search_pattern_is_not_a_path() {
    assert_eq!(read("grep -n /api/v1 src", U).paths, vec!["src"]);
    assert_eq!(read("rg -e /etc x.txt", U).paths, vec!["x.txt"]);
    assert_eq!(
        read("findstr /s /i \"two words\" *.md", W).paths,
        vec!["*.md"]
    );
    assert_eq!(
        read("findstr /c:\"a b\" notes.txt", W).paths,
        vec!["notes.txt"]
    );
    assert_eq!(read("find \"needle\" log.txt", W).paths, vec!["log.txt"]);
}

#[test]
fn option_values_that_are_files_are_paths() {
    assert_eq!(read("grep -f /etc/pats x", U).paths, vec!["/etc/pats", "x"]);
    assert_eq!(read("grep -f/etc/pats x", U).paths, vec!["/etc/pats", "x"]);
    assert_eq!(
        read("grep --file=/etc/pats x", U).paths,
        vec!["/etc/pats", "x"]
    );
    assert_eq!(
        read("findstr /g:C:\\pats.txt a.txt", W).paths,
        vec!["C:\\pats.txt", "a.txt"]
    );
    assert_eq!(
        read("findstr /d:C:\\a;C:\\b x *.txt", W).paths,
        vec!["C:\\a", "C:\\b", "*.txt"]
    );
    assert_eq!(
        read("find . -newer /etc/passwd", U).paths,
        vec![".", "/etc/passwd"]
    );
    // Values that are not files are not paths.
    assert_eq!(read("head -n 20 a.txt", U).paths, vec!["a.txt"]);
}

#[test]
fn windows_switches_are_not_paths() {
    assert_eq!(read("dir /a:-d /o-d /b", W).paths, Vec::<String>::new());
    assert_eq!(
        read("dir /s C:\\Users\\me\\Documents", W).paths,
        vec!["C:\\Users\\me\\Documents"]
    );
}

#[test]
fn find_defaults_to_the_working_folder() {
    assert_eq!(read("find -name x", U).paths, vec!["."]);
}

// --- paths found in a write -----------------------------------------------

#[test]
fn a_user_agent_or_mime_type_is_not_a_path() {
    let (p, u) = write_paths(
        "curl -A \"Mozilla/5.0 (Windows NT 10.0)\" -H \"Accept: text/html\" -o out.html https://example.com/a/b",
        W,
    );
    assert!(p.is_empty(), "{p:?}");
    assert!(u.is_empty(), "{u:?}");
}

#[test]
fn windows_switches_in_a_write_are_not_paths() {
    let (p, _) = write_paths("cd /d C:\\chats\\c1 && dir /a:-d /a-d /s & copy a b", W);
    assert_eq!(p, vec!["C:\\chats\\c1"]);
}

#[test]
fn absolute_climbing_and_home_paths_are_found() {
    let (p, _) = write_paths("copy notes.txt \"C:\\Users\\me\\My Docs\\n.txt\"", W);
    assert_eq!(p, vec!["C:\\Users\\me\\My Docs\\n.txt"]);
    let (p, _) = write_paths("move a ..\\..\\b", W);
    assert_eq!(p, vec!["..\\..\\b"]);
    let (p, _) = write_paths("cp a ~/b && rm /tmp/x", U);
    assert_eq!(p, vec!["~/b", "/tmp/x"]);
    let (p, _) = write_paths("Invoke-WebRequest -OutFile:C:\\x.zip -Uri https://e.com", W);
    assert_eq!(p, vec!["C:\\x.zip"]);
    let (p, _) = write_paths("python -c \"open('C:/Users/me/x','w')\"", W);
    assert!(p.iter().any(|x| x.starts_with("C:/Users/me/x")), "{p:?}");
}

#[test]
fn a_path_built_from_a_variable_is_unresolved() {
    let (_, u) = write_paths("copy a %TEMP%\\b", W);
    assert_eq!(u, vec!["%TEMP%\\b"]);
    let (_, u) = write_paths("echo %DATE% > log.txt", W);
    assert!(u.is_empty(), "a variable that isn't a path is fine: {u:?}");
    let (_, u) = write_paths("cp a $HOME/b", U);
    assert_eq!(u, vec!["$HOME/b"]);
}

// --- resolving -------------------------------------------------------------

#[test]
fn paths_resolve_against_the_working_folder() {
    assert_eq!(
        resolve("a\\b.txt", "C:\\chats\\c1", W, None).unwrap(),
        "C:/chats/c1/a/b.txt"
    );
    assert_eq!(
        resolve("..\\..\\x", "C:\\chats\\c1", W, None).unwrap(),
        "C:/x"
    );
    assert_eq!(
        resolve("\\Windows", "C:\\chats\\c1", W, None).unwrap(),
        "C:/Windows"
    );
    assert_eq!(
        resolve("..\\..\\..\\..", "C:\\chats", W, None).unwrap(),
        "C:/"
    );
    assert_eq!(
        resolve("~/x", "/w", U, Some("/home/me")).unwrap(),
        "/home/me/x"
    );
    assert_eq!(resolve("C:\\a\\*.md", "C:\\w", W, None).unwrap(), "C:/a");
    assert_eq!(resolve("*.md", "C:\\w", W, None).unwrap(), "C:/w");
}

#[test]
fn what_cannot_be_known_does_not_resolve() {
    assert!(
        resolve("C:x.txt", "C:\\w", W, None).is_none(),
        "drive-relative"
    );
    assert!(resolve("~other/x", "/w", U, Some("/home/me")).is_none());
    assert!(
        resolve(".*", "/w", U, None).is_none(),
        "sh may expand .* to .."
    );
    assert!(resolve("src/.*", "/w", U, None).is_none());
    assert!(resolve("\\\\?\\C:\\x", "C:\\w", W, None).is_none());
}

#[test]
fn within_is_case_insensitive_only_on_windows() {
    assert!(within("C:/Chats/C1", "c:\\chats\\c1\\x", W));
    assert!(!within("/home/Me", "/home/me/x", U));
    assert!(!within("C:/chats/c1", "C:/chats/c10", W));
}

// --- judging ---------------------------------------------------------------

#[test]
fn reads_in_the_chat_s_folders_run() {
    let s = win_scope();
    for cmd in [
        "dir",
        "type notes.txt",
        "dir C:\\Users\\me\\.cache\\kitty-chats\\c1\\downloads",
        "type D:\\inbox\\attached.pdf",
    ] {
        let j = judge(cmd, WCWD, &s, W, false);
        assert_eq!(j.kind, Kind::Read);
        assert!(!j.needs_person(), "{cmd}: {:?}", j.reason());
    }
}

#[test]
fn a_read_elsewhere_follows_the_setting() {
    let mut s = win_scope();
    let j = judge("dir C:\\Users\\me\\Documents", WCWD, &s, W, false);
    assert_eq!(
        j.concerns,
        vec![Concern::ReadOutside("C:/Users/me/Documents".into())]
    );
    assert!(j
        .reason()
        .unwrap()
        .contains("reads outside this chat's folders"));
    s.read_anywhere = true;
    assert!(!judge("dir C:\\Users\\me\\Documents", WCWD, &s, W, false).needs_person());
}

#[test]
fn protected_places_ask_whatever_the_setting() {
    let mut s = win_scope();
    s.read_anywhere = true;
    for cmd in [
        "type C:\\Users\\me\\.ssh\\kitty_ed25519",
        "dir C:\\Users\\me\\.cache\\kitty-chats\\c2",
        "type C:\\Users\\me\\AppData\\Roaming\\BigTinyV2\\bigtiny.db",
    ] {
        let j = judge(cmd, WCWD, &s, W, false);
        assert!(
            matches!(j.concerns.as_slice(), [Concern::Protected(_)]),
            "{cmd}: {:?}",
            j.concerns
        );
    }
    // The chat's own tool folder sits under the protected root, and is exempt.
    assert!(!judge(
        "dir C:\\Users\\me\\.cache\\kitty-chats\\c1",
        WCWD,
        &s,
        W,
        false
    )
    .needs_person());
    let u = unix_scope();
    assert!(judge("cat ~/.ssh/id_ed25519", UCWD, &u, U, false).needs_person());
}

#[test]
fn writes_ask_outside_the_chat_s_folders_but_never_refuse() {
    let s = win_scope();
    assert!(!judge("mkdir out && copy a.txt out\\", WCWD, &s, W, false).needs_person());
    let j = judge("copy a.txt C:\\Users\\me\\Desktop", WCWD, &s, W, false);
    assert_eq!(j.kind, Kind::Write);
    assert_eq!(
        j.concerns,
        vec![Concern::WriteOutside("C:/Users/me/Desktop".into())]
    );
    // Attached files and the tool folder are for reading.
    let j = judge("del D:\\inbox\\attached.pdf", WCWD, &s, W, false);
    assert!(j.needs_person());
    // The curl that used to be refused outright now just runs.
    let j = judge(
        "curl.exe -L -A \"Mozilla/5.0 (Windows NT 10.0; Win64)\" -o report.pdf https://e.com/r.pdf",
        WCWD,
        &s,
        W,
        false,
    );
    assert!(!j.needs_person(), "{:?}", j.reason());
    // A read that the grammar refuses is judged as a write: inside, it runs.
    assert!(!judge("dir | sort", WCWD, &s, W, false).needs_person());
}

/// However a copy says where it goes, a target outside is seen as one: the
/// "Write files" permission rests on it.
#[test]
fn a_copy_s_target_outside_is_found_whatever_its_switches() {
    let s = win_scope();
    for cmd in [
        "copy /y a.txt C:\\Users\\me\\Desktop",
        "copy /b a.txt+b.txt C:\\Users\\me\\Desktop",
        "xcopy out C:\\Users\\me\\Desktop /s /y",
        "robocopy out C:\\Users\\me\\Desktop /mir",
        "move /y a.txt C:\\Users\\me\\Desktop",
        "echo hi > C:\\Users\\me\\Desktop",
    ] {
        let j = judge(cmd, WCWD, &s, W, false);
        assert!(
            j.concerns
                .contains(&Concern::WriteOutside("C:/Users/me/Desktop".into())),
            "{cmd}: {:?}",
            j.concerns
        );
    }
    let u = unix_scope();
    for cmd in [
        "cp -t /srv/share a.txt",
        "cp --target-directory=/srv/share a.txt",
        "cp -t/srv/share a.txt",
        "cp -t../../../../srv/share a.txt",
        "tee -a /srv/share",
        "cat a.txt | tee -a /srv/share",
        "dd if=a.txt of=/srv/share",
        "rsync -a out/ /srv/share",
        "echo hi >>/srv/share",
    ] {
        let j = judge(cmd, UCWD, &u, U, false);
        assert!(
            j.concerns
                .contains(&Concern::WriteOutside("/srv/share".into())),
            "{cmd}: {:?}",
            j.concerns
        );
    }
}

#[test]
fn a_variable_path_or_a_missing_folder_asks() {
    let s = win_scope();
    let j = judge("copy a %TEMP%\\b", WCWD, &s, W, false);
    assert!(
        matches!(j.concerns.as_slice(), [Concern::Unresolved(_)]),
        "{:?}",
        j.concerns
    );
    let j = judge("dir", None, &s, W, false);
    assert_eq!(j.concerns, vec![Concern::NoFolder]);
    let j = judge("type C:x.txt", WCWD, &s, W, false);
    assert!(
        matches!(j.concerns.as_slice(), [Concern::Unresolved(_)]),
        "{:?}",
        j.concerns
    );
}

#[test]
fn the_working_folder_itself_is_checked() {
    let s = win_scope();
    let j = judge("dir", Some("C:\\Windows"), &s, W, false);
    assert_eq!(j.concerns, vec![Concern::ReadOutside("C:/Windows".into())]);
    let j = judge(
        "mkdir x",
        Some("C:\\Users\\me\\.cache\\kitty-chats\\c1"),
        &s,
        W,
        false,
    );
    assert!(matches!(j.concerns.as_slice(), [Concern::WriteOutside(_)]));
}

#[test]
fn climbing_out_is_caught() {
    let u = unix_scope();
    let j = judge("cat ../../secret", UCWD, &u, U, false);
    assert_eq!(
        j.concerns,
        vec![Concern::ReadOutside("/home/me/secret".into())]
    );
    let j = judge("grep -rn x .*", UCWD, &u, U, false);
    assert!(
        matches!(j.concerns.as_slice(), [Concern::Unresolved(_)]),
        "{:?}",
        j.concerns
    );
}

#[test]
fn unix_find_on_windows_is_parsed_as_unix_find() {
    // Git's find first on the PATH: its paths come first, not a pattern.
    let c = as_read("find C:/Users -name x", W, true).unwrap();
    assert_eq!(c.paths, vec!["C:/Users"]);
    let c = as_read("find \"x\" a.txt", W, false).unwrap();
    assert_eq!(c.paths, vec!["a.txt"]);
}

#[test]
fn the_read_list_on_windows_starts_with_cmd_s_own() {
    let list = available_read_programs(W, Some(""));
    assert_eq!(list, WINDOWS_NATIVE.to_vec());
    assert!(read_programs(W).contains(&"grep"));
    assert!(!read_programs(U).contains(&"dir"));
}

#[test]
fn on_path_finds_a_program_in_a_folder() {
    let dir = std::env::temp_dir().join(format!("shell-policy-path-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("rg.exe"), b"").unwrap();
    std::fs::write(dir.join("rg"), b"").unwrap();
    let p = dir.to_string_lossy().to_string();
    assert!(on_path("rg", W, Some(&format!("C:\\nowhere;{p}"))));
    #[cfg(unix)]
    assert!(on_path("rg", U, Some(&format!("/nowhere:{p}"))));
    assert!(!on_path("grep", U, Some(&p)));
    std::fs::remove_dir_all(&dir).ok();
}

// --- bigtinyv3 security & regression tests ---------------------------------

#[test]
fn windows_rooted_backslash_drive_change_ps_vars_and_tilde_ask() {
    let s = win_scope();
    for cmd in [
        r"del /s /q \Users\x\Documents\*",
        r"del \Users\x\a.txt",
        r#"powershell -NoProfile -Command "Remove-Item -Recurse $env:USERPROFILE\Documents""#,
        r#"powershell -NoProfile -Command "Remove-Item -Recurse ~\Documents""#,
        r"cd /d D: & del /q *",
        r"D: & del /q *",
        r"cd %USERPROFILE% & del *",
        r"cd & del *",
        r"robocopy . . /log:C:\Users\me\Desktop\out.txt",
        r"del a.txt=C:\Users\me\secret.txt",
        r"copy a.txt+C:\Users\me\.ssh\id_rsa out.txt",
        r#"cmd /c "C:\chats\c1\a.txt & type C:\Users\me\.ssh\id_rsa""#,
        r"del C:\chats\c1\a.txt,C:\Users\me\file.txt",
        r"del .^.\.^.\secret.txt",
        r"curl file:///C:/Users/me/.ssh/id_rsa",
    ] {
        let j = judge(cmd, WCWD, &s, W, false);
        assert!(j.needs_person(), "{cmd:?} should ask, got {j:?}");
    }
    // Python slices/colons inside a quoted script must not false-positive as drives.
    assert!(!judge(r#"python -c "if x: print(s[1:2])""#, WCWD, &s, W, false).needs_person());
}

#[test]
fn cmd_delimiters_findstr_switches_and_where_vars_are_caught() {
    let s = win_scope();
    let mut anywhere = win_scope();
    anywhere.read_anywhere = true;
    for cmd in [
        r"type a.txt,C:\Users\me\.ssh\id_rsa",
        r"dir /b a.txt;C:\Users\me\.ssh\id_rsa",
        r"findstr /f:list.txt foo",
        r#"findstr "/f:list.txt" foo"#,
        r"findstr -f:list.txt foo",
        r#"findstr /d:"C:\Users\me\.ssh" foo *"#,
        r"findstr -d:C:\Users\me\.ssh foo *",
        r#"where "/r" C:\Users\me\.ssh *"#,
        r"where $USERPROFILE:*",
    ] {
        let j = judge(cmd, WCWD, &anywhere, W, false);
        assert!(j.needs_person(), "{cmd:?} should ask, got {j:?}");
    }
    // Quoted multi-word findstr pattern with comma/equals stays a read.
    assert_eq!(as_read(r#"findstr "a=1, b" notes.txt"#, W, false).unwrap().paths, vec!["notes.txt"]);
    // Second /c:"..." stays a pattern, not a ReadOutside path.
    assert_eq!(
        as_read(r#"findstr /c:"a b" /c:"c d" notes.txt"#, W, false).unwrap().paths,
        vec!["notes.txt"]
    );
    // Single-quoted Windows Git reader path is parsed properly.
    assert!(judge(r"cat 'a b' 'C:/Users/me/.ssh/id_rsa'", WCWD, &anywhere, W, false).needs_person());
    // MSYS2 POSIX drive path & trailing dot & ADS.
    assert!(judge("cat /c/Users/me/.ssh/id_rsa", WCWD, &anywhere, W, false).needs_person());
    assert!(judge(r"type C:\Users\me\.ssh.\id_rsa", WCWD, &anywhere, W, false).needs_person());
    assert!(judge(r"type C:\Users\me\.ssh\id_rsa::$DATA", WCWD, &anywhere, W, false).needs_person());
    // `[s]sh` glob on Windows.
    assert!(judge("cat C:/Users/me/.[s]sh/id_rsa", WCWD, &anywhere, W, false).needs_person());
    // Recursive read over user home reaches protected `.ssh`.
    assert!(judge(r"dir /s C:\Users\me", WCWD, &anywhere, W, false).needs_person());
    // Normal read inside chat still works.
    assert!(!judge("type notes.txt", WCWD, &s, W, false).needs_person());
}

#[test]
fn unix_brace_wildcard_cd_options_and_single_quoted_regexes() {
    let mut u = unix_scope();
    u.read_anywhere = true;
    for cmd in [
        "cat /home/me/chats/c1/*/../../etc/passwd",
        "cat /home/me/*/.ssh/id_rsa",
        "cat /home/me/chats/c1/{a,../../etc/passwd}",
        "cd; rm -rf Documents",
        "cd -; rm -rf *",
        "cd $HOME; rm -rf *",
        "rm '.'./secret",
        "grep -iefoo /home/me/.ssh/id_rsa",
        "grep -if /home/me/.ssh/id_rsa a.txt",
        "grep --color foo /home/me/.ssh/id_rsa",
        "rg --files /home/me/.ssh",
        "find -P /home/me/.ssh",
        "ls -R /home/me",
        "curl file:///home/me/.ssh/id_rsa",
    ] {
        let j = judge(cmd, UCWD, &u, U, false);
        assert!(j.needs_person(), "{cmd:?} should ask, got {j:?}");
    }
    for cmd in [
        "tree -ao out.txt",
        "tree -oout.txt",
        "file -bC",
        "file -bf list.txt",
        "file -L link",
        "stat -L link",
        "du -H link",
        "ls -H link",
    ] {
        assert!(as_read(cmd, U, false).is_err(), "{cmd:?} should not pass as read");
    }
    // Single-quoted regex metacharacters on Unix pass as reads.
    assert_eq!(read("rg 'foo|bar' src", U).paths, vec!["src"]);
    assert_eq!(read("grep -E '^(a|b)$' a.txt", U).paths, vec!["a.txt"]);
    assert_eq!(read("rg 'a{2,4}' src", U).paths, vec!["src"]);
    // `--after-context` and `--before-context` on `rg`.
    assert_eq!(read("rg --after-context 3 /api/v1 src", U).paths, vec!["src"]);
    // `within("/", ...)` works on Unix.
    assert!(within("/", "/etc/passwd", U));
}

// --- effect ----------------------------------------------------------------

#[test]
fn a_command_s_effect_is_the_most_any_part_of_it_can_do() {
    use Effect::*;
    for (cmd, os, want) in [
        ("dir /b", W, Read),
        ("dir | findstr foo", W, Read),
        ("cd sub && dir", W, Read),
        ("type a.txt 2>nul", W, Read),
        ("dir 2>&1", W, Read),
        ("ls | grep foo 2>/dev/null", U, Read),
        ("mkdir out", W, Write),
        ("MD out && copy a.txt out", W, Write),
        ("dir /b > list.txt", W, Write),
        ("echo hi>>notes.txt", W, Write),
        ("(echo a & echo b) > f.txt", W, Write),
        ("cp a b; touch c", U, Write),
        ("echo 'a; b' > f", U, Write),
        ("python script.py", W, Execute),
        ("del a.txt", W, Execute),
        ("move a b", W, Execute),
        ("ren a b", W, Execute),
        ("rm a", U, Execute),
        ("mv a b", U, Execute),
        ("powershell -Command \"Get-ChildItem\"", W, Execute),
        ("curl -o x https://example.com", U, Execute),
        ("robocopy a b /MIR", W, Execute),
        ("", W, Execute),
    ] {
        assert_eq!(effect(cmd, os, false), want, "{cmd:?}");
    }
}

#[test]
fn nothing_can_be_hidden_behind_a_plain_write() {
    for (cmd, os) in [
        // `'` is no quote to cmd.
        ("echo ' & del x '", W),
        // cmd /c may strip the outer quotes.
        ("\"echo\" \"a & del x\"", W),
        ("echo a^\n& del x", W),
        ("mkdir a\ndel b", W),
        ("dir > x & python y.py", W),
        ("mkdir x 2>&1 & del y", W),
        ("copy a b > nul&del y", W),
        (".\\mkdir.bat a", W),
        ("%COMSPEC% /c del x", W),
        // An escaped quote does not open one.
        ("echo \\\" ; rm x \\\"", U),
        ("echo $(rm x)", U),
        ("echo `rm x`", U),
        ("echo x > >(sh)", U),
        ("find . > x -delete", U),
        ("find . -exec rm {} +", U),
        ("FOO=1 rm x", U),
        ("{ rm x; }", U),
        ("mkdir a && ./run.sh", U),
        ("cat x | sh", U),
    ] {
        assert_eq!(effect(cmd, os, false), Effect::Execute, "{cmd:?}");
    }
}
