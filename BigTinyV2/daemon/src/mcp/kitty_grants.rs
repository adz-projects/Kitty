//! The filesystem grant set handed to Kitty's bundled stdio tool servers.
//!
//! `kitty-tools` and `kitty-wasm` enforce a path boundary of their own, as
//! defense-in-depth behind this daemon's per-session `check_containment`. That
//! boundary used to be a single "home" directory resolved from
//! `KITTY_PLUGIN_HOME` — which is also where those servers keep their
//! scratchpad and document cache. Once `mcp::manager::scoped_env` began handing
//! each app its own `apps/<id>/plugin-home` so two apps could not share a
//! scratchpad, that per-app storage folder silently became the only tree the
//! file tools would read.
//!
//! The result was a model that could not open a file the user had just handed
//! it: the system prompt named the session's chat directory,
//! `allowed_dirs_for_session` allowed it, and every reader answered
//! `PATH_OUTSIDE_HOME` because it was not under the app's storage root.
//!
//! This module separates the two concerns. `KITTY_PLUGIN_HOME` keeps its
//! narrow, per-app meaning and governs storage only. Authorization travels
//! separately, split by how often it changes:
//!
//! * **Static** ([`static_allowed_dirs`]) — the user's home directory, the OS
//!   temp directory and the daemon's data root. Fixed for the life of the child
//!   process, so it rides in the environment at spawn.
//! * **Volatile** ([`publish`]) — the files the user attached to a turn and the
//!   working folders they chose. These are per-session and accumulate mid-run,
//!   and a stdio server is one long-lived process shared by every session whose
//!   environment is fixed at spawn, so they cannot ride there. The daemon
//!   writes them to a small JSON file the child re-reads when it changes.
//!
//! Both halves only ever *widen* the child's own second gate. This daemon has
//! already run the authoritative per-session check by the time a tool executes,
//! so a stale or missing grants file costs a spurious rejection, never an
//! unauthorized read.

use std::path::{Path, PathBuf};

/// Environment variable carrying [`static_allowed_dirs`]. Mirrors
/// `plugins/kitty-doc/src/paths.rs::ALLOWED_DIRS_ENV`.
pub const ALLOWED_DIRS_ENV: &str = "KITTY_ALLOWED_DIRS";

/// Environment variable naming the file [`publish`] writes. Mirrors
/// `plugins/kitty-doc/src/paths.rs::ALLOWED_DIRS_FILE_ENV`.
pub const ALLOWED_DIRS_FILE_ENV: &str = "KITTY_ALLOWED_DIRS_FILE";

/// The directories every session may reach, joined with the platform's `PATH`
/// separator so the child can parse them with `std::env::split_paths` — a plain
/// split on `:` would cut a Windows path at its drive letter.
pub fn static_allowed_dirs(data_dir: &Path) -> String {
    let mut dirs: Vec<PathBuf> = Vec::new();
    // (1) The home directory. The user's own files are the entire point of the
    //     file tools; anything narrower leaves them unable to read what the
    //     user pointed them at.
    dirs.push(crate::env_contract::dirs_home());
    // (2) Cache and temp. Tool scratch space, scraped pages and the
    //     extract-once document cache live here, and a tool that cannot read
    //     back its own cache re-does the extraction on every call.
    dirs.push(std::env::temp_dir());
    if !data_dir.as_os_str().is_empty() {
        dirs.push(data_dir.to_path_buf());
    }
    join_absolute(dirs)
}

/// Join `dirs` for [`ALLOWED_DIRS_ENV`], dropping any that are not absolute.
///
/// A relative entry is never a real grant and is dangerous as one: the child
/// canonicalizes each root against its own working directory, so `"."` (what
/// `dirs_home` falls back to when no home is set, as in an Android app
/// process) would become `/` there and admit the entire filesystem.
fn join_absolute(mut dirs: Vec<PathBuf>) -> String {
    dirs.retain(|d| d.is_absolute());
    dirs.sort();
    dirs.dedup();
    std::env::join_paths(dirs)
        .map(|s| s.to_string_lossy().into_owned())
        // `join_paths` fails only when a path contains the separator itself,
        // which a real directory cannot on either platform. An empty value
        // leaves the child with its own home as the sole root — its prior
        // behaviour, and still fail-closed.
        .unwrap_or_default()
}

