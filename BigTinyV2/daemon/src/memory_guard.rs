//! A ceiling on the daemon's own memory, and a log of how it grows.
//!
//! On 2026-11-18 a daemon committed ~53 GB on a 16 GB machine and starved the
//! whole system before it was killed, and nothing in its log said why. Two
//! defences, both Windows-only (the Android host lives inside the app process,
//! whose memory the OS already polices):
//!
//! - [`install_ceiling`] puts the daemon in a job object with a per-process
//!   commit limit. Past it allocations fail, and Rust aborts with "memory
//!   allocation of N bytes failed" in `daemon.log`. Losing the engine — which
//!   clients already know how to respawn — is far better than losing the
//!   machine.
//! - [`spawn_watchdog`] logs a warning each time private memory crosses a new
//!   step, so the log shows when growth began and how fast it ran.
//!
//! `BIGTINYV2_MEMORY_LIMIT_MB` overrides the ceiling; `0` turns it off.

// Compiled everywhere so its tests run everywhere, used only on Windows.
#![cfg_attr(not(windows), allow(dead_code))]

/// Default ceiling as a share of physical RAM.
const DEFAULT_SHARE_OF_RAM: f64 = 0.5;
/// Never cap below this, whatever the machine.
const MIN_CEILING_BYTES: u64 = 4 << 30;
/// Room for the engine with its summarizer loaded, which peaks at about 8 GiB
/// of commit (little of it resident). Half the RAM of a 16 GB machine is less
/// than that, so there the ceiling is this instead, as long as it stays within
/// [`MAX_SHARE_OF_RAM`].
const WORKING_CEILING_BYTES: u64 = 10 << 30;
/// The most of physical RAM the default ceiling may reach.
const MAX_SHARE_OF_RAM: f64 = 0.75;
/// Commit left free, system-wide and under the ceiling, after a model load.
const LOAD_MARGIN_BYTES: u64 = 512 << 20;
/// Physical memory that must be free for a load: the model's working set is
/// about 1.3 GiB, and below this the machine is already short.
const MIN_FREE_RAM_BYTES: u64 = 2 << 30;
/// First private-memory level the watchdog reports; each later report is at
/// twice the previous one.
const FIRST_REPORT_BYTES: u64 = 2 << 30;
const SAMPLE_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

/// The ceiling to apply, or `None` when it is turned off.
fn ceiling_bytes(env: Option<&str>, physical: u64) -> Option<u64> {
    if let Some(v) = env {
        if let Ok(mb) = v.trim().parse::<u64>() {
            return (mb > 0).then_some(mb << 20);
        }
        // An unparseable value falls back to the default rather than
        // disabling the guard: failing open on a safety limit is how the
        // machine gets eaten.
    }
    let share = |of: f64| (physical as f64 * of) as u64;
    Some(
        share(DEFAULT_SHARE_OF_RAM)
            .max(WORKING_CEILING_BYTES.min(share(MAX_SHARE_OF_RAM)))
            .max(MIN_CEILING_BYTES),
    )
}

/// What the machine and this process have left.
#[derive(Debug, Clone, Copy)]
struct Room {
    private: u64,
    ceiling: Option<u64>,
    free_commit: u64,
    free_ram: u64,
}

/// Whether `need` more bytes of commit fit, with a margin.
fn fits(need: u64, room: Room) -> Result<(), String> {
    let need = need + LOAD_MARGIN_BYTES;
    if let Some(ceiling) = room.ceiling {
        let left = ceiling.saturating_sub(room.private);
        if left < need {
            return Err(format!(
                "not enough memory: the load needs {:.1} GiB and the engine's ceiling leaves {:.1} GiB",
                gib(need),
                gib(left)
            ));
        }
    }
    if room.free_commit < need {
        return Err(format!(
            "not enough memory: the load needs {:.1} GiB and the system has {:.1} GiB of commit left",
            gib(need),
            gib(room.free_commit)
        ));
    }
    if room.free_ram < MIN_FREE_RAM_BYTES {
        return Err(format!(
            "not enough memory: only {:.1} GiB of RAM is free",
            gib(room.free_ram)
        ));
    }
    Ok(())
}

/// Whether a model whose load adds `need` bytes of commit can be loaded now.
/// Past the ceiling an allocation fails and takes the engine down with it, and
/// on a machine that is out of memory the load freezes everything else, so the
/// caller goes without the model instead. `Ok` where the OS does not say.
pub fn room_for(need: u64) -> Result<(), String> {
    #[cfg(windows)]
    {
        let (Some(private), Some((free_ram, free_commit))) =
            (sys::private_bytes(), sys::free_memory())
        else {
            return Ok(());
        };
        let ceiling = match APPLIED_CEILING.load(std::sync::atomic::Ordering::Relaxed) {
            0 => None,
            c => Some(c),
        };
        fits(need, Room { private, ceiling, free_commit, free_ram })
    }
    #[cfg(not(windows))]
    {
        let _ = need;
        Ok(())
    }
}

