//! `schedule`: set up, list, change and stop recurring or later tasks and check-ins.
//!
//! One tool in the on-demand `schedule` pack. The result sentences are written by code. Every
//! action that changes something is [`sensitive`](Tool::sensitive_for), so a turn that read a
//! web page, mail or a message cannot plant a schedule. A schedule that runs the AI with tools
//! (`ask`) is never created on the model's word: [`ToolContext::stage_always`] asks the user,
//! in a question built here from the arguments, and the schedule is made after their yes.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, NaiveTime, Utc, Weekday};
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::recur::{MIN_EVERY_MINUTES, Recurrence, when_text};
use super::{
    Found, Missed, NewSchedule, Patch, Payload, Schedule, ScheduleRegistry, checkin, schedule_line,
};
use crate::confirm::PendingAction;
use crate::error::AgentError;
use crate::tools::{Tool, ToolContext, opt_str_field, summary_excerpt};

/// The most `in_minutes` is read as: 367 days.
const MAX_IN_MINUTES: f64 = 367.0 * 24.0 * 60.0;

/// The tool's name.
pub const NAME: &str = "schedule";

/// The `schedule` tool.
pub struct ScheduleTool {
    schedules: ScheduleRegistry,
}

impl ScheduleTool {
    /// A tool over `schedules`.
    pub fn new(schedules: &ScheduleRegistry) -> Self {
        Self {
            schedules: schedules.clone(),
        }
    }
}

/// The tools of the `schedule` pack.
pub fn schedule_tools(schedules: &ScheduleRegistry) -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(ScheduleTool::new(schedules))]
}

fn weekday(word: &str) -> Option<Vec<Weekday>> {
    use Weekday::*;
    let w = word.trim().to_lowercase();
    Some(match w.as_str() {
        "mon" | "monday" => vec![Mon],
        "tue" | "tues" | "tuesday" => vec![Tue],
        "wed" | "wednesday" => vec![Wed],
        "thu" | "thur" | "thurs" | "thursday" => vec![Thu],
        "fri" | "friday" => vec![Fri],
        "sat" | "saturday" => vec![Sat],
        "sun" | "sunday" => vec![Sun],
        "weekday" | "weekdays" => vec![Mon, Tue, Wed, Thu, Fri],
        "weekend" | "weekends" => vec![Sat, Sun],
        "daily" | "every day" | "everyday" => Vec::new(),
        _ => return None,
    })
}

fn time_of_day(text: &str) -> Result<NaiveTime, String> {
    NaiveTime::parse_from_str(text.trim(), "%H:%M").map_err(|_| {
        format!("could not understand the time \"{text}\"; use 24-hour HH:MM, like 08:00")
    })
}

/// The number argument `key`, when present and not null.
fn number(input: &Value, key: &str) -> Result<Option<f64>, String> {
    match input.get(key).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a positive number")),
    }
}

