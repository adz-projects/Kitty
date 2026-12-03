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
//! A task runs once, on a fixed interval from its first run, or on a
//! calendar rule (a 5-field crontab in local time, the engine's `calendar`
//! kind), which keeps its clock time across a daylight-saving change and
//! can say "weekdays", "the 1st of each month" or "the last Friday".
//!
//! The same chat changes tasks that exist: the brief lists them, and the
//! model proposes an edit, a pause, a resume or a deletion through
//! `propose_schedule_change` (also always-ask). [`apply_change`] makes it and
//! records what it did for the tool.

use chrono::{DateTime, Local, LocalResult, NaiveDateTime, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::bigtiny::turn_text::InlineDocument;
use crate::commands::{TaskEdit, TaskView};
use crate::config::scheduled_tasks::Schedule;

/// The tool whose call is a scheduled task waiting for the user.
pub const PROPOSE_TOOL: &str = "propose_schedule";

/// The tool whose call is a change to an existing task.
pub const CHANGE_TOOL: &str = "propose_schedule_change";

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

/// Most existing tasks the brief lists.
const MAX_TASKS_LISTED: usize = 30;

/// Most of a listed task's instructions the brief carries.
const MAX_INSTRUCTIONS_LISTED: usize = 1200;

#[derive(Debug, Default, Deserialize)]
struct RepeatArgs {
    /// A calendar rule: 5-field crontab, local time.
    #[serde(default)]
    cron: Option<String>,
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
    /// `None`: it runs once, or on its calendar rule.
    pub interval_secs: Option<u64>,
    /// Its calendar rule, when it has one.
    pub cron: Option<String>,
    /// When it runs, in words.
    pub when: String,
    /// Its next few runs, in words.
    pub next_runs: Vec<String>,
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

const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// `a`, `a and b`, `a, b and c`.
fn list_words(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn ordinal(n: u32) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, x) if x != 11 => "st",
        (2, x) if x != 12 => "nd",
        (3, x) if x != 13 => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// A weekday field's token: `0`-`7` (both ends Sunday) or `MON`.
fn weekday(tok: &str) -> Option<usize> {
    if let Ok(n) = tok.parse::<usize>() {
        return (n <= 7).then_some(n % 7);
    }
    let t = tok.to_ascii_uppercase();
    DAYS.iter().position(|d| d[..3].eq_ignore_ascii_case(&t))
}

fn month(tok: &str) -> Option<usize> {
    if let Ok(n) = tok.parse::<usize>() {
        return (1..=12).contains(&n).then_some(n - 1);
    }
    MONTHS.iter().position(|m| m[..3].eq_ignore_ascii_case(tok))
}

/// A list of single values and ranges (`1-5,0`), each read by `one`.
fn expand(field: &str, one: impl Fn(&str) -> Option<usize>) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    for part in field.split(',') {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (one(a)?, one(b)?);
                // `5-0` (or `5-7`, read as 5-0) is left to the fallback.
                if b < a {
                    return None;
                }
                out.extend(a..=b);
            }
            None => out.push(one(part)?),
        }
    }
    Some(out)
}

fn describe_weekdays(field: &str) -> Option<String> {
    let names = ["first", "second", "third", "fourth", "fifth"];
    if let Some(d) = field.strip_suffix(['L', 'l']) {
        return Some(format!("The last {} of each month", DAYS[weekday(d)?]));
    }
    if let Some((d, k)) = field.split_once('#') {
        let k: usize = k.parse().ok()?;
        return Some(format!(
            "The {} {} of each month",
            names.get(k.checked_sub(1)?)?,
            DAYS[weekday(d)?]
        ));
    }
    let mut days = expand(field, weekday)?
        .into_iter()
        .map(|d| d % 7)
        .collect::<Vec<_>>();
    // Monday first, as a week is read.
    days.sort_by_key(|d| (d + 6) % 7);
    days.dedup();
    Some(match days.as_slice() {
        [1, 2, 3, 4, 5] => "Every weekday".to_string(),
        [6, 0] => "Every Saturday and Sunday".to_string(),
        d if d.len() == 7 => "Every day".to_string(),
        d => format!(
            "Every {}",
            list_words(&d.iter().map(|i| DAYS[*i].to_string()).collect::<Vec<_>>())
        ),
    })
}

