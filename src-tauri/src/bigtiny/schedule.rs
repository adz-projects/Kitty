//! `/schedule`: describe a scheduled task in chat, approve the plan.
//!
//! Kitty marks the chat as a scheduling chat (the engine's
//! `schedule_draft` metadata key, which is what offers the model
//! `propose_schedule`) and hands the model a brief: the date and time now,
//! the folders it may name, and the rules for writing a plan. The model puts
//! one plan to the user through `propose_schedule`, an always-ask tool, so
//! the user approves, revises or rejects it on the schedule card. On
//! approval Kitty validates the plan again from its own copy of the call,
//! creates the task exactly as Settings → Scheduled tasks would
//! (`commands::create_scheduled_task`), records what it saved on the chat
//! for the tool's result, and answers the call.
//!
//! The engine's timer kinds are what Kitty's tasks use: a one-time run, or a
//! fixed interval from the first run. A weekly task is a 7-day interval, so
//! it keeps its clock time only while the UTC offset does not change
//! (`docs/BACKLOG.md`).

use chrono::{DateTime, Local, LocalResult, NaiveDateTime, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::bigtiny::turn_text::InlineDocument;
use crate::config::scheduled_tasks::Schedule;

/// The tool whose call is a scheduled task waiting for the user.
pub const PROPOSE_TOOL: &str = "propose_schedule";

/// The engine's session-metadata key for a scheduling chat
/// (`BigTinyV2/daemon/src/schedule_draft/`).
pub const META_SCHEDULE_DRAFT: &str = "schedule_draft";

/// The label the brief carries in the chat.
pub const BRIEF_LABEL: &str = "Scheduling instructions";

/// Shortest repeat Kitty schedules from a chat: anything tighter is a
/// runaway bill, not a task.
const MIN_INTERVAL_SECS: u64 = 5 * 60;

/// Longest repeat: a year, so a typo in the count can't schedule forever.
const MAX_INTERVAL_SECS: u64 = 366 * 24 * 3600;

#[derive(Debug, Default, Deserialize)]
struct RepeatArgs {
    #[serde(default)]
    every: Option<Value>,
    #[serde(default)]
    unit: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct PlanArgs {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    first_run: Option<String>,
    #[serde(default)]
    repeat: Option<RepeatArgs>,
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    summary: Option<String>,
}

/// A proposed task as the card shows it, checked. `problems` empty: it can be
/// saved as it stands.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanView {
    pub name: String,
    pub instructions: String,
    pub summary: Option<String>,
    /// When it (first) runs, RFC 3339 with the local offset.
    pub first_run: Option<String>,
    /// `None`: it runs once.
    pub interval_secs: Option<u64>,
    /// When it runs, in words.
    pub when: String,
    pub folder: Option<String>,
    pub problems: Vec<String>,
}

fn text(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// A local wall-clock time: `YYYY-MM-DDTHH:MM[:SS]` (a space for the `T`
/// will do), or a full RFC 3339 time, taken as the instant it names.
pub fn parse_local(s: &str) -> Result<DateTime<Local>, String> {
    let s = s.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t.with_timezone(&Local));
    }
    let naive = [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ]
    .iter()
    .find_map(|f| NaiveDateTime::parse_from_str(s, f).ok())
    .ok_or_else(|| format!("\u{201c}{s}\u{201d} is not a date and time (YYYY-MM-DDTHH:MM)"))?;
    match Local.from_local_datetime(&naive) {
        LocalResult::Single(t) => Ok(t),
        // The hour the clocks go back happens twice: the first of them.
        LocalResult::Ambiguous(first, _) => Ok(first),
        LocalResult::None => Err(format!(
            "{} does not exist here: the clocks go forward then",
            naive.format("%H:%M on %-d %b")
        )),
    }
}

/// Seconds in one `unit` (`minutes`, `hours`, `days`, `weeks`; singular too).
fn unit_secs(unit: &str) -> Option<u64> {
    match unit.trim().to_lowercase().trim_end_matches('s') {
        "minute" | "min" => Some(60),
        "hour" => Some(3600),
        "day" => Some(86_400),
        "week" => Some(7 * 86_400),
        _ => None,
    }
}

fn day(t: &DateTime<Local>) -> String {
    t.format("%a %-d %b %Y").to_string()
}