/// Where an app's grants file lives — one per app, alongside its plugin home.
pub fn grants_file(data_dir: &Path, app_id: &str) -> PathBuf {
    data_dir.join("apps").join(app_id).join("allowed-dirs.json")
}

/// One app's live grants: each session's folders, and what was last written
/// to its file (the JSON and the file's length and mtime right after).
#[derive(Default)]
struct AppGrants {
    sessions: std::collections::HashMap<String, Vec<String>>,
    written: Option<(String, u64, Option<std::time::SystemTime>)>,
}

/// In-process map of live directory grants, keyed by `(data_dir, app_id)`.
/// Protected by a mutex so concurrent sessions never race on read-modify-write
/// and revoked/shrunk session grants are removed immediately instead of
/// growing monotonically on disk forever.
fn live_grants() -> &'static std::sync::Mutex<std::collections::HashMap<(PathBuf, String), AppGrants>>
{
    static GRANTS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<(PathBuf, String), AppGrants>>,
    > = std::sync::OnceLock::new();
    GRANTS.get_or_init(Default::default)
}

fn file_stamp(path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    let md = std::fs::metadata(path).ok()?;
    Some((md.len(), md.modified().ok()))
}

/// Write the volatile grants for `app_id`, replacing `session_id`'s entry with
/// `dirs` and publishing the exact union of all active sessions for that app.
///
/// Best-effort and idempotent: an unchanged set is not rewritten, so a
/// long-running turn does not churn the file the child stats on every call.
/// The common case, every turn start with nothing changed, costs one `stat`:
/// the file is read only when this process has not written it yet.
pub fn publish_session(data_dir: &Path, app_id: &str, session_id: &str, dirs: &[String]) {
    if data_dir.as_os_str().is_empty() || app_id.is_empty() {
        return;
    }
    let clean: Vec<String> = dirs
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect();
    let Ok(mut all) = live_grants().lock() else {
        return;
    };
    let app = all
        .entry((data_dir.to_path_buf(), app_id.to_string()))
        .or_default();
    if clean.is_empty() {
        app.sessions.remove(session_id);
    } else {
        app.sessions.insert(session_id.to_string(), clean);
    }
    let mut merged: Vec<String> = app.sessions.values().flatten().cloned().collect();
    merged.sort_unstable();
    merged.dedup();

    let Ok(json) = serde_json::to_string(&merged) else {
        return;
    };
    let path = grants_file(data_dir, app_id);
    // Skip a no-op write: `kitty-tools` caches on (mtime, len), so rewriting
    // identical content would drop its cache on every turn for nothing.
    let stamp = file_stamp(&path);
    let unchanged = match &app.written {
        Some((last, len, mtime)) => {
            *last == json && stamp.as_ref() == Some(&(*len, *mtime))
        }
        None => std::fs::read_to_string(&path).ok().as_deref() == Some(json.as_str()),
    };
    if unchanged {
        if app.written.is_none() {
            if let Some((len, mtime)) = stamp {
                app.written = Some((json, len, mtime));
            }
        }
        return;
    }
    // Still under the lock: a write happens only when the set changed, which
    // is rare, and holding it keeps two writers from landing out of order.
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if write_atomic(&path, &json).is_ok() {
        app.written = file_stamp(&path).map(|(len, mtime)| (json, len, mtime));
    } else {
        app.written = None;
    }
}

/// Paths the tool servers may reach while one call runs. Dropping it takes
/// them back, however the call ends.
pub struct Admitted {
    data_dir: PathBuf,
    app_id: String,
    slot: String,
}