fn describe_month_days(field: &str) -> Option<String> {
    if field.eq_ignore_ascii_case("L") {
        return Some("The last day of each month".to_string());
    }
    let days = field
        .split(',')
        .map(|d| d.parse::<u32>().ok().filter(|d| (1..=31).contains(d)))
        .collect::<Option<Vec<_>>>()?;
    Some(format!(
        "The {} of each month",
        list_words(&days.into_iter().map(ordinal).collect::<Vec<_>>())
    ))
}

/// A calendar rule (`minute hour day-of-month month weekday`) in words:
/// "Every weekday at 09:00", "The last Friday of each month at 17:00".
pub fn describe_rule(rule: &str) -> String {
    let fallback = || format!("On the calendar rule \u{201c}{rule}\u{201d}");
    let f: Vec<&str> = rule.split_whitespace().collect();
    let [m, h, dom, mon, dow] = f.as_slice() else {
        return fallback();
    };
    let Ok(minute) = m.parse::<u32>() else {
        return fallback();
    };
    let Some(hours) = h
        .split(',')
        .map(|x| x.parse::<u32>().ok())
        .collect::<Option<Vec<_>>>()
    else {
        return fallback();
    };
    let time = list_words(
        &hours
            .iter()
            .map(|h| format!("{h:02}:{minute:02}"))
            .collect::<Vec<_>>(),
    );
    let days = match (*dom, *dow) {
        ("*", "*") => Some("Every day".to_string()),
        ("*", d) => describe_weekdays(d),
        (d, "*") => describe_month_days(d),
        _ => None,
    };
    let Some(days) = days else {
        return fallback();
    };
    let months = if *mon == "*" {
        String::new()
    } else {
        match expand(mon, month) {
            Some(ms) => format!(
                ", in {}",
                list_words(&ms.iter().map(|i| MONTHS[*i].to_string()).collect::<Vec<_>>())
            ),
            None => return fallback(),
        }
    };
    format!("{days}{months} at {time}")
}

/// The next `n` times `rule` matches after `after`.
pub fn rule_next_runs(rule: &str, after: DateTime<Local>, n: usize) -> Vec<DateTime<Local>> {
    let Ok(cron) = croner::Cron::new(rule).parse() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut t = after;
    for _ in 0..n {
        match cron.find_next_occurrence(&t, false) {
            Ok(next) => {
                t = next;
                out.push(next);
            }
            Err(_) => break,
        }
    }
    out
}

/// Whether Kitty schedules `rule`: five fields, a set minute and hour (an
/// interval does "every few minutes"), and it comes round.
pub fn check_rule(rule: &str) -> Result<(), String> {
    let f: Vec<&str> = rule.split_whitespace().collect();
    if f.len() != 5 {
        return Err("The calendar rule needs five fields: minute, hour, day of the month, \
                    month and weekday."
            .to_string());
    }
    if !f[0].parse::<u32>().is_ok_and(|m| m < 60) {
        return Err("The calendar rule's minute must be one number, 0 to 59; for every few \
                    minutes, repeat on an interval instead."
            .to_string());
    }
    let hours: Vec<&str> = f[1].split(',').collect();
    if hours.len() > 12 || !hours.iter().all(|h| h.parse::<u32>().is_ok_and(|h| h < 24)) {
        return Err("The calendar rule's hour must be a number, 0 to 23, or a few of them \
                    (9,17); for every few hours, repeat on an interval instead."
            .to_string());
    }
    croner::Cron::new(rule)
        .parse()
        .map_err(|e| format!("The calendar rule \u{201c}{rule}\u{201d} does not read: {e}."))?;
    if rule_next_runs(rule, Local::now(), 1).is_empty() {
        return Err("The calendar rule never comes round.".to_string());
    }
    Ok(())
}

/// When a task runs, as a plan or a change gives it.
struct Timing {
    first: Option<DateTime<Local>>,
    interval_secs: Option<u64>,
    cron: Option<String>,
}

impl Timing {
    /// The schedule it saves as, if it can be saved.
    fn schedule(&self) -> Option<(Schedule, DateTime<Local>)> {
        let first = self.first?;
        Some(match (&self.cron, self.interval_secs) {
            (Some(cron), _) => (Schedule::Calendar { cron: cron.clone() }, first),
            (None, Some(interval_secs)) => (Schedule::Recurring { interval_secs }, first),
            (None, None) => (Schedule::OneShot, first),
        })
    }