fn clock(t: &DateTime<Local>) -> String {
    t.format("%H:%M").to_string()
}

/// When a task runs, in words.
pub fn describe(first: &DateTime<Local>, interval_secs: Option<u64>) -> String {
    let Some(secs) = interval_secs else {
        return format!("Once, on {} at {}", day(first), clock(first));
    };
    let every = |n: u64, one: &str, many: &str| {
        if n == 1 {
            format!("Every {one}")
        } else {
            format!("Every {n} {many}")
        }
    };
    const WEEK: u64 = 7 * 86_400;
    if secs % WEEK == 0 {
        format!(
            "{} on {} at {}, starting {}",
            every(secs / WEEK, "week", "weeks"),
            first.format("%A"),
            clock(first),
            day(first)
        )
    } else if secs % 86_400 == 0 {
        format!(
            "{} at {}, starting {}",
            every(secs / 86_400, "day", "days"),
            clock(first),
            day(first)
        )
    } else if secs % 3600 == 0 {
        format!(
            "{}, starting {} at {}",
            every(secs / 3600, "hour", "hours"),
            day(first),
            clock(first)
        )
    } else {
        format!(
            "{}, starting {} at {}",
            every(secs / 60, "minute", "minutes"),
            day(first),
            clock(first)
        )
    }
}

/// Read and check a `propose_schedule` call. `folder_exists` says whether a
/// folder is there (a seam for tests).
pub fn plan_view(
    args: &Value,
    now: DateTime<Local>,
    folder_exists: impl Fn(&str) -> bool,
) -> PlanView {
    let a: PlanArgs = serde_json::from_value(args.clone()).unwrap_or_default();
    let mut problems = Vec::new();
    let name = text(a.name).unwrap_or_default();
    if name.is_empty() {
        problems.push("The task has no name.".to_string());
    }
    let instructions = text(a.instructions).unwrap_or_default();
    if instructions.is_empty() {
        problems.push("The task has no instructions.".to_string());
    }

    let interval_secs = match a.repeat {
        None => None,
        Some(r) => {
            let every = r.every.as_ref().and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            });
            match (every, r.unit.as_deref().and_then(unit_secs)) {
                // `every: 0` or an empty repeat object: a model's way of
                // saying "no repeat".
                (Some(0), _) | (None, None) => None,
                (Some(n), Some(unit)) => {
                    let secs = n.saturating_mul(unit);
                    if secs < MIN_INTERVAL_SECS {
                        problems.push("It repeats more often than every 5 minutes.".to_string());
                    } else if secs > MAX_INTERVAL_SECS {
                        problems.push("It repeats less often than once a year.".to_string());
                    }
                    Some(secs)
                }
                _ => {
                    problems.push(
                        "The repeat is not a count of minutes, hours, days or weeks.".to_string(),
                    );
                    None
                }
            }
        }
    };

    let first = match text(a.first_run) {
        None => {
            problems.push("It has no time to run.".to_string());
            None
        }
        Some(s) => match parse_local(&s) {
            Ok(t) if t <= now => {
                problems.push(format!(
                    "Its first run, {} at {}, is in the past.",
                    day(&t),
                    clock(&t)
                ));
                Some(t)
            }
            Ok(t) => Some(t),
            Err(e) => {
                problems.push(format!("Its time: {e}."));
                None
            }
        },
    };

    let folder = text(a.folder).map(|f| f.replace('\\', "/"));
    if let Some(f) = &folder {
        if !std::path::Path::new(f).is_absolute() {
            problems.push(format!(
                "The folder \u{201c}{f}\u{201d} is not a full path."
            ));
        } else if !folder_exists(f) {
            problems.push(format!("The folder \u{201c}{f}\u{201d} does not exist."));
        }
    }

    PlanView {
        name,
        instructions,
        summary: text(a.summary),
        first_run: first.map(|t| t.to_rfc3339()),
        when: first
            .map(|t| describe(&t, interval_secs))
            .unwrap_or_else(|| "Not set".to_string()),
        interval_secs,
        folder,
        problems,
    }
}

fn is_dir(path: &str) -> bool {
    std::path::Path::new(path).is_dir()
}

