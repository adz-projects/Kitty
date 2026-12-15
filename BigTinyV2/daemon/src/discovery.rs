//! The daemon half of discovery: publishing where we are.
//!
//! The client half lives in `bigtiny2-client`; the shared types live in
//! `bigtiny2-protocol`. This module only writes and removes the file.
//!
//! # Ordering matters
//!
//! The handshake is published **after** the listener is bound and migrations
//! have run, and removed on graceful shutdown. A client that finds and
//! validates this file is entitled to assume the daemon can serve a request, so
//! publishing it early would convert a startup race into a confusing connection
//! error — the client would attach successfully and then fail its first call.
//!
//! Removal on shutdown is a courtesy, not a guarantee: a killed daemon leaves a
//! stale file behind, which is exactly why the client validates PID liveness,
//! process name, and instance id rather than trusting the file's existence.

use std::path::{Path, PathBuf};

use bigtiny2_protocol::discovery::Handshake;
use bigtiny2_protocol::API_VERSION;
use rand::Rng;

/// Environment override for the data directory. Must match
/// `bigtiny2_client::paths::DATA_DIR_ENV` — the client sets it when spawning,
/// and the daemon reads it here.
pub const DATA_DIR_ENV: &str = "BIGTINYV2_DATA_DIR";

/// Generate a random hex token: registration tokens and app API keys.
///
/// 32 bytes from the thread RNG, hex-encoded to 64 characters. High enough
/// entropy that `storage::apps::hash_key` can be a plain SHA-256 rather than a
/// password KDF — there is no dictionary to defend against.
pub fn generate_token() -> String {
    let bytes: [u8; 32] = rand::thread_rng().gen();
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Where this daemon's handshake lives, given its data dir.
pub fn handshake_path(data_dir: &Path) -> PathBuf {
    data_dir.join("daemon.json")
}

/// Build the handshake for this launch.
///
/// `instance_id` is regenerated per launch on purpose: it is what lets a client
/// distinguish "the daemon this file describes" from "a different daemon that
/// happens to have been handed the same port after a restart". Without it, a
/// client could attach to a daemon whose registration token and database
/// generation no longer match the file it read.
pub fn build(
    instance_id: String,
    host: &str,
    port: u16,
    data_dir: &Path,
    registration_token: String,
) -> Handshake {
    Handshake {
        api_version: API_VERSION,
        daemon_version: env!("CARGO_PKG_VERSION").to_string(),
        instance_id,
        pid: std::process::id(),
        host: host.to_string(),
        port,
        data_dir: data_dir.to_string_lossy().into_owned(),
        registration_token,
        started_at: now_rfc3339(),
    }
}

/// Write the handshake atomically, readable by its owner only.
///
/// Write-then-rename rather than write-in-place: a client can read this file at
/// any moment, and a torn read would look like corruption. The client tolerates
/// corruption (it treats it as absent), but making that path unreachable is
/// cheaper than relying on it. Owner-only because the registration token in it
/// reclaims any app's key (`private_fs`); on Unix that means a client must run
/// as the daemon's user, or be handed the token by someone who can.
pub async fn publish(data_dir: &Path, handshake: &Handshake) -> std::io::Result<()> {
    let final_path = handshake_path(data_dir);
    let json = serde_json::to_vec_pretty(handshake)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let dir = data_dir.to_path_buf();
    let path = final_path.clone();
    tokio::task::spawn_blocking(move || {
        crate::private_fs::ensure_private_dir(&dir)?;
        crate::private_fs::write_private_atomic(&path, &json)
    })
    .await
    .map_err(std::io::Error::other)??;
    tracing::info!("published handshake at {final_path:?}");
    Ok(())
}

/// Remove the handshake on graceful shutdown, if it is still this engine's.
///
/// Only our own: the file may since describe another engine (one started
/// while this one ran, before the data-folder lock existed, or one that
/// republished it), and deleting that leaves a live engine no client can
/// find. That happened: an idle engine withdrew the handshake of the one
/// still serving, which then ran unreachable by file.
///
/// Failure is logged, not propagated: we are already shutting down, and a
/// leftover file is a recoverable condition the client handles by validating
/// rather than trusting.
pub async fn withdraw(data_dir: &Path, instance_id: &str) {
    let path = handshake_path(data_dir);
    let raw = match tokio::fs::read(&path).await {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!("could not read handshake at {path:?} to withdraw it: {e}");
            return;
        }
    };
    match serde_json::from_slice::<Handshake>(&raw) {
        Ok(h) if h.instance_id == instance_id => match tokio::fs::remove_file(&path).await {
            Ok(()) => tracing::info!("withdrew handshake at {path:?}"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("failed to remove handshake at {path:?}: {e}"),
        },
        Ok(h) => tracing::warn!(
            "left handshake at {path:?} in place: it describes another engine (pid {})",
            h.pid
        ),
        Err(_) => tracing::warn!("left unreadable handshake at {path:?} in place"),
    }
}

/// Where the data folder's engine lock lives.
pub fn lock_path(data_dir: &Path) -> PathBuf {
    data_dir.join("daemon.lock")
}

/// One engine per data folder, held for the engine's life: the OS releases
/// it when the file is closed, which a crash or kill does too, so it never
/// goes stale the way a pid file does.
#[derive(Debug)]
pub struct InstanceLock {
    _file: std::fs::File,
}

/// Take the data folder's engine lock, waiting up to `wait` for another
/// engine to let go of it (a restart starts the new engine while the old one
/// is still exiting). `ErrorKind::WouldBlock` means another engine is running
/// on this folder; two would share its databases, which is how a rebuilt
/// store was left unswapped and a live engine lost its handshake.
pub async fn lock_data_dir(
    data_dir: &Path,
    wait: std::time::Duration,
) -> std::io::Result<InstanceLock> {
    let path = lock_path(data_dir);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)?;
    let started = std::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                if started.elapsed() >= wait {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        format!(
                            "another engine is already running on {} (it holds {})",
                            data_dir.display(),
                            path.display()
                        ),
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
    // For whoever looks: which process holds it.
    {
        use std::io::{Seek, Write};
        let mut f = &file;
        let _ = f.set_len(0);
        let _ = f.seek(std::io::SeekFrom::Start(0));
        let _ = writeln!(f, "{}", std::process::id());
    }
    Ok(InstanceLock { _file: file })
}

/// Keep the handshake published while this engine runs: put it back if it
/// is missing or names another engine. The engine holds the data-folder
/// lock, so any other handshake there is stale. Abort the task before
/// [`withdraw`], or it would put the file back after it.
pub fn keep(
    data_dir: PathBuf,
    handshake: Handshake,
    every: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(every);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let ours = match tokio::fs::read(handshake_path(&data_dir)).await {
                Ok(raw) => serde_json::from_slice::<Handshake>(&raw)
                    .is_ok_and(|h| h.instance_id == handshake.instance_id),
                Err(_) => false,
            };
            if !ours {
                tracing::warn!("handshake was missing or not this engine's; publishing it again");
                if let Err(e) = publish(&data_dir, &handshake).await {
                    tracing::warn!("could not republish the handshake: {e}");
                }
            }
        }
    })
}