    fn when(&self) -> String {
        match (&self.cron, self.first) {
            (Some(rule), Some(first)) => format!(
                "{}, first on {} at {}",
                describe_rule(rule),
                day(&first),
                clock(&first)
            ),
            (Some(rule), None) => describe_rule(rule),
            (None, Some(first)) => describe(&first, self.interval_secs),
            (None, None) => "Not set".to_string(),
        }
    }

    /// Its first few runs, in words.
    fn upcoming(&self) -> Vec<String> {
        let Some(first) = self.first else {
            return Vec::new();
        };
        let runs = match (&self.cron, self.interval_secs) {
            (Some(rule), _) => {
                let mut r = vec![first];
                r.extend(rule_next_runs(rule, first, 2));
                r
            }
            (None, Some(secs)) => (0..3)
                .map(|k| first + chrono::Duration::seconds((secs * k) as i64))
                .collect(),
            (None, None) => vec![first],
        };
        runs.iter()
            .map(|t| format!("{} at {}", day(t), clock(t)))
            .collect()
    }
}

/// Read a plan's (or a change's) `first_run` and `repeat`, naming what is
/// wrong in `problems`.
fn read_timing(
    first_run: Option<String>,
    repeat: Option<RepeatArgs>,
    now: DateTime<Local>,
    problems: &mut Vec<String>,
) -> Timing {
    if let Some(rule) = repeat.as_ref().and_then(|r| text(r.cron.clone())) {
        let first = match check_rule(&rule) {
            Ok(()) => rule_next_runs(&rule, now, 1).into_iter().next(),
            Err(e) => {
                problems.push(e);
                None
            }
        };
        return Timing {
            first,
            interval_secs: None,
            cron: Some(rule),
        };
    }
    let interval_secs = match repeat {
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
                        "The repeat is not a calendar rule or a count of minutes, hours, days \
                         or weeks."
                            .to_string(),
                    );
                    None
                }
            }
        }
    };
    let first = match text(first_run) {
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
    Timing {
        first,
        interval_secs,
        cron: None,
    }
}

/// How often `secs` is, in words.
fn every_words(secs: u64) -> String {
    let every = |n: u64, one: &str, many: &str| {
        if n == 1 {
            format!("Every {one}")
        } else {
            format!("Every {n} {many}")
        }
    };
    const WEEK: u64 = 7 * 86_400;
    if secs % WEEK == 0 {
        every(secs / WEEK, "week", "weeks")
    } else if secs % 86_400 == 0 {
        every(secs / 86_400, "day", "days")
    } else if secs % 3600 == 0 {
        every(secs / 3600, "hour", "hours")
    } else {
        every(secs / 60, "minute", "minutes")
    }
}

/// When a saved task runs, in words, from its schedule and its next run
/// (none while it is paused).
pub fn describe_schedule(schedule: &Schedule, next_fire: Option<&str>) -> String {
    let next = next_fire
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Local));
    match (schedule, next) {
        (Schedule::OneShot, Some(t)) => format!("Once, on {} at {}", day(&t), clock(&t)),
        (Schedule::OneShot, None) => "Once".to_string(),
        (Schedule::Recurring { interval_secs }, Some(t)) => {
            describe(&t, Some(*interval_secs)).replace(", starting ", ", next ")
        }
        (Schedule::Recurring { interval_secs }, None) => every_words(*interval_secs),
        (Schedule::Calendar { cron }, Some(t)) => format!(
            "{}, next {} at {}",
            describe_rule(cron),
            day(&t),
            clock(&t)
        ),
        (Schedule::Calendar { cron }, None) => describe_rule(cron),
    }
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

    let timing = read_timing(a.first_run, a.repeat, now, &mut problems);
    let folder = read_folder(a.folder, &folder_exists, &mut problems);

    PlanView {
        name,
        instructions,
        summary: text(a.summary),
        first_run: timing.first.map(|t| t.to_rfc3339()),
        when: timing.when(),
        next_runs: timing.upcoming(),
        interval_secs: timing.interval_secs,
        cron: timing.cron,
        folder,
        problems,
    }
}