/// [`room_for`] a process of its own: the engine's memory and ceiling do not
/// come into it, only what the computer has left.
pub fn system_room_for(need: u64) -> Result<(), String> {
    #[cfg(windows)]
    {
        let Some((free_ram, free_commit)) = sys::free_memory() else {
            return Ok(());
        };
        fits(need, Room { private: 0, ceiling: None, free_commit, free_ram })
    }
    #[cfg(not(windows))]
    {
        let _ = need;
        Ok(())
    }
}

/// A job holding one child process. Closing it, which the OS also does when
/// the engine dies, ends the child.
#[cfg(windows)]
pub struct ChildJob(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: a job handle may be used and closed from any thread.
#[cfg(windows)]
unsafe impl Send for ChildJob {}
#[cfg(windows)]
unsafe impl Sync for ChildJob {}

#[cfg(windows)]
impl Drop for ChildJob {
    fn drop(&mut self) {
        // SAFETY: the handle is ours and closed once.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Tie `child` to the engine's life and hold its commit under `ceiling`.
#[cfg(windows)]
pub fn contain_child(child: &tokio::process::Child, ceiling: u64) -> Result<ChildJob, String> {
    let handle = child.raw_handle().ok_or("the process has already ended")?;
    sys::contain(handle, ceiling).map(ChildJob)
}

/// The ceiling in force, or 0.
#[cfg(windows)]
static APPLIED_CEILING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The next level the watchdog should report at, given the current usage
/// and the last level it reported.
fn next_report_level(private: u64, last: u64) -> Option<u64> {
    let mut level = last.max(FIRST_REPORT_BYTES / 2) * 2;
    if private < level {
        return None;
    }
    while private >= level * 2 {
        level *= 2;
    }
    Some(level)
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1u32 << 30)
}

#[cfg(windows)]
mod sys {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    pub fn physical_memory() -> Option<u64> {
        // SAFETY: a zeroed MEMORYSTATUSEX with `dwLength` set is the
        // documented input; the call only writes into it.
        unsafe {
            let mut status: MEMORYSTATUSEX = std::mem::zeroed();
            status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            (GlobalMemoryStatusEx(&mut status) != 0).then_some(status.ullTotalPhys)
        }
    }

    /// Free physical memory, and the commit this process could still get.
    pub fn free_memory() -> Option<(u64, u64)> {
        // SAFETY: as `physical_memory`.
        unsafe {
            let mut status: MEMORYSTATUSEX = std::mem::zeroed();
            status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            (GlobalMemoryStatusEx(&mut status) != 0)
                .then_some((status.ullAvailPhys, status.ullAvailPageFile))
        }
    }

    pub fn private_bytes() -> Option<u64> {
        // SAFETY: the _EX struct starts with the base struct's fields, and
        // `cb` tells the call which one it was given.
        unsafe {
            let mut counters: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
            counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            let ok = K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
                counters.cb,
            );
            (ok != 0).then_some(counters.PrivateUsage as u64)
        }
    }

    /// Put `process` in a fresh job with a per-process commit limit that ends
    /// it when the returned handle is closed.
    pub fn contain(process: HANDLE, bytes: u64) -> Result<HANDLE, String> {
        create_job(
            process,
            JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            bytes,
        )
    }

    /// Put this process in a fresh job with a per-process commit limit.
    ///
    /// The job handle is deliberately leaked: closing it would not lift the
    /// limit, but keeping it open for the process's life is the documented
    /// way to hold a job. No kill-on-close flag is set, so the MCP servers the
    /// daemon starts (which inherit the job, and get the same per-process
    /// limit) are never taken down with it.
    pub fn limit_process_memory(bytes: u64) -> Result<(), String> {
        // SAFETY: the pseudo-handle of this process needs no closing.
        let me = unsafe { GetCurrentProcess() };
        create_job(me, JOB_OBJECT_LIMIT_PROCESS_MEMORY, bytes).map(|_leaked| ())
    }

    fn create_job(process: HANDLE, flags: u32, bytes: u64) -> Result<HANDLE, String> {
        let failed = |call: &str| format!("{call}: {}", std::io::Error::last_os_error());
        // SAFETY: plain Win32 calls on handles we own; the info struct is
        // fully initialised before it is passed.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(failed("CreateJobObjectW"));
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = flags;
            info.ProcessMemoryLimit = bytes as usize;
            let set = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            let error = if set == 0 {
                failed("SetInformationJobObject")
            } else if AssignProcessToJobObject(job, process) == 0 {
                failed("AssignProcessToJobObject")
            } else {
                return Ok(job);
            };
            CloseHandle(job);
            Err(error)
        }
    }
}