/// When, from the arguments: `in_minutes`, `every_minutes`, `day_of_month` + `at`, `days` + `at`,
/// or `at` alone (one time). `Ok(None)` when no time argument was given.
fn parse_when(input: &Value, now: DateTime<Utc>) -> Result<Option<Recurrence>, String> {
    let at = opt_str_field(input, "at");
    let in_minutes = number(input, "in_minutes")?;
    let every = number(input, "every_minutes")?;
    let day = number(input, "day_of_month")?;
    let days = input.get("days").filter(|v| !v.is_null());
    let given = [
        in_minutes.is_some(),
        every.is_some(),
        day.is_some(),
        days.is_some(),
    ]
    .iter()
    .filter(|g| **g)
    .count();
    if given > 1 {
        return Err(
            "give one kind of time: in_minutes, every_minutes, day_of_month or days (with `at`)"
                .into(),
        );
    }
    if let Some(minutes) = in_minutes {
        if at.is_some() {
            return Err("give `in_minutes` or `at`, not both".into());
        }
        if minutes < 1.0 {
            return Err("`in_minutes` must be at least 1".into());
        }
        // At most a year and a bit: a bigger number must not overflow the date arithmetic (the
        // registry refuses what is too far ahead).
        let minutes = minutes.min(MAX_IN_MINUTES);
        let at = now + chrono::Duration::seconds((minutes * 60.0).round() as i64);
        return Ok(Some(Recurrence::Once { at }));
    }
    if let Some(minutes) = every {
        let minutes = minutes.round();
        if minutes < f64::from(MIN_EVERY_MINUTES) {
            return Err(format!(
                "`every_minutes` must be at least {MIN_EVERY_MINUTES}"
            ));
        }
        return Ok(Some(Recurrence::Every {
            minutes: minutes.min(f64::from(u32::MAX / 2)) as u32,
            anchor: now,
        }));
    }
    if let Some(day) = day {
        let at = at.ok_or("`day_of_month` needs `at` (HH:MM)")?;
        let day = day.round();
        if !(1.0..=31.0).contains(&day) {
            return Err("`day_of_month` must be 1 to 31".into());
        }
        return Ok(Some(Recurrence::Monthly {
            day: day as u32,
            time: time_of_day(at)?,
        }));
    }
    if let Some(days) = days {
        let at = at.ok_or("`days` needs `at` (HH:MM)")?;
        let words: Vec<&str> = days
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .or_else(|| days.as_str().map(|s| vec![s]))
            .ok_or("`days` must be a list like [\"mon\", \"wed\"] or [\"weekdays\"]")?;
        let mut set: Vec<Weekday> = Vec::new();
        for word in words {
            let some = weekday(word).ok_or_else(|| {
                format!("unknown day \"{word}\"; use mon..sun, weekdays, weekends or daily")
            })?;
            for d in some {
                if !set.contains(&d) {
                    set.push(d);
                }
            }
        }
        return Ok(Some(Recurrence::Daily {
            time: time_of_day(at)?,
            days: set,
        }));
    }
    match at {
        Some(at) => {
            let at = crate::tools::timers::parse_at(at, now)?;
            Ok(Some(Recurrence::Once { at }))
        }
        None => Ok(None),
    }
}

/// The longest `ask` request: the question reads all of it back, so the user's yes covers
/// everything that will ever run.
pub const ASK_MAX_CHARS: usize = 200;

/// `text` made safe to read aloud, whole. An error when it is too long or so full of odd
/// characters that it would have to be cut: a yes must never cover words the user did not hear.
fn shown_whole(what: &str, text: &str, max_chars: usize) -> Result<String, AgentError> {
    let too_long = || {
        AgentError::tool(format!(
            "the {what} is too long to read back to the user (at most {max_chars} characters); \
             shorten it"
        ))
    };
    if text.chars().count() > max_chars {
        return Err(too_long());
    }
    let shown = summary_excerpt(text, 2000);
    if shown.ends_with('…') && !text.trim_end().ends_with('…') {
        return Err(too_long());
    }
    Ok(shown)
}

/// How an `ask` schedule is described to the user, all of it: its name, when, and the request.
fn ask_words(title: &str, when: &str, prompt: &str) -> Result<String, AgentError> {
    Ok(format!(
        "\"{}\", {when}, which runs this request with my tools while you are away: \"{}\"",
        shown_whole("title", title, super::MAX_TITLE_CHARS)?,
        shown_whole("request", prompt, ASK_MAX_CHARS)?
    ))
}