/// The well-known folders the model may resolve "my downloads" and the like
/// to, as `(label, path)`.
fn known_folders() -> Vec<(&'static str, String)> {
    [
        ("Home", dirs::home_dir()),
        ("Downloads", dirs::download_dir()),
        ("Documents", dirs::document_dir()),
        ("Desktop", dirs::desktop_dir()),
        ("Pictures", dirs::picture_dir()),
        ("Music", dirs::audio_dir()),
        ("Videos", dirs::video_dir()),
    ]
    .into_iter()
    .filter_map(|(label, p)| Some((label, p?.to_string_lossy().replace('\\', "/"))))
    .collect()
}

/// The turn's brief: the role, the date and time, the folders, and the
/// rules for a plan.
pub fn brief(now: DateTime<Local>, folders: &[(&str, String)]) -> InlineDocument {
    let mut s = String::new();
    s.push_str(
        "You are helping the user set up a scheduled task: instructions Kitty runs later on its \
         own, in a fresh chat that has not seen this one, once or on a repeat. Do not carry out \
         the task now, and do not read or change any files for it.\n\n",
    );
    s.push_str(&format!(
        "Now: {}, {} (the user's local time, UTC{}).\n",
        now.format("%A %-d %B %Y"),
        clock(&now),
        now.format("%:z")
    ));
    if !folders.is_empty() {
        s.push_str("Folders on this device:\n");
        for (label, path) in folders {
            s.push_str(&format!("- {label}: {path}\n"));
        }
    }
    s.push_str(
        "\nYour job: turn the user's request into one plan and call propose_schedule with it. \
         The user then approves, revises or rejects it on a card; on approval Kitty saves the \
         task.\n\n\
         Rules:\n\
         - first_run is local time, YYYY-MM-DDTHH:MM, in the future. Work relative dates \
         (\"next Monday\", \"every Friday\") out from the date above: a repeating task's first \
         run is the next time it falls due. Today counts only if that time today is still to \
         come.\n\
         - repeat is a fixed interval from the first run: weekly is {\"every\": 1, \"unit\": \
         \"weeks\"} with first_run on the right weekday, daily {\"every\": 1, \"unit\": \
         \"days\"}. Leave it out for a task that runs once. A calendar rule a fixed interval \
         cannot keep (the first of each month, weekdays only) cannot be scheduled: say so and \
         propose the nearest interval.\n\
         - instructions are all the run gets. Write them for a model that has never seen this \
         chat: imperative, complete, naming the exact folders and files to read and to write, \
         what to produce, its file name and format, and what to leave alone. Keep the user's \
         own requirements (a naming pattern, an ordering, categories) as they gave them, and \
         say how to fill any placeholder (a date as YYYY-MM-DD). The run cannot ask the user \
         anything.\n\
         - Never have a run delete, move or overwrite the user's files unless the user asked \
         for exactly that; a run that sorts or judges files writes its findings to a new file \
         instead. Say in the instructions where that file goes.\n\
         - folder is the folder the task is about, as a full path, when there is one: each run \
         works there and may read and write in it without asking. Take it from the list above \
         or from the user's words. If you cannot tell which folder the user means, ask in one \
         sentence instead of guessing.\n\
         - name is a few words, as a list of tasks shows it; summary one sentence on what it \
         does and when.\n\
         - If the request has no time or no clear task, ask one short question instead of \
         calling propose_schedule.\n\
         - Write nothing before calling propose_schedule but, at most, one sentence. When the \
         user asks for revisions, call it again with the whole revised plan.\n",
    );
    InlineDocument {
        label: BRIEF_LABEL.to_string(),
        content: s,
        pinned: false,
    }
}

/// Make `session_id` a scheduling chat and return the brief that rides with
/// the user's request.
pub async fn prepare(app: &AppHandle, session_id: &str) -> Result<InlineDocument, String> {
    let client = crate::bigtiny::client::ensure_client(app)?;
    // An engine from before /schedule has no `schedule` server to offer the
    // tool from; without it the model would only describe a plan.
    let servers = crate::bigtiny::mcp::list_servers(&client).await?;
    if !servers
        .iter()
        .any(|s| s.name == "schedule" && s.status == "connected")
    {
        return Err("no schedule server".to_string());
    }
    client
        .patch_json(
            &format!("/api/chat/{session_id}/config"),
            &json!({ META_SCHEDULE_DRAFT: { "started_at": Local::now().to_rfc3339() } }),
        )
        .await?;
    let now = Local::now();
    let mut folders = known_folders();
    let cwd = crate::bigtiny::sessions::metadata(&client, session_id)
        .await
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(cwd) = cwd.filter(|c| !c.is_empty() && !crate::commands::is_default_folder(app, c))
    {
        folders.push(("This chat's working folder", cwd.replace('\\', "/")));
    }
    Ok(brief(now, &folders))
}