/// Cap this process's committed memory. Call once, early, after logging is
/// set up. Never fails the daemon: a ceiling that cannot be applied is
/// logged and the daemon runs without one.
#[cfg(windows)]
pub fn install_ceiling() {
    let env = std::env::var("BIGTINYV2_MEMORY_LIMIT_MB").ok();
    let Some(physical) = sys::physical_memory() else {
        tracing::warn!("memory ceiling not applied: physical memory size unknown");
        return;
    };
    let Some(limit) = ceiling_bytes(env.as_deref(), physical) else {
        tracing::warn!("memory ceiling off (BIGTINYV2_MEMORY_LIMIT_MB=0)");
        return;
    };
    match sys::limit_process_memory(limit) {
        Ok(()) => {
            APPLIED_CEILING.store(limit, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(
                "memory ceiling {:.1} GiB (of {:.1} GiB physical)",
                gib(limit),
                gib(physical)
            );
        }
        Err(e) => tracing::warn!("memory ceiling not applied: {e}"),
    }
}

#[cfg(not(windows))]
pub fn install_ceiling() {}

/// This process's private (committed) memory, where the OS reports it.
pub fn private_bytes() -> Option<u64> {
    #[cfg(windows)]
    {
        sys::private_bytes()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

type StatsFuture = std::pin::Pin<Box<dyn std::future::Future<Output = serde_json::Value> + Send>>;
pub type StatsSource = std::sync::Arc<dyn Fn() -> StatsFuture + Send + Sync>;

/// Replaceable rather than set-once: an embedding host can run the engine
/// more than once in one process.
static STATS_SOURCE: std::sync::RwLock<Option<StatsSource>> = std::sync::RwLock::new(None);

/// Register what the watchdog logs alongside a memory warning: the daemon's
/// growth counters, so the log says *what* grew, not only that something did.
/// Set once the server state exists; until then warnings carry memory alone.
pub fn set_stats_source(source: StatsSource) {
    if let Ok(mut slot) = STATS_SOURCE.write() {
        *slot = Some(source);
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn stats_source() -> Option<StatsSource> {
    STATS_SOURCE.read().ok().and_then(|s| s.clone())
}

/// Log each time private memory reaches a new doubling step (2, 4, 8 GiB …),
/// with a snapshot of the growth counters.
#[cfg(windows)]
pub fn spawn_watchdog() {
    tokio::spawn(async move {
        let mut reported = 0u64;
        let mut tick = tokio::time::interval(SAMPLE_EVERY);
        loop {
            tick.tick().await;
            let Some(private) = sys::private_bytes() else {
                continue;
            };
            if let Some(level) = next_report_level(private, reported) {
                reported = level;
                let stats = match stats_source() {
                    Some(source) => source().await.to_string(),
                    None => "{}".to_string(),
                };
                tracing::warn!(
                    "daemon private memory is {:.1} GiB (passed {:.0} GiB); stats: {stats}",
                    gib(private),
                    gib(level)
                );
            }
        }
    });
}

#[cfg(not(windows))]
pub fn spawn_watchdog() {}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn the_default_ceiling_is_half_of_ram_with_room_for_the_summarizer() {
        assert_eq!(ceiling_bytes(None, 32 * GIB), Some(16 * GIB));
        // Half would be under the summarizer's peak.
        assert_eq!(ceiling_bytes(None, 16 * GIB), Some(10 * GIB));
        // Never most of a small machine, nor below the floor.
        assert_eq!(ceiling_bytes(None, 8 * GIB), Some(6 * GIB));
        assert_eq!(ceiling_bytes(None, 4 * GIB), Some(MIN_CEILING_BYTES));
    }

    #[test]
    fn a_load_needs_room_under_the_ceiling_and_in_the_system() {
        let need = 7 * GIB;
        let ok = Room {
            private: GIB,
            ceiling: Some(10 * GIB),
            free_commit: 20 * GIB,
            free_ram: 8 * GIB,
        };
        assert!(fits(need, ok).is_ok());
        assert!(fits(need, Room { ceiling: None, ..ok }).is_ok());
        let e = fits(need, Room { ceiling: Some(8 * GIB), ..ok }).unwrap_err();
        assert!(e.contains("ceiling"), "{e}");
        let e = fits(need, Room { free_commit: 7 * GIB, ..ok }).unwrap_err();
        assert!(e.contains("commit"), "{e}");
        let e = fits(need, Room { free_ram: GIB, ..ok }).unwrap_err();
        assert!(e.contains("RAM"), "{e}");
    }

    #[test]
    fn the_env_override_sets_or_disables_the_ceiling() {
        assert_eq!(ceiling_bytes(Some("2048"), 16 * GIB), Some(2 * GIB));
        assert_eq!(ceiling_bytes(Some("0"), 16 * GIB), None);
        // Garbage keeps the guard on.
        assert_eq!(ceiling_bytes(Some("lots"), 16 * GIB), Some(10 * GIB));
    }

    #[test]
    fn the_watchdog_reports_each_doubling_once() {
        assert_eq!(next_report_level(GIB, 0), None);
        assert_eq!(next_report_level(2 * GIB, 0), Some(2 * GIB));
        assert_eq!(next_report_level(3 * GIB, 2 * GIB), None);
        assert_eq!(next_report_level(5 * GIB, 2 * GIB), Some(4 * GIB));
        // A jump straight past several steps reports the highest one passed.
        assert_eq!(next_report_level(40 * GIB, 2 * GIB), Some(32 * GIB));
    }
}