/// A plan's folder: a full path that exists.
fn read_folder(
    folder: Option<String>,
    folder_exists: &impl Fn(&str) -> bool,
    problems: &mut Vec<String>,
) -> Option<String> {
    let folder = text(folder).map(|f| f.replace('\\', "/"));
    if let Some(f) = &folder {
        if !std::path::Path::new(f).is_absolute() {
            problems.push(format!(
                "The folder \u{201c}{f}\u{201d} is not a full path."
            ));
        } else if !folder_exists(f) {
            problems.push(format!("The folder \u{201c}{f}\u{201d} does not exist."));
        }
    }
    folder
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
pub fn brief(now: DateTime<Local>, folders: &[(&str, String)], tasks: &[TaskView]) -> InlineDocument {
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
    if !tasks.is_empty() {
        s.push_str(
            "\nScheduled tasks already set up (to change one, call propose_schedule_change \
             with its id; do not propose a new task in its place):\n",
        );
        for t in tasks.iter().take(MAX_TASKS_LISTED) {
            let prompt: String = t.prompt.chars().take(MAX_INSTRUCTIONS_LISTED).collect();
            let cut = if prompt.len() < t.prompt.len() { "\u{2026}" } else { "" };
            s.push_str(&format!(
                "- id {}: \u{201c}{}\u{201d}, {}{}{}\n  instructions: {prompt}{cut}\n",
                t.id,
                t.name,
                t.when,
                if t.enabled { "" } else { " (paused)" },
                t.cwd
                    .as_deref()
                    .map(|c| format!("; folder {c}"))
                    .unwrap_or_default(),
            ));
        }
    }
    s.push_str(
        "\nYour job: turn the user's request into one plan and call propose_schedule with it. \
         The user then approves, revises or rejects it on a card; on approval Kitty saves the \
         task.\n\n\
         Rules:\n\
         - first_run is local time, YYYY-MM-DDTHH:MM, in the future, for a task that runs once \
         or on an interval. Work relative dates \
         (\"next Monday\", \"every Friday\") out from the date above: a repeating task's first \
         run is the next time it falls due. Today counts only if that time today is still to \
         come.\n\
         - repeat: for anything daily, weekly or monthly, a calendar rule in local time, \
         {\"cron\": \"minute hour day-of-month month weekday\"}: \"0 9 * * 1-5\" is weekdays at \
         09:00, \"0 12 * * 5\" Fridays at 12:00, \"30 8 1 * *\" the 1st of each month at 08:30, \
         \"0 17 * * 5L\" the last Friday of each month, \"0 9 * * 1#1\" the first Monday, \
         \"0 9,17 * * *\" every day at 09:00 and 17:00. Minute and hour are plain numbers. With a \
         calendar rule leave first_run out: it runs at the rule's next match. For every few \
         minutes or hours, or every N days counted from a start, use {\"every\": N, \"unit\": \
         \"hours\"} with first_run. Leave repeat out for a task that runs once.\n\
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
         - To change a task listed above, call propose_schedule_change with its id and an \
         action: update (give only what changes; instructions whole, not a diff; a new repeat \
         replaces the old), pause, resume or delete. Delete only when the user asked for it.\n\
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
    // Best-effort: without the list the model can still propose new tasks.
    let tasks = crate::commands::list_scheduled_tasks(app.clone())
        .await
        .unwrap_or_default();
    Ok(brief(now, &folders, &tasks))
}

/// What approving saved.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Saved {
    pub id: String,
    pub name: String,
    pub when: String,
    /// The chat a test run started in, when the user asked for one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_session_id: Option<String>,
    /// Why the test run did not start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_error: Option<String>,
}

/// The call behind `action_id`, as the engine paused it (not as the webview
/// passes it back).
fn pending_args(
    app: &AppHandle,
    session_id: &str,
    action_id: &str,
    tool: &str,
) -> Result<Value, String> {
    let state = app.state::<crate::state::AppState>();
    let pending = state.pending_approvals.lock().unwrap();
    pending
        .get(action_id)
        .filter(|p| p.session_id == session_id && p.tool_name == tool)
        .map(|p| p.tool_args.clone())
        .ok_or_else(|| "This is no longer waiting for an answer.".to_string())
}

/// Record `value` under the chat's marker for the tool to report.
async fn record(app: &AppHandle, session_id: &str, value: Value) {
    if let Ok(client) = crate::bigtiny::client::ensure_client(app) {
        if let Err(e) = client
            .patch_json(
                &format!("/api/chat/{session_id}/config"),
                &json!({ META_SCHEDULE_DRAFT: value }),
            )
            .await
        {
            tracing::warn!("schedule: could not record the outcome on {session_id}: {e}");
        }
    }
}

/// Save the plan behind `action_id` as a scheduled task, on `provider_id`'s
/// setup (`None`: the default when it runs) and in `folder` when the user
/// changed it on the card, then answer the call. `run_now`: also start a
/// test run at once, so the user sees what a run does while still here.
pub async fn apply(
    app: &AppHandle,
    session_id: &str,
    action_id: &str,
    provider_id: Option<String>,
    folder: Option<String>,
    run_now: bool,
) -> Result<Saved, String> {
    let args = pending_args(app, session_id, action_id, PROPOSE_TOOL)?;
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
    let schedule = match (&plan.cron, plan.interval_secs) {
        (Some(cron), _) => Schedule::Calendar { cron: cron.clone() },
        (None, Some(interval_secs)) => Schedule::Recurring { interval_secs },
        (None, None) => Schedule::OneShot,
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
    let (run_session_id, run_error) = if run_now {
        match crate::commands::run_scheduled_task_now(app.clone(), id.clone()).await {
            Ok(s) => (Some(s), None),
            Err(e) => {
                tracing::warn!("schedule: test run of {id} did not start: {e}");
                (None, Some(e))
            }
        }
    } else {
        (None, None)
    };
    let saved = Saved {
        id,
        name: plan.name,
        when: plan.when,
        run_session_id,
        run_error,
    };
    // What the tool reports once it runs. Best-effort: without it the tool
    // still says the plan was approved.
    record(app, session_id, json!({ "saved": saved })).await;
    crate::lifecycle::app_events::approve(app, session_id, action_id, "allow", None, None).await?;
    Ok(saved)
}

#[derive(Debug, Default, Deserialize)]
struct ChangeArgs {
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    action: Option<String>,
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

/// A proposed change to a task, as its card shows it: the task as it is,
/// and for an update only what changes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChangeView {
    pub task_id: String,
    pub task_name: String,
    /// `update`, `pause`, `resume` or `delete`.
    pub action: String,
    pub summary: Option<String>,
    pub enabled: bool,
    pub before_when: String,
    pub before_instructions: String,
    pub before_folder: Option<String>,
    /// What an update changes; `None`: unchanged.
    pub name: Option<String>,
    pub instructions: Option<String>,
    pub folder: Option<String>,
    pub when: Option<String>,
    pub next_runs: Vec<String>,
    pub problems: Vec<String>,
}

/// What approving a change does.
pub(crate) enum ChangeOp {
    Pause,
    Resume,
    Delete,
    Update(Box<TaskEdit>),
}

/// Read and check a `propose_schedule_change` call against the app's tasks.
pub(crate) fn read_change(
    args: &Value,
    tasks: &[TaskView],
    now: DateTime<Local>,
    folder_exists: impl Fn(&str) -> bool,
) -> (ChangeView, Option<ChangeOp>) {
    let a: ChangeArgs = serde_json::from_value(args.clone()).unwrap_or_default();
    let mut problems = Vec::new();
    let id = text(a.task_id).unwrap_or_default();
    let action = text(a.action).unwrap_or_default().to_lowercase();
    let task = tasks.iter().find(|t| t.id == id);
    let mut view = ChangeView {
        task_id: id,
        task_name: task.map(|t| t.name.clone()).unwrap_or_default(),
        action: action.clone(),
        summary: text(a.summary),
        enabled: task.is_some_and(|t| t.enabled),
        before_when: task.map(|t| t.when.clone()).unwrap_or_default(),
        before_instructions: task.map(|t| t.prompt.clone()).unwrap_or_default(),
        before_folder: task.and_then(|t| t.cwd.clone()),
        name: None,
        instructions: None,
        folder: None,
        when: None,
        next_runs: Vec::new(),
        problems: Vec::new(),
    };
    let Some(task) = task else {
        view.problems
            .push("There is no scheduled task with that id.".to_string());
        return (view, None);
    };
    let op = match action.as_str() {
        "pause" => {
            if !task.enabled {
                problems.push("It is already paused.".to_string());
            }
            Some(ChangeOp::Pause)
        }
        "resume" => {
            if task.enabled {
                problems.push("It is not paused.".to_string());
            }
            Some(ChangeOp::Resume)
        }
        "delete" => Some(ChangeOp::Delete),
        "update" => {
            let name = text(a.name).filter(|n| *n != task.name);
            let instructions = text(a.instructions).filter(|i| *i != task.prompt);
            let folder = read_folder(a.folder, &folder_exists, &mut problems)
                .filter(|f| Some(f) != task.cwd.as_ref());
            let current_next = task
                .next_fire
                .as_deref()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Local));
            let timing_given = a.first_run.is_some() || a.repeat.is_some();
            let mut schedule = (task.schedule.clone(), current_next.unwrap_or(now));
            if timing_given {
                let repeat_given = a.repeat.is_some();
                let is_rule = a
                    .repeat
                    .as_ref()
                    .is_some_and(|r| text(r.cron.clone()).is_some());
                let repeat = match a.repeat {
                    Some(r) => Some(r),
                    // A new time alone keeps the repeat it has.
                    None => match &task.schedule {
                        Schedule::Recurring { interval_secs } => Some(RepeatArgs {
                            cron: None,
                            every: Some(json!(interval_secs / 60)),
                            unit: Some("minutes".to_string()),
                        }),
                        Schedule::OneShot => None,
                        Schedule::Calendar { .. } => {
                            problems.push(
                                "It runs on a calendar rule, which sets its times: change the \
                                 rule (repeat.cron) instead."
                                    .to_string(),
                            );
                            None
                        }
                    },
                };
                let calendar_time_only =
                    matches!(task.schedule, Schedule::Calendar { .. }) && !repeat_given;
                if !calendar_time_only {
                    // A new repeat without a new time starts from the next run
                    // it has, while that is still to come.
                    let first_run = a.first_run.or_else(|| {
                        (!is_rule)
                            .then_some(current_next)
                            .flatten()
                            .filter(|t| *t > now)
                            .map(|t| t.format("%Y-%m-%dT%H:%M").to_string())
                    });
                    let timing = read_timing(first_run, repeat, now, &mut problems);
                    view.when = Some(timing.when());
                    view.next_runs = timing.upcoming();
                    if let Some(s) = timing.schedule() {
                        schedule = s;
                    }
                }
            }
            if name.is_none() && instructions.is_none() && folder.is_none() && !timing_given {
                problems.push("The change changes nothing.".to_string());
            }
            view.name = name.clone();
            view.instructions = instructions.clone();
            view.folder = folder.clone();
            Some(ChangeOp::Update(Box::new(TaskEdit {
                name: name.unwrap_or_else(|| task.name.clone()),
                prompt: instructions.unwrap_or_else(|| task.prompt.clone()),
                cwd: folder.or_else(|| task.cwd.clone()),
                provider_id: task.provider_id.clone(),
                schedule: schedule.0,
                next_fire: schedule.1,
                enabled: task.enabled,
                reschedule: timing_given,
            })))
        }
        _ => {
            problems.push("The change is not update, pause, resume or delete.".to_string());
            None
        }
    };
    view.problems = problems;
    (view, op)
}