#[async_trait]
impl Tool for ScheduleTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME.into(),
            description: "Tasks Emily does later or on repeat, and her check-ins. add: title, one of say \
                (speak) / notify (silent) / ask (run with tools; the user must say yes), and a time. \
                To stop something she said unprompted: change enabled=false, with its title or checkin."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["add", "list", "change", "remove"]},
                    "title": {"type": "string"},
                    "id": {"type": "number"},
                    "say": {"type": "string"},
                    "notify": {"type": "string"},
                    "ask": {"type": "string"},
                    "at": {"type": "string", "description": "HH:MM 24-hour, or local date-time."},
                    "in_minutes": {"type": "number"},
                    "days": {"type": "array", "items": {"type": "string"},
                        "description": "mon..sun, weekdays, weekends, daily; with at."},
                    "day_of_month": {"type": "number"},
                    "every_minutes": {"type": "number"},
                    "missed": {"type": "string", "enum": ["catch_up", "skip"]},
                    "enabled": {"type": "boolean"},
                    "checkin": {"type": "string", "enum": checkin::KINDS}
                },
                "required": ["action"]
            }),
        }
    }

    fn spoken_hint(&self, input: &Value) -> Option<String> {
        matches!(opt_str_field(input, "action"), Some("add" | "change"))
            .then(|| "Setting that.".into())
    }

    fn cached_hints(&self) -> Vec<String> {
        vec!["Setting that.".into()]
    }

    /// Anything that creates, changes or removes a schedule: not after content from outside was
    /// read this turn, so a web page cannot plant a task that runs later.
    fn sensitive_for(&self, input: &Value) -> bool {
        opt_str_field(input, "action") != Some("list")
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        match opt_str_field(&input, "action") {
            Some("add") => self.add(&input, ctx),
            Some("list") => Ok(self.list()),
            Some("change") => self.change(&input, ctx),
            Some("remove") => self.remove(&input),
            _ => Err(AgentError::tool(
                "`action` must be add, list, change or remove",
            )),
        }
    }
}

impl ScheduleTool {
    fn add(&self, input: &Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let reg = &self.schedules;
        let (now, zone) = (reg.now(), reg.zone());
        let title = opt_str_field(input, "title")
            .ok_or_else(|| AgentError::tool("`title` is required: a short name"))?;
        let texts: Vec<Payload> = [
            opt_str_field(input, "say").map(|t| Payload::Say { text: t.to_owned() }),
            opt_str_field(input, "notify").map(|t| Payload::Notify { text: t.to_owned() }),
            opt_str_field(input, "ask").map(|t| Payload::Ask {
                prompt: t.to_owned(),
            }),
        ]
        .into_iter()
        .flatten()
        .collect();
        let [run] = <[Payload; 1]>::try_from(texts)
            .map_err(|_| AgentError::tool("give exactly one of `say`, `notify` or `ask`"))?;
        let when = parse_when(input, now)
            .map_err(AgentError::tool)?
            .ok_or_else(|| {
                AgentError::tool(
                    "give a time: `at`, `in_minutes`, `days` + `at`, `day_of_month` + `at` or \
                     `every_minutes`",
                )
            })?;
        let missed = match opt_str_field(input, "missed") {
            None => None,
            Some("catch_up") => Some(Missed::CatchUp),
            Some("skip") => Some(Missed::Skip),
            Some(_) => return Err(AgentError::tool("`missed` must be catch_up or skip")),
        };
        let new = NewSchedule {
            title: title.to_owned(),
            when,
            run,
            missed,
        };
        reg.check(&new).map_err(AgentError::tool)?;
        let words = new.when.describe(now, &zone);
        if let Payload::Ask { prompt } = &new.run {
            // The AI with tools, unprompted: only after the user's own yes, in code-built words.
            let question = format!(
                "Create the schedule {}",
                ask_words(&new.title, &words, prompt)?
            );
            let reg = reg.clone();
            let action = PendingAction::new(NAME, question, move |_cancel| async move {
                let made = reg.add(new).map_err(AgentError::tool)?;
                Ok(format!(
                    "created the schedule \"{}\": {}",
                    made.title,
                    schedule_line(&made, reg.now(), &reg.zone())
                ))
            });
            return ctx.stage_always(action);
        }
        let made = reg.add(new).map_err(AgentError::tool)?;
        Ok(format!(
            "Scheduled \"{}\": {words}. Next: {}.",
            made.title,
            made.next_due
                .map(|at| when_text(at, now, &zone, " "))
                .unwrap_or_default()
        ))
    }