impl Drop for Admitted {
    fn drop(&mut self) {
        publish_session(&self.data_dir, &self.app_id, &self.slot, &[]);
    }
}

/// Let the tool servers reach `paths` for one call the engine has just allowed
/// outside the session's folders (`agent::access`), without which they would
/// refuse a file on another drive that the user agreed to. `call` names it
/// among the app's. `None` when no path is one to grant.
///
/// Exactly the paths named: one that does not exist yet is granted as itself,
/// not as the folder it would be in, which can be a whole drive.
pub fn admit(data_dir: &Path, app_id: &str, call: &str, paths: &[String]) -> Option<Admitted> {
    if data_dir.as_os_str().is_empty() || app_id.is_empty() {
        return None;
    }
    let real: Vec<String> = paths
        .iter()
        .filter(|p| Path::new(p).is_absolute())
        .map(|p| crate::agent::sandbox::real_path(p))
        .collect();
    if real.is_empty() {
        return None;
    }
    let admitted = Admitted {
        data_dir: data_dir.to_path_buf(),
        app_id: app_id.to_string(),
        slot: format!("{call}+outside"),
    };
    publish_session(data_dir, app_id, &admitted.slot, &real);
    Some(admitted)
}

/// Legacy single-slot wrapper (tests / callers without a session id).
pub fn publish(data_dir: &Path, app_id: &str, dirs: &[String]) {
    publish_session(data_dir, app_id, "", dirs);
}