/// Seconds-precision RFC 3339, for the handshake's `started_at`.
///
/// Hand-rolled rather than pulling in `chrono`: this is diagnostic metadata
/// nothing parses or branches on, and the crate already avoids a date
/// dependency elsewhere.
fn now_rfc3339() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let days = secs / 86_400;
    let tod = secs % 86_400;
    let (h, m, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);

    // Civil-from-days (Howard Hinnant's algorithm), era-based.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };

    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_long_random_hex() {
        let a = generate_token();
        let b = generate_token();
        assert_eq!(a.len(), 64);
        assert_ne!(a, b, "two tokens must not collide");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn publish_then_read_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let handshake = build(
            "inst-1".into(),
            "127.0.0.1",
            51431,
            dir.path(),
            "tok".into(),
        );
        publish(dir.path(), &handshake).await.unwrap();

        let raw = tokio::fs::read(handshake_path(dir.path())).await.unwrap();
        let back: Handshake = serde_json::from_slice(&raw).unwrap();
        assert_eq!(back.port, 51431);
        assert_eq!(back.instance_id, "inst-1");
        assert_eq!(back.pid, std::process::id());
        assert_eq!(back.api_version, API_VERSION);
    }

    #[tokio::test]
    async fn publish_leaves_no_temp_file_behind() {
        // The rename must complete; a stray .tmp would accumulate every launch.
        let dir = tempfile::tempdir().unwrap();
        let h = build("i".into(), "127.0.0.1", 1, dir.path(), "t".into());
        publish(dir.path(), &h).await.unwrap();

        let mut entries = tokio::fs::read_dir(dir.path()).await.unwrap();
        let mut names = Vec::new();
        while let Some(e) = entries.next_entry().await.unwrap() {
            names.push(e.file_name().to_string_lossy().into_owned());
        }
        assert_eq!(names, vec!["daemon.json".to_string()]);
    }

    #[tokio::test]
    async fn withdraw_is_idempotent() {
        // Shutdown can race, and a missing file is the desired end state
        // anyway — calling twice must not error.
        let dir = tempfile::tempdir().unwrap();
        let h = build("i".into(), "127.0.0.1", 1, dir.path(), "t".into());
        publish(dir.path(), &h).await.unwrap();

        withdraw(dir.path(), "i").await;
        assert!(!handshake_path(dir.path()).exists());
        withdraw(dir.path(), "i").await;
    }

    #[tokio::test]
    async fn withdraw_leaves_another_engines_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let other = build("other".into(), "127.0.0.1", 2, dir.path(), "t".into());
        publish(dir.path(), &other).await.unwrap();

        withdraw(dir.path(), "mine").await;
        let raw = tokio::fs::read(handshake_path(dir.path())).await.unwrap();
        let back: Handshake = serde_json::from_slice(&raw).unwrap();
        assert_eq!(back.instance_id, "other");
    }

    #[tokio::test]
    async fn a_second_engine_cannot_take_the_data_folder() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock_data_dir(dir.path(), std::time::Duration::ZERO)
            .await
            .unwrap();
        let err = lock_data_dir(dir.path(), std::time::Duration::from_millis(300))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        drop(held);
        // Released with the first engine: the next one starts.
        lock_data_dir(dir.path(), std::time::Duration::ZERO)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_restart_waits_for_the_old_engine_to_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock_data_dir(dir.path(), std::time::Duration::ZERO)
            .await
            .unwrap();
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            drop(held);
        });
        lock_data_dir(dir.path(), std::time::Duration::from_secs(5))
            .await
            .unwrap();
        releaser.await.unwrap();
    }

    #[tokio::test]
    async fn the_keeper_puts_back_a_missing_or_foreign_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let h = build("mine".into(), "127.0.0.1", 3, dir.path(), "t".into());
        publish(dir.path(), &h).await.unwrap();
        let keeper = keep(
            dir.path().to_path_buf(),
            h,
            std::time::Duration::from_millis(50),
        );
        let read_id = || async {
            let raw = tokio::fs::read(handshake_path(dir.path())).await.ok()?;
            serde_json::from_slice::<Handshake>(&raw)
                .ok()
                .map(|h| h.instance_id)
        };
        tokio::fs::remove_file(handshake_path(dir.path()))
            .await
            .unwrap();
        let mut back = None;
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            back = read_id().await;
            if back.is_some() {
                break;
            }
        }
        assert_eq!(back.as_deref(), Some("mine"));
        let stale = build("stale".into(), "127.0.0.1", 4, dir.path(), "t".into());
        publish(dir.path(), &stale).await.unwrap();
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            back = read_id().await;
            if back.as_deref() == Some("mine") {
                break;
            }
        }
        keeper.abort();
        assert_eq!(back.as_deref(), Some("mine"));
    }

    #[test]
    fn rfc3339_formatting_is_well_formed_and_current() {
        let s = now_rfc3339();
        assert_eq!(s.len(), 20, "YYYY-MM-DDTHH:MM:SSZ");
        assert!(s.ends_with('Z'));
        let year: i32 = s[..4].parse().unwrap();
        assert!((2024..2100).contains(&year), "implausible year in {s}");
    }
}