    fn list(&self) -> String {
        let reg = &self.schedules;
        let (now, zone) = (reg.now(), reg.zone());
        let mut lines: Vec<String> = reg
            .list()
            .iter()
            .map(|s| schedule_line(s, now, &zone))
            .collect();
        if lines.is_empty() {
            lines.push("No schedules are set.".into());
        }
        let muted = reg.muted_checkins();
        if !muted.is_empty() {
            lines.push(format!("Check-ins switched off: {}.", muted.join(", ")));
        }
        lines.join("\n")
    }

    fn find(&self, input: &Value) -> Result<Schedule, AgentError> {
        let id = number(input, "id")
            .map_err(AgentError::tool)?
            .map(|n| n as u64);
        match self.schedules.find(id, opt_str_field(input, "title")) {
            Found::One(s) => Ok(s),
            Found::None => Err(AgentError::tool(
                "no schedule matches; use action list to see them",
            )),
            Found::Many(many) => Err(AgentError::tool(format!(
                "several schedules match: {}. Say which one (title or id).",
                many.iter()
                    .map(|s| format!("{} (id {})", s.title, s.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    fn change(&self, input: &Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let reg = &self.schedules;
        let enabled = input.get("enabled").and_then(Value::as_bool);
        if let Some(kind) = opt_str_field(input, "checkin") {
            if !checkin::is_kind(kind) {
                return Err(AgentError::tool(format!(
                    "unknown check-in `{kind}`; known: {}",
                    checkin::KINDS.join(", ")
                )));
            }
            let enabled = enabled.ok_or_else(|| {
                AgentError::tool("`enabled` (true or false) is required with `checkin`")
            })?;
            reg.set_checkin_muted(kind, !enabled);
            return Ok(if enabled {
                format!("The {kind} check-in is allowed again.")
            } else {
                format!("Stopped: Emily will not make the {kind} check-in any more.")
            });
        }
        if ["say", "notify", "ask"]
            .iter()
            .any(|k| opt_str_field(input, k).is_some())
        {
            return Err(AgentError::tool(
                "to change what a schedule does, remove it and add a new one",
            ));
        }
        let found = self.find(input)?;
        let (now, zone) = (reg.now(), reg.zone());
        let when = parse_when(input, now).map_err(AgentError::tool)?;
        let missed = match opt_str_field(input, "missed") {
            None => None,
            Some("catch_up") => Some(Missed::CatchUp),
            Some("skip") => Some(Missed::Skip),
            Some(_) => return Err(AgentError::tool("`missed` must be catch_up or skip")),
        };
        if enabled.is_none() && when.is_none() && missed.is_none() {
            return Err(AgentError::tool(
                "nothing to change: give `enabled`, a new time or `missed`",
            ));
        }
        let patch = Patch {
            enabled,
            missed,
            when,
        };
        // An `ask` runs the AI with tools unprompted: turning one on or moving it needs the
        // user's yes again, in words that read back the whole request. Turning it off, or
        // changing only what to do about missed runs, does not.
        if let Payload::Ask { prompt } = &found.run
            && (patch.when.is_some() || (patch.enabled == Some(true) && !found.enabled))
        {
            let when_words = patch
                .when
                .as_ref()
                .unwrap_or(&found.when)
                .describe(now, &zone);
            let question = format!(
                "{} the schedule {}",
                if patch.when.is_some() {
                    "Change"
                } else {
                    "Turn on"
                },
                ask_words(&found.title, &when_words, prompt)?
            );
            let reg = reg.clone();
            let id = found.id;
            let action = PendingAction::new(NAME, question, move |_cancel| async move {
                let changed = reg.change(id, patch).map_err(AgentError::tool)?;
                Ok(format!(
                    "changed the schedule: {}",
                    schedule_line(&changed, reg.now(), &reg.zone())
                ))
            });
            return ctx.stage_always(action);
        }
        let changed = reg.change(found.id, patch).map_err(AgentError::tool)?;
        Ok(format!(
            "Changed: {}",
            schedule_line(&changed, reg.now(), &zone)
        ))
    }

    fn remove(&self, input: &Value) -> Result<String, AgentError> {
        let found = self.find(input)?;
        self.schedules.remove(found.id);
        Ok(format!("Removed the schedule \"{}\".", found.title))
    }
}