/// The card's view of a pending `propose_schedule_change`.
pub async fn preview_change(app: &AppHandle, args: &Value) -> Result<ChangeView, String> {
    let tasks = crate::commands::list_scheduled_tasks(app.clone()).await?;
    Ok(read_change(args, &tasks, Local::now(), is_dir).0)
}

/// Make the change behind `action_id`, record it for the tool, and answer the
/// call. Returns what was done, in words.
pub async fn apply_change(
    app: &AppHandle,
    session_id: &str,
    action_id: &str,
) -> Result<String, String> {
    let args = pending_args(app, session_id, action_id, CHANGE_TOOL)?;
    let tasks = crate::commands::list_scheduled_tasks(app.clone()).await?;
    let (view, op) = read_change(&args, &tasks, Local::now(), is_dir);
    if let Some(problem) = view.problems.first() {
        return Err(problem.clone());
    }
    let op = op.ok_or("There is nothing to change.")?;
    let id = view.task_id.clone();
    let name = view.task_name.clone();
    let did = match op {
        ChangeOp::Pause => {
            crate::commands::set_scheduled_task_enabled(app.clone(), id.clone(), false).await?;
            format!("Paused \u{201c}{name}\u{201d}.")
        }
        ChangeOp::Resume => {
            crate::commands::set_scheduled_task_enabled(app.clone(), id.clone(), true).await?;
            format!("Resumed \u{201c}{name}\u{201d}.")
        }
        ChangeOp::Delete => {
            crate::commands::delete_scheduled_task(app.clone(), id.clone()).await?;
            format!("Deleted \u{201c}{name}\u{201d}.")
        }
        ChangeOp::Update(edit) => {
            let new_name = edit.name.clone();
            crate::commands::update_task(app, &id, *edit).await?;
            match &view.when {
                Some(w) => format!("Updated \u{201c}{new_name}\u{201d}: {w}."),
                None => format!("Updated \u{201c}{new_name}\u{201d}."),
            }
        }
    };
    record(
        app,
        session_id,
        json!({ "changed": { "id": id, "name": name, "did": did } }),
    )
    .await;
    crate::lifecycle::app_events::approve(app, session_id, action_id, "allow", None, None).await?;
    Ok(did)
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
    fn calendar_rules_read_in_words() {
        for (rule, words) in [
            ("0 9 * * 1-5", "Every weekday at 09:00"),
            ("0 12 * * 5", "Every Friday at 12:00"),
            ("30 8 1 * *", "The 1st of each month at 08:30"),
            ("0 9 1,15 * *", "The 1st and 15th of each month at 09:00"),
            ("0 17 * * 5L", "The last Friday of each month at 17:00"),
            ("0 9 * * 1#1", "The first Monday of each month at 09:00"),
            ("0 9 L * *", "The last day of each month at 09:00"),
            ("0 9,17 * * *", "Every day at 09:00 and 17:00"),
            ("0 7 * * 6,0", "Every Saturday and Sunday at 07:00"),
            ("0 7 * * MON,THU", "Every Monday and Thursday at 07:00"),
            ("0 8 1 1,7 *", "The 1st of each month, in January and July at 08:00"),
            ("0 9 * * 0-6", "Every day at 09:00"),
        ] {
            assert_eq!(describe_rule(rule), words, "{rule}");
        }
        assert!(describe_rule("0 9 1 * 1").starts_with("On the calendar rule"));
    }

    #[test]
    fn a_calendar_plan_needs_no_first_run() {
        let v = view(json!({
            "name": "Standup notes",
            "instructions": "Summarize yesterday's notes.",
            "repeat": {"cron": "0 9 * * 1-5"},
        }));
        assert!(v.problems.is_empty(), "{:?}", v.problems);
        assert_eq!(v.cron.as_deref(), Some("0 9 * * 1-5"));
        assert_eq!(v.interval_secs, None);
        assert!(v.when.starts_with("Every weekday at 09:00, first on "), "{}", v.when);
        assert_eq!(v.next_runs.len(), 3);
        let first = DateTime::parse_from_rfc3339(v.first_run.as_deref().unwrap()).unwrap();
        assert_eq!((first.hour(), first.minute()), (9, 0));
    }

    #[test]
    fn a_calendar_rule_must_name_its_time() {
        for rule in ["*/5 * * * *", "0 * * * *", "0 9 * *", "0 9 31 2 *", "0 9 * * 8"] {
            assert!(check_rule(rule).is_err(), "{rule}");
        }
        assert!(check_rule("0 9,17 * * 1-5").is_ok());
    }

    fn task(id: &str, schedule: Schedule, enabled: bool) -> TaskView {
        TaskView {
            id: id.into(),
            name: "Report".into(),
            prompt: "Write the weekly report.".into(),
            cwd: Some("C:/r".into()),
            provider_id: None,
            when: describe_schedule(&schedule, Some("2026-12-04T12:00:00+00:00")),
            schedule,
            next_fire: Some("2026-12-04T12:00:00+00:00".into()),
            enabled,
            last_run_at: None,
            last_status: None,
            last_session_id: None,
        }
    }

    #[test]
    fn a_change_shows_only_what_changes() {
        let tasks = [task(
            "t1",
            Schedule::Recurring {
                interval_secs: 7 * 86_400,
            },
            true,
        )];
        let (v, op) = read_change(
            &json!({"task_id": "t1", "action": "update", "repeat": {"cron": "0 12 * * 1"},
                    "name": "Report"}),
            &tasks,
            now(),
            |_| true,
        );
        assert!(v.problems.is_empty(), "{:?}", v.problems);
        assert_eq!(v.name, None, "the same name is no change");
        assert!(v.when.as_deref().unwrap().starts_with("Every Monday at 12:00"));
        let Some(ChangeOp::Update(edit)) = op else {
            panic!("an update")
        };
        assert_eq!(
            edit.schedule,
            Schedule::Calendar {
                cron: "0 12 * * 1".into()
            }
        );
        assert!(edit.reschedule);
        assert_eq!(edit.cwd.as_deref(), Some("C:/r"));

        let (v, _) = read_change(
            &json!({"task_id": "t1", "action": "update"}),
            &tasks,
            now(),
            |_| true,
        );
        assert!(v.problems.iter().any(|p| p.contains("changes nothing")));

        let (v, op) = read_change(
            &json!({"task_id": "t1", "action": "update", "first_run": "2026-12-07T08:00"}),
            &tasks,
            now(),
            |_| true,
        );
        assert!(v.problems.is_empty(), "{:?}", v.problems);
        let Some(ChangeOp::Update(edit)) = op else {
            panic!("an update")
        };
        assert_eq!(
            edit.schedule,
            Schedule::Recurring {
                interval_secs: 7 * 86_400
            },
            "a new time keeps the repeat"
        );
    }

    #[test]
    fn a_change_is_checked_against_the_task() {
        let tasks = [
            task("on", Schedule::OneShot, true),
            task(
                "cal",
                Schedule::Calendar {
                    cron: "0 9 * * *".into(),
                },
                false,
            ),
        ];
        let problems = |args: Value| read_change(&args, &tasks, now(), |_| true).0.problems;
        assert!(problems(json!({"task_id": "gone", "action": "pause"}))[0].contains("no scheduled task"));
        assert!(problems(json!({"task_id": "cal", "action": "pause"}))[0].contains("already paused"));
        assert!(problems(json!({"task_id": "on", "action": "resume"}))[0].contains("not paused"));
        assert!(problems(json!({"task_id": "on", "action": "rename"}))[0].contains("not update"));
        assert!(problems(json!({"task_id": "cal", "action": "update",
                                "first_run": "2026-12-07T08:00"}))[0]
            .contains("calendar rule"));
        assert!(problems(json!({"task_id": "on", "action": "delete"})).is_empty());
    }

    #[test]
    fn the_brief_lists_the_tasks_to_change() {
        let doc = brief(now(), &[], &[task("t9", Schedule::OneShot, false)]);
        assert!(doc.content.contains("id t9"), "{}", doc.content);
        assert!(doc.content.contains("(paused)"));
        assert!(doc.content.contains("propose_schedule_change"));
        assert!(doc.content.contains("Write the weekly report."));
    }

    #[test]
    fn a_saved_task_reads_in_words() {
        let next = Some("2026-12-07T09:00:00+00:00");
        let cal = Schedule::Calendar {
            cron: "0 9 * * 1-5".into(),
        };
        assert!(describe_schedule(&cal, next).starts_with("Every weekday at 09:00, next "));
        assert_eq!(describe_schedule(&cal, None), "Every weekday at 09:00");
        assert_eq!(
            describe_schedule(&Schedule::Recurring { interval_secs: 7200 }, None),
            "Every 2 hours"
        );
        assert!(describe_schedule(&Schedule::Recurring { interval_secs: 86_400 }, next)
            .contains(", next "));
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
        let doc = brief(
            now(),
            &[("Downloads", "C:/Users/me/Downloads".to_string())],
            &[],
        );
        assert_eq!(doc.label, BRIEF_LABEL);
        assert!(doc.content.contains("Sunday 29 November 2026, 14:05"));
        assert!(doc.content.contains("- Downloads: C:/Users/me/Downloads"));
        assert!(doc.content.contains("propose_schedule"));
    }
}
