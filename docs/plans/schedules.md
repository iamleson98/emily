# Schedules and check-ins

Goal: Emily runs tasks on a schedule ("every weekday at 8 brief me", "at 6 pm remind me to review Japanese", "in 2 hours check the download") and starts useful check-ins herself, without being annoying or unsafe. Designed by Fable on 2026-12-03.

## Decisions (user defaults)
- **Saying yes to `ask` schedules:** creating an `ask` schedule (one that runs the AI with tools) needs a spoken yes. `say` and `notify` schedules don't.
- **When the user is away:** a recurring `ask` is skipped, and the user gets a notification.
- **Quiet hours:** on by default, 22:00-07:30.
- **Focus mode:** not detected (there is no public API). Quiet hours and call detection cover it.

## What exists (reuse)
- **Timers:** `crates/emily-agent/src/tools/timers.rs`. `TimerRegistry` is one-shot and allows at most 7 days ahead.
  - It is saved atomically to `timers.json`, and re-reads the wall clock every 30 s so sleep is covered.
  - It has a listener and backlog, a `Clock::Tokio` test seam, and a 10-minute missed rule.
  - Copy this pattern, and leave timers untouched.
- **Unprompted speech:** `Event::Announce { text, attention }` in `machine.rs`.
  - It queues up to 4, and speaks only when Idle or after a reply.
  - It stays silent when the mode is Off, and opens the follow-up window.
  - `on_timer_event` / `on_job_event` (`orchestrator/mod.rs` ~1020-1065) feed it and post `notify::Notifier`.
- **Background LLM:** `deep_work.rs::run_job` calls `run_loop` with `confirm: None`, so `ToolContext::stage` refuses. Trust mode is `config.agent.trust && confirm.is_some()` (`trust.rs:96`).
- **Usage:** `emily_core::usage` logs per `usage_source`. There is no budget yet.
- **Tool budget:** the core is near its 15,000-char cap. The first step is to make the budget assert print the real core size.

## Design
### 1. Data and persistence: `crates/emily-agent/src/schedule/`
- **`recur.rs`:** `Recurrence { Once{at}, Daily{time, days: Vec<Weekday>}, Monthly{day, time}, Every{minutes>=15, anchor} }`.
  - The local `NaiveTime` is resolved per occurrence. A DST gap moves to the next valid instant, and a month end is clamped.
  - Provides `next_after(now)` and `describe()` ("every weekday at 8:00 AM"). Uses chrono only, no new crate.
- **`mod.rs`:** `Schedule { id, title, when, run: Payload::{Say, Notify, Ask{prompt}}, missed: CatchUp|Skip, enabled, next_due, last_run }`.
  - `ScheduleRegistry` writes `<data_dir>/schedules.json`, which also holds `muted_checkins`, check-in history and `{date, tokens}`.
  - At most 20 schedules.
- **Missed runs:** all missed occurrences collapse into one.
  - `CatchUp` (the default) delivers once if at most 4 h late and before the next occurrence, prefixed "Earlier, at 8:00:".
  - `Once` catches up for up to 24 h.
  - `Skip` is the default for `Every`.
  - Advance and save `next_due` *before* delivering, so a crash never double-fires.
- **Events:** `ScheduleEvent::{Due, Ran, Skipped{why}, Changed}`.

### 2. Tool: one `schedule` tool in a new on-demand pack `schedule`
- **Schema:**
  - `action: add|list|change|remove`, `title`, and exactly one of `say|notify|ask`.
  - `at` (reuse `timers::parse_at`), `in_minutes`, `days`, `day_of_month`, `every_minutes`, `missed`, `enabled`, `checkin`.
  - Spec at most 1,000 chars, asserted by a test.
- **Result:** code-written plain words, e.g. `Scheduled "calendar brief": every weekday at 8:00 AM. Next: Friday 8:00 AM.`
- **Safety:**
  - `sensitive_for` is true for add/change/remove, so a tainted turn cannot plant one.
  - `add` with `ask` goes through `ctx.stage_always`, with a spoken, code-built question.
- **Pack wiring:**
  - `packs.rs`: `PACK_NAMES`, `pack_of_tool`, and the blurb "recurring tasks, check-ins: add, change, stop".
  - `PacksConfig.schedule`.
  - Register only when the registry is disk-backed, like `timers.rings()`.
- **Budget:** shorten `set_timer`'s "use the Reminders app" sentence to "repeating or later: load `schedule`".

### 3. What runs
- **`Say` / `Notify`:** zero tokens.
- **`Ask`:** `schedule/runner.rs` runs `run_loop` on the fast profile in the background.
  - It gets its own `ToolRegistry` minus `schedule`, `deep_work`, `coding_agent`, `set_project` and the `ui_*` tools.
  - Limits: 6 rounds, 800 tokens per round, 120 s, `usage_source: "schedule"`, one run at a time.