/// What approving saved.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Saved {
    pub id: String,
    pub name: String,
    pub when: String,
}

/// Save the plan behind `action_id` as a scheduled task, on `provider_id`'s
/// setup (`None`: the default when it runs) and in `folder` when the user
/// changed it on the card, then answer the call.
pub async fn apply(
    app: &AppHandle,
    session_id: &str,
    action_id: &str,
    provider_id: Option<String>,
    folder: Option<String>,
) -> Result<Saved, String> {
    // The plan as the engine paused it, not as the webview passes it back.
    let args = {
        let state = app.state::<crate::state::AppState>();
        let pending = state.pending_approvals.lock().unwrap();
        let p = pending
            .get(action_id)
            .filter(|p| p.session_id == session_id && p.tool_name == PROPOSE_TOOL)
            .ok_or("This plan is no longer waiting for an answer.")?;
        p.tool_args.clone()
    };
    let mut plan = plan_view(&args, Local::now(), is_dir);
    if let Some(f) = text(folder) {
        let f = f.replace('\\', "/");
        if !is_dir(&f) {
            return Err(format!("The folder \u{201c}{f}\u{201d} does not exist."));
        }
        plan.problems.retain(|p| !p.starts_with("The folder"));
        plan.folder = Some(f);
    }
    if let Some(problem) = plan.problems.first() {
        return Err(problem.clone());
    }
    let first = plan
        .first_run
        .as_deref()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Local))
        .ok_or("It has no time to run.")?;
    let schedule = match plan.interval_secs {
        Some(interval_secs) => Schedule::Recurring { interval_secs },
        None => Schedule::OneShot,
    };
    let id = crate::commands::create_scheduled_task(
        app.clone(),
        plan.name.clone(),
        plan.instructions.clone(),
        plan.folder.clone(),
        provider_id.filter(|p| !p.trim().is_empty()),
        schedule,
        first,
    )
    .await?;
    let saved = Saved {
        id,
        name: plan.name,
        when: plan.when,
    };
    // What the tool reports once it runs. Best-effort: without it the tool
    // still says the plan was approved.
    if let Ok(client) = crate::bigtiny::client::ensure_client(app) {
        if let Err(e) = client
            .patch_json(
                &format!("/api/chat/{session_id}/config"),
                &json!({ META_SCHEDULE_DRAFT: { "saved": saved } }),
            )
            .await
        {
            tracing::warn!("schedule: could not record the saved task on {session_id}: {e}");
        }
    }
    crate::lifecycle::app_events::approve(app, session_id, action_id, "allow", None, None).await?;
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, Timelike};

    fn local(s: &str) -> DateTime<Local> {
        parse_local(s).unwrap()
    }

    /// Sunday 29 November 2026, 14:05.
    fn now() -> DateTime<Local> {
        local("2026-11-29T14:05")
    }

    fn view(args: Value) -> PlanView {
        plan_view(&args, now(), |_| true)
    }

    #[test]
    fn a_weekly_plan_reads_as_a_weekday_and_a_time() {
        let v = view(json!({
            "name": "Downloads triage",
            "instructions": "List the files to delete, to check and to keep.",
            "first_run": "2026-12-04T12:00",
            "repeat": {"every": 1, "unit": "weeks"},
            "folder": "C:\\Users\\me\\Downloads",
        }));
        assert!(v.problems.is_empty(), "{:?}", v.problems);
        assert_eq!(v.interval_secs, Some(7 * 86_400));
        assert_eq!(
            v.when,
            "Every week on Friday at 12:00, starting Fri 4 Dec 2026"
        );
        assert_eq!(v.folder.as_deref(), Some("C:/Users/me/Downloads"));
        let first = DateTime::parse_from_rfc3339(v.first_run.as_deref().unwrap()).unwrap();
        assert_eq!((first.hour(), first.minute()), (12, 0));
        assert_eq!(first.weekday(), chrono::Weekday::Fri);
    }

    #[test]
    fn a_one_time_plan_has_no_interval() {
        let v = view(json!({
            "name": "Revise drafts",
            "instructions": "Revise the two newest drafts.",
            "first_run": "2026-11-30 07:00",
        }));
        assert!(v.problems.is_empty(), "{:?}", v.problems);
        assert_eq!(v.interval_secs, None);
        assert_eq!(v.when, "Once, on Mon 30 Nov 2026 at 07:00");
    }

    #[test]
    fn an_empty_or_zero_repeat_means_once() {
        for repeat in [json!({}), json!({"every": 0, "unit": "days"})] {
            let v = view(json!({
                "name": "n", "instructions": "i",
                "first_run": "2026-11-30T07:00", "repeat": repeat,
            }));
            assert_eq!(v.interval_secs, None, "{repeat}");
            assert!(v.problems.is_empty(), "{:?}", v.problems);
        }
    }

    #[test]
    fn intervals_read_in_their_largest_whole_unit() {
        let first = local("2026-11-30T07:00");
        assert_eq!(
            describe(&first, Some(86_400)),
            "Every day at 07:00, starting Mon 30 Nov 2026"
        );
        assert_eq!(
            describe(&first, Some(3 * 86_400)),
            "Every 3 days at 07:00, starting Mon 30 Nov 2026"
        );
        assert_eq!(
            describe(&first, Some(2 * 3600)),
            "Every 2 hours, starting Mon 30 Nov 2026 at 07:00"
        );
        assert_eq!(
            describe(&first, Some(14 * 86_400)),
            "Every 2 weeks on Monday at 07:00, starting Mon 30 Nov 2026"
        );
        assert_eq!(
            describe(&first, Some(90 * 60)),
            "Every 90 minutes, starting Mon 30 Nov 2026 at 07:00"
        );
    }

    #[test]
    fn a_count_given_as_text_and_a_singular_unit_still_read() {
        let v = view(json!({
            "name": "n", "instructions": "i", "first_run": "2026-11-30T07:00",
            "repeat": {"every": "2", "unit": "Day"},
        }));
        assert_eq!(v.interval_secs, Some(2 * 86_400));
        assert!(v.problems.is_empty(), "{:?}", v.problems);
    }

    #[test]
    fn what_cannot_be_saved_is_named() {
        let v = view(json!({
            "first_run": "2026-11-28T09:00",
            "repeat": {"every": 1, "unit": "fortnights"},
            "folder": "Downloads",
        }));
        let all = v.problems.join(" | ");
        assert!(all.contains("no name"), "{all}");
        assert!(all.contains("no instructions"), "{all}");
        assert!(all.contains("in the past"), "{all}");
        assert!(all.contains("minutes, hours, days or weeks"), "{all}");
        assert!(all.contains("not a full path"), "{all}");

        let v = view(json!({
            "name": "n", "instructions": "i", "first_run": "tomorrow",
            "repeat": {"every": 1, "unit": "minutes"},
        }));
        let all = v.problems.join(" | ");
        assert!(all.contains("not a date and time"), "{all}");
        assert!(all.contains("every 5 minutes"), "{all}");
        assert_eq!(v.when, "Not set");
    }

    #[test]
    fn a_missing_folder_is_a_problem() {
        let v = plan_view(
            &json!({"name": "n", "instructions": "i", "first_run": "2026-11-30T07:00",
                    "folder": "C:/nowhere"}),
            now(),
            |_| false,
        );
        assert!(v.problems.iter().any(|p| p.contains("does not exist")));
    }

    #[test]
    fn the_brief_gives_the_date_and_the_folders() {
        let doc = brief(now(), &[("Downloads", "C:/Users/me/Downloads".to_string())]);
        assert_eq!(doc.label, BRIEF_LABEL);
        assert!(doc.content.contains("Sunday 29 November 2026, 14:05"));
        assert!(doc.content.contains("- Downloads: C:/Users/me/Downloads"));
        assert!(doc.content.contains("propose_schedule"));
    }
}