/// Replace `path`'s contents in one step.
///
/// A plain `fs::write` truncates and then writes, so there is a window in
/// which the file on disk is short or empty. That window matters here because
/// of how the other side reads: `kitty-tools` caches this file's parse against
/// a `(mtime, len)` stamp, stat-ing first and reading second
/// (`plugins/kitty-doc/src/paths.rs`). A read landing inside the window gets
/// truncated JSON, which parses to no grants at all — and the empty result is
/// then cached against the completed write's stamp, so it persists until the
/// file next changes. The daemon's own per-session `check_containment` is the
/// authoritative gate, so this fails safe rather than open; what the user sees
/// is a model that cannot open a file they just attached.
///
/// The window is small and the write is frequent — this file is rewritten
/// whenever a session's grants change, and several sessions do that
/// concurrently — so "small" is not the same as "won't happen".
///
/// Temp-then-rename closes it: a reader sees either the whole old file or the
/// whole new one. The temp name carries a per-call sequence number as well as
/// the pid, because the racing writers here are tasks inside one daemon rather
/// than separate processes, and a shared temp name would merely move the torn
/// write one level down.
fn write_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    // Same directory as the target: a cross-filesystem rename is not atomic,
    // and on Windows fails outright.
    let tmp = path.with_extension(format!(
        "tmp{}-{}",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No home resolves to `"."`; it must not become a root the child would
    /// resolve to its working directory.
    #[test]
    fn relative_entries_are_never_granted() {
        let temp = std::env::temp_dir();
        let joined = join_absolute(vec![PathBuf::from("."), PathBuf::new(), temp.clone()]);
        let roots: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(roots, vec![temp]);
    }

    #[test]
    fn the_static_set_carries_home_and_temp() {
        let joined = static_allowed_dirs(Path::new(""));
        let roots: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert!(roots.contains(&crate::env_contract::dirs_home()));
        assert!(roots.contains(&std::env::temp_dir()));
    }

    /// The regression this module exists to prevent: a chat directory under the
    /// user's home must fall inside the static set, because that is the path
    /// the system prompt tells the model its attached files live in.
    #[test]
    fn a_chat_directory_under_home_is_covered() {
        let joined = static_allowed_dirs(Path::new(""));
        let roots: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        let chat = crate::env_contract::dirs_home()
            .join("Documents")
            .join("Kitty")
            .join("chats")
            .join("20260908_104607-686d64");
        assert!(
            roots.iter().any(|r| chat.starts_with(r)),
            "no static root contains {chat:?}"
        );
    }

    /// Several sessions publish their grants at once while a reader (standing
    /// in for `kitty-tools`) parses the file. Every read must see a complete
    /// document — `fs::write`'s truncate-then-write window is what this closes.
    #[test]
    fn concurrent_publishes_are_never_observed_half_written() {
        let tmp = std::env::temp_dir().join(format!("kg-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("apps").join("app1")).unwrap();
        let path = grants_file(&tmp, "app1");

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let torn = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        std::thread::scope(|scope| {
            let stop_r = stop.clone();
            let torn_r = torn.clone();
            let path_r = path.clone();
            scope.spawn(move || {
                while !stop_r.load(std::sync::atomic::Ordering::Relaxed) {
                    // A missing file is fine (nothing published yet); a present
                    // one must always be parseable.
                    if let Ok(text) = std::fs::read_to_string(&path_r) {
                        if serde_json::from_str::<Vec<String>>(&text).is_err() {
                            torn_r.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
            });

            let writers: Vec<_> = (0..8)
                .map(|w| {
                    let tmp = tmp.clone();
                    scope.spawn(move || {
                        for i in 0..40 {
                            // Varying length is what makes a torn write visible:
                            // a short write over a long one leaves a tail behind.
                            let dirs: Vec<String> = (0..=(w * 5 + i % 7))
                                .map(|n| format!("/dir/{w}/{n}"))
                                .collect();
                            publish(&tmp, "app1", &dirs);
                        }
                    })
                })
                .collect();

            // Join the writers before stopping the reader, or the reader exits
            // before the race it exists to observe has even started.
            for w in writers {
                w.join().unwrap();
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });

        assert_eq!(
            torn.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "a reader observed a half-written grants file"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A path allowed outside a session's folders is granted beside them, as
    /// itself, until its call is over.
    #[test]
    fn an_admitted_path_is_granted_for_its_call_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let text = |p: &Path| p.to_string_lossy().into_owned();
        let real = |p: &Path| crate::agent::sandbox::real_path(&text(p));
        let granted = || -> Vec<String> {
            let mut all: Vec<String> = serde_json::from_str(
                &std::fs::read_to_string(grants_file(tmp.path(), "app1")).unwrap(),
            )
            .unwrap();
            all.sort();
            all
        };
        let file = other.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        let missing = other.path().join("new").join("b.txt");
        publish_session(tmp.path(), "app1", "s", &["/a".into()]);

        let one = admit(
            tmp.path(),
            "app1",
            "s+1",
            &[text(&file), "relative.txt".into()],
        );
        let two = admit(tmp.path(), "app1", "s+2", &[text(&missing)]);
        let mut want = vec!["/a".to_string(), real(&file), real(&missing)];
        want.sort();
        assert_eq!(granted(), want);
        assert!(!granted().contains(&real(other.path())));

        drop(one);
        let mut want = vec!["/a".to_string(), real(&missing)];
        want.sort();
        assert_eq!(granted(), want, "the other call is still running");
        drop(two);
        assert_eq!(granted(), vec!["/a".to_string()]);
        assert!(admit(tmp.path(), "app1", "s+3", &["relative.txt".into()]).is_none());
    }

    #[test]
    fn publishing_is_idempotent_and_sorted() {
        let tmp = std::env::temp_dir().join(format!("kg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);

        publish(
            &tmp,
            "app1",
            &["/b".into(), "/a".into(), "  ".into(), "/a".into()],
        );
        let path = grants_file(&tmp, "app1");
        let written = std::fs::read_to_string(&path).expect("grants written");
        assert_eq!(written, "[\"/a\",\"/b\"]");

        // A second identical publish must not touch the file — see `publish`.
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        publish(&tmp, "app1", &["/a".into(), "/b".into()]);
        let after = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(before, after);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn an_empty_data_dir_or_app_writes_nothing() {
        publish(Path::new(""), "app1", &["/a".into()]);
        publish(&std::env::temp_dir(), "", &["/a".into()]);
        assert!(!grants_file(Path::new(""), "app1").exists());
    }
}