- **Safety rule:**
  - The runner has an empty `user_text` and a config clone with `agent.trust = false`.
  - It uses a private collecting `ConfirmRegistry`: staged descriptions are kept, the closures are dropped, and nothing staged ever executes.
  - The result says "It needs your OK to: ...". The user says "do it" live, and the normal staging/yes flow runs.
  - The user isn't there? Nothing is approved. The user gets a notification, and the run is not retried.

### 4. Delivery: `app/src/orchestrator/proactive.rs`, `app/src/presence.rs`
- **Gate:** a pure function `decide(urgency, presence, emily_state, quiet_hours, now) -> SpeakNow | Hold | NotifyOnly`, evaluated on the existing 30 s `IDLE_TICK`. The probe is called only while something is due or held.
- **Notification:** always posted at once.
- **Speech:** via `Event::Announce`, only when the machine is Idle (add `Machine::is_idle()`), with these rules:
  - Emily Off, or check-ins muted: notification only.
  - Quiet hours: hold. A schedule whose own time is inside quiet hours still speaks.
  - Another app capturing the mic, display mirrored, or away (HID idle over 10 min, display asleep): hold. Schedules are held up to 2 h and check-ins 30 min, then notification only.
  - Check-ins also wait for 2 min of conversation silence (`Agent::idle_for`).
- **Probe:** a `PresenceProbe` trait with a fake in tests.
  - macOS uses `objc2-core-audio` (`kAudioProcessPropertyIsRunningInput`, excluding our own pid) and `objc2-core-graphics`.
  - Unknown means not busy.
- **Away at run time:** a recurring `Ask` runs only once deliverable, else it is skipped with a notification.
- **Token budget:** `proactive.daily_token_budget = 60000`. When exhausted, skip and notify once that day.
- **Follow-up context:** `ToolRegistry::schedule_note()` (like `job_note`) adds `<emily_said schedule=… id=…>` to the next user turn for 5 min.

### 5. Check-ins: `app/src/checkins.rs` (fixed English sentences, zero tokens)
| Trigger | Fires when | Limit | Default |
|---|---|---|---|
| `tutor_due` | at least 5 reviews due and none practised today, 09:00-21:00 | once a day | on |
| `low_disk` | free space below 10 GB (re-arms above 15 GB) | once per 72 h | on |
| `calendar_soon` | an event starts soon | once per event | off |

- **Plugin hook:** a new default method `Plugin::check_in() -> Option<CheckIn>`, implemented in `plugins/japanese`.
- **Caps:** 3 spoken a day, 90 min apart. Three ignored in a row double that trigger's interval (max 7 days).
- **Config:** `[proactive] enabled, quiet_hours = "22:00-07:30", daily_token_budget, max_checkins_per_day` and `[proactive.checkins] tutor_due, low_disk, calendar_soon`.
- **"Stop doing that":** the `<emily_said>` note carries the id or check-in kind. The model calls `schedule{action:"change", checkin:…, enabled:false}`, and the mute is saved.

### 6. Wiring
- **`runtime.rs`:**
  - `open_schedules`, with disk storage only when `needs.mic`.
  - `Runtime.schedules` and `Reuse.schedules`.
  - The runner is built in `build_agent`.
  - A new `ToolRegistry` constructor takes a registries struct, and the old ones delegate to it.
- **`orchestrator/mod.rs`:**
  - `schedule_events` in the select loop, and `on_schedule_event`.
  - `proactive.poll()` on tick.
  - Re-`set_listener` after a reload.
- **`machine.rs`:** only `is_idle()`.

## Tests
- **Recurrence:** DST, month end, weekdays, wording.
- **Registry** (paused clock, `TempDir`): fire, reload, save-before-deliver, catch up once, skip, collapse.
- **Tool:** round trips, sensitivity, spec size, the pack is listed, and the budget test stays green.
- **Runner** (`ScriptedProvider`): a staged call never executes even with trust on, taint blocks, and the budget skips runs.
- **Gate:** table tests for calls, quiet hours, away, expiry, caps, backoff and mute.
- **Orchestrator:** mirror `a_fired_timer_is_notified_and_announced_in_standby`, plus held-then-spoken with a fake probe.
- **Tutor:** the check-in text is English; `None` when nothing is due.
- **Config:** defaults, and a bad `quiet_hours`.

## Phases
1. **MVP:** recurrence, the registry, the tool and pack (say/notify), wiring via `Announce`, quiet hours and the Emily-state gate, and the `<emily_said>` note.
2. The presence probe and hold queue, then the `Ask` runner, budget and needs-OK.
3. Check-ins, caps, backoff and mute.
4. `calendar_soon`, a one-yes adoption of a staged batch, and the Settings UI.

## Constraints
- **Tests:** no sound or mic (use a fake notifier, probe and runner). Tests never touch real data or the config file.
- **Build:** `CARGO_INCREMENTAL=0`.
- **Tutor text:** English only.
- **Hands off:**
  - `app/src/gui/settings*`;
  - the stray `*.orig` / `mod.rs-E` files.
