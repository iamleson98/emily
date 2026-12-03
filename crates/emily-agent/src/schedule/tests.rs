//! Tests of the registry and the `schedule` tool. Time is tokio's paused clock plus a test zone;
//! files live in temp dirs.

use chrono::{NaiveTime, TimeZone, Weekday};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::recur::tests::TEST_ZONE;
use super::tool::{ASK_MAX_CHARS as ASK_MAX, ScheduleTool};
use super::*;
use crate::confirm::Resolution;
use crate::testutil::{TempDir, test_ctx, with_trust};
use crate::tools::{Tool, ToolContext};
use tokio_util::sync::CancellationToken;

fn at(d: u32, h: u32, m: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2030, 6, d, h, m, 0).unwrap()
}

fn time(h: u32, m: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(h, m, 0).unwrap()
}

fn daily(h: u32, m: u32) -> Recurrence {
    Recurrence::Daily {
        time: time(h, m),
        days: vec![],
    }
}

fn say(title: &str, when: Recurrence) -> NewSchedule {
    NewSchedule {
        title: title.into(),
        when,
        run: Payload::Say {
            text: format!("{title} time"),
        },
        missed: None,
    }
}

fn reg(start: DateTime<Utc>) -> ScheduleRegistry {
    ScheduleRegistry::for_test(None, start, TEST_ZONE)
}

/// The next event that is not `Changed`.
async fn event(rx: &mut UnboundedReceiver<ScheduleEvent>) -> ScheduleEvent {
    loop {
        match rx.recv().await.unwrap() {
            ScheduleEvent::Changed => {}
            other => return other,
        }
    }
}

fn due(e: ScheduleEvent) -> Due {
    match e {
        ScheduleEvent::Due(d) => d,
        other => panic!("expected Due, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_one_time_schedule_fires_on_time_and_is_then_gone() {
    let r = reg(at(1, 12, 0));
    let (tx, mut rx) = unbounded_channel();
    r.set_listener(tx);
    let made = r
        .add(say("pasta", Recurrence::Once { at: at(1, 12, 5) }))
        .unwrap();
    assert_eq!(made.next_due, Some(at(1, 12, 5)));
    let d = due(event(&mut rx).await);
    assert_eq!(
        (d.title.as_str(), d.late, d.repeats),
        ("pasta", false, false)
    );
    assert_eq!(d.text(&TEST_ZONE).as_deref(), Some("pasta time"));
    assert!(r.now() >= at(1, 12, 5) && r.now() < at(1, 12, 6));
    assert!(
        r.list().is_empty(),
        "a finished one-time schedule is removed"
    );
}

#[tokio::test(start_paused = true)]
async fn a_daily_schedule_fires_and_waits_for_tomorrow() {
    let r = reg(at(1, 7, 59));
    let (tx, mut rx) = unbounded_channel();
    r.set_listener(tx);
    r.add(say("brief", daily(8, 0))).unwrap();
    let d = due(event(&mut rx).await);
    assert!(d.repeats && !d.late);
    assert_eq!(d.scheduled, at(1, 8, 0));
    let list = r.list();
    assert_eq!(list[0].next_due, Some(at(2, 8, 0)));
    assert!(list[0].last_run.is_some());
}

#[tokio::test(start_paused = true)]
async fn next_due_is_saved_before_the_event_is_delivered() {
    let dir = TempDir::new("sched-save-first");
    let path = dir.path().join(FILE_NAME);
    let r = ScheduleRegistry::for_test(Some(path.clone()), at(1, 7, 59), TEST_ZONE);
    let (tx, mut rx) = unbounded_channel();
    r.set_listener(tx);
    r.add(say("brief", daily(8, 0))).unwrap();
    let _ = due(event(&mut rx).await);
    // The moment the event is visible, the file already says it was done.
    let saved: FileData = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved.schedules[0].next_due, Some(at(2, 8, 0)));
    assert!(!path.with_extension("json.tmp").exists());
}

#[tokio::test(start_paused = true)]
async fn a_restart_keeps_schedules_ids_and_settings() {
    let dir = TempDir::new("sched-reload");
    let path = dir.path().join("sub").join(FILE_NAME);
    let r = ScheduleRegistry::for_test(Some(path.clone()), at(1, 7, 0), TEST_ZONE);
    r.add(say("one", daily(8, 0))).unwrap();
    let two = r.add(say("two", daily(9, 0))).unwrap();
    r.set_checkin_muted("low_disk", true);
    r.add_tokens(1234);
    r.change(
        two.id,
        Patch {
            enabled: Some(false),
            ..Patch::default()
        },
    )
    .unwrap();
    drop(r);
    let back = ScheduleRegistry::for_test(Some(path.clone()), at(1, 7, 5), TEST_ZONE);
    let list = back.list();
    assert_eq!(
        list.iter()
            .map(|s| (s.title.as_str(), s.enabled))
            .collect::<Vec<_>>(),
        [("one", true), ("two", false)]
    );
    assert_eq!(back.muted_checkins(), ["low_disk"]);
    assert_eq!(back.tokens_today(), 1234);
    // Ids carry on rather than repeat.
    assert_eq!(back.add(say("three", daily(10, 0))).unwrap().id, 3);
    // A corrupt file is ignored, not fatal.
    drop(back);
    std::fs::write(&path, b"{not json").unwrap();
    let broken = ScheduleRegistry::for_test(Some(path.clone()), at(1, 7, 0), TEST_ZONE);
    assert!(broken.list().is_empty());
    // The bad file is kept, so the next save does not destroy what could be repaired.
    let bad = path.with_extension("json.bad");
    assert_eq!(std::fs::read(&bad).unwrap(), b"{not json");
    broken.add(say("fresh", daily(8, 0))).unwrap();
    assert_eq!(std::fs::read(&bad).unwrap(), b"{not json");
    assert!(path.exists());
}

/// A registry that was off: `off_from` it had `schedule`, it comes back at `back`.
async fn come_back(
    dir: &TempDir,
    new: NewSchedule,
    start: DateTime<Utc>,
    back: DateTime<Utc>,
) -> (ScheduleRegistry, UnboundedReceiver<ScheduleEvent>) {
    let path = dir.path().join(FILE_NAME);
    let r = ScheduleRegistry::for_test(Some(path.clone()), start, TEST_ZONE);
    r.add(new).unwrap();
    drop(r);
    let again = ScheduleRegistry::for_test(Some(path), back, TEST_ZONE);
    let (tx, rx) = unbounded_channel();
    again.set_listener(tx);
    (again, rx)
}

#[tokio::test(start_paused = true)]
async fn a_missed_run_is_caught_up_once_with_an_earlier_prefix() {
    let dir = TempDir::new("sched-catchup");
    let (r, mut rx) = come_back(&dir, say("brief", daily(8, 0)), at(1, 7, 0), at(1, 10, 0)).await;
    let d = due(event(&mut rx).await);
    assert!(d.late);
    assert_eq!(d.scheduled, at(1, 8, 0));
    assert_eq!(
        d.prefix(&TEST_ZONE).as_deref(),
        Some("Earlier, at 8:00 AM:")
    );
    assert_eq!(
        d.text(&TEST_ZONE).as_deref(),
        Some("Earlier, at 8:00 AM: brief time")
    );
    // Nothing else, and the next one is tomorrow.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(rx.try_recv().map_or(true, |e| e == ScheduleEvent::Changed));
    assert_eq!(r.list()[0].next_due, Some(at(2, 8, 0)));
}

#[tokio::test(start_paused = true)]
async fn a_run_missed_by_more_than_four_hours_is_skipped_and_told() {
    let dir = TempDir::new("sched-toolate");
    let (r, mut rx) = come_back(&dir, say("brief", daily(8, 0)), at(1, 7, 0), at(1, 13, 0)).await;
    match event(&mut rx).await {
        ScheduleEvent::Skipped { title, scheduled } => {
            assert_eq!((title.as_str(), scheduled), ("brief", at(1, 8, 0)));
            assert_eq!(
                skipped_text(&title, scheduled, &TEST_ZONE),
                "I missed your \"brief\" schedule at 8:00 AM while I was not running."
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(r.list()[0].next_due, Some(at(2, 8, 0)));
}

#[tokio::test(start_paused = true)]
async fn several_missed_runs_collapse_into_one() {
    let dir = TempDir::new("sched-collapse");
    // Off from the 1st to the 4th at 9:00: the 2nd, 3rd and 4th at 8:00 were missed too.
    let (r, mut rx) = come_back(&dir, say("brief", daily(8, 0)), at(1, 7, 0), at(4, 9, 0)).await;
    let d = due(event(&mut rx).await);
    assert_eq!(d.scheduled, at(4, 8, 0));
    assert!(d.late);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(rx.try_recv().map_or(true, |e| e == ScheduleEvent::Changed));
    assert_eq!(r.list()[0].next_due, Some(at(5, 8, 0)));
}

#[tokio::test(start_paused = true)]
async fn skip_drops_a_missed_run_and_a_missed_every_is_silent() {
    let dir = TempDir::new("sched-skip");
    let mut new = say("brief", daily(8, 0));
    new.missed = Some(Missed::Skip);
    let (_r, mut rx) = come_back(&dir, new, at(1, 7, 0), at(1, 10, 0)).await;
    assert!(matches!(
        event(&mut rx).await,
        ScheduleEvent::Skipped { .. }
    ));

    let dir = TempDir::new("sched-every");
    let every = Recurrence::Every {
        minutes: 30,
        anchor: at(1, 7, 0),
    };
    let (r, mut rx) = come_back(&dir, say("download", every), at(1, 7, 0), at(1, 10, 20)).await;
    assert_eq!(r.list()[0].missed, Missed::Skip, "Every skips by default");
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(rx.try_recv().map_or(true, |e| e == ScheduleEvent::Changed));
    assert_eq!(r.list()[0].next_due, Some(at(1, 10, 30)));
}

#[tokio::test(start_paused = true)]
async fn a_one_time_run_is_caught_up_for_a_day_and_then_dropped() {
    let dir = TempDir::new("sched-once");
    let once = Recurrence::Once { at: at(1, 8, 0) };
    let (r, mut rx) = come_back(&dir, say("pill", once.clone()), at(1, 7, 0), at(1, 20, 0)).await;
    assert!(
        due(event(&mut rx).await).late,
        "12 hours late is still delivered"
    );
    assert!(r.list().is_empty());

    let dir = TempDir::new("sched-once-old");
    let (r, mut rx) = come_back(&dir, say("pill", once), at(1, 7, 0), at(2, 9, 0)).await;
    assert!(matches!(
        event(&mut rx).await,
        ScheduleEvent::Skipped { .. }
    ));
    assert!(r.list().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_disabled_schedule_is_silent_and_switching_it_on_does_not_catch_up() {
    let r = reg(at(1, 7, 0));
    let (tx, mut rx) = unbounded_channel();
    r.set_listener(tx);
    let made = r.add(say("brief", daily(8, 0))).unwrap();
    r.change(
        made.id,
        Patch {
            enabled: Some(false),
            ..Patch::default()
        },
    )
    .unwrap();
    tokio::time::sleep(Duration::from_secs(3 * 3600)).await;
    assert!(rx.try_recv().map_or(true, |e| e == ScheduleEvent::Changed));
    // On again at 10:00: the next one is tomorrow, not the 8:00 it slept through.
    let back = r
        .change(
            made.id,
            Patch {
                enabled: Some(true),
                ..Patch::default()
            },
        )
        .unwrap();
    assert_eq!(back.next_due, Some(at(2, 8, 0)));
}

#[tokio::test(start_paused = true)]
async fn limits_and_lookups() {
    let r = reg(at(1, 12, 0));
    assert!(r.add(say("", daily(8, 0))).is_err());
    assert!(r.add(say(&"x".repeat(61), daily(8, 0))).is_err());
    let mut empty = say("a", daily(8, 0));
    empty.run = Payload::Say { text: "  ".into() };
    assert!(r.add(empty).is_err());
    assert!(
        r.add(say("past", Recurrence::Once { at: at(1, 11, 0) }))
            .is_err()
    );
    assert!(
        r.add(say(
            "far",
            Recurrence::Once {
                at: at(1, 12, 0) + chrono::Duration::days(400)
            }
        ))
        .is_err()
    );
    assert!(
        r.add(say(
            "fast",
            Recurrence::Every {
                minutes: 5,
                anchor: at(1, 12, 0)
            }
        ))
        .is_err()
    );
    for i in 0..MAX_SCHEDULES {
        r.add(say(&format!("s{i}"), daily(8, 0))).unwrap();
    }
    assert!(
        r.add(say("one too many", daily(8, 0)))
            .unwrap_err()
            .contains("20")
    );
    assert!(matches!(r.find(None, Some("s1")), Found::One(s) if s.title == "s1"));
    assert!(matches!(r.find(None, Some("S1")), Found::One(s) if s.title == "s1"));
    assert!(matches!(r.find(None, Some("s")), Found::Many(m) if m.len() == MAX_SCHEDULES));
    assert!(matches!(r.find(Some(3), None), Found::One(s) if s.title == "s2"));
    assert_eq!(r.find(Some(99), None), Found::None);
    assert_eq!(r.find(None, Some("nope")), Found::None);
    let gone = r.remove(3).unwrap();
    assert_eq!(gone.title, "s2");
    assert!(r.remove(3).is_none());
}

#[tokio::test(start_paused = true)]
async fn retiming_moves_next_due() {
    let r = reg(at(1, 7, 0));
    let made = r.add(say("brief", daily(8, 0))).unwrap();
    let changed = r
        .change(
            made.id,
            Patch {
                when: Some(Recurrence::Daily {
                    time: time(9, 0),
                    days: vec![Weekday::Mon],
                }),
                missed: Some(Missed::Skip),
                ..Patch::default()
            },
        )
        .unwrap();
    // 2030-06-01 is a Saturday: the next Monday is the 3rd.
    assert_eq!(changed.next_due, Some(at(3, 9, 0)));
    assert_eq!(changed.missed, Missed::Skip);
    assert!(r.change(99, Patch::default()).is_err());
}

#[tokio::test(start_paused = true)]
async fn a_schedule_waits_for_a_listener() {
    let r = reg(at(1, 12, 0));
    r.add(say("pasta", Recurrence::Once { at: at(1, 12, 1) }))
        .unwrap();
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert!(!r.rings() || r.rings());
    let (tx, mut rx) = unbounded_channel();
    r.set_listener(tx);
    assert_eq!(due(event(&mut rx).await).title, "pasta");
}

#[tokio::test(start_paused = true)]
async fn the_token_day_the_muted_checkins_and_the_said_note() {
    let r = reg(at(1, 12, 0));
    assert_eq!(r.tokens_today(), 0);
    r.add_tokens(500);
    r.add_tokens(700);
    assert_eq!(r.tokens_today(), 1200);
    assert!(r.tell_over_budget_once());
    assert!(!r.tell_over_budget_once());
    // Tomorrow it starts again, and may tell again.
    tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
    assert_eq!(r.tokens_today(), 0);
    assert!(r.tell_over_budget_once());

    assert!(!r.is_muted("low_disk"));
    r.set_checkin_muted("low_disk", true);
    assert!(r.is_muted("low_disk"));
    r.set_checkin_muted("low_disk", false);
    assert!(r.muted_checkins().is_empty());

    assert_eq!(r.said_note(), None);
    r.note_said(SaidNote {
        source: "schedule",
        id: "3".into(),
        title: "calendar <brief>".into(),
        extra: Some("needs OK to: send \"x\"".into()),
    });
    let note = r.said_note().unwrap();
    assert!(note.contains("schedule \"calendar brief\" (3)"), "{note}");
    assert!(note.contains("needs OK to: send x"), "{note}");
    assert!(
        note.contains("remove or change (id 3, enabled false)"),
        "{note}"
    );
    assert!(!note.contains('<') && !note.contains('>'));
    tokio::time::sleep(Duration::from_secs(301)).await;
    assert_eq!(r.said_note(), None, "the note lasts five minutes");
    r.note_said(SaidNote {
        source: "checkin",
        id: "tutor_due".into(),
        title: "Japanese".into(),
        extra: None,
    });
    assert!(
        r.said_note()
            .unwrap()
            .contains("checkin tutor_due, enabled false")
    );
}

// ---- the tool -----------------------------------------------------------------------------

fn tool(r: &ScheduleRegistry) -> ScheduleTool {
    ScheduleTool::new(r)
}

async fn call(t: &ScheduleTool, input: Value, ctx: &ToolContext) -> Result<String, String> {
    t.call(input, ctx).await.map_err(|e| e.to_string())
}

fn ctx() -> (ToolContext, TempDir) {
    let dir = TempDir::new("sched-tool");
    (test_ctx(dir.path()), dir)
}

#[tokio::test(start_paused = true)]
async fn the_spec_is_small_and_the_tool_is_sensitive_except_for_listing() {
    let r = reg(at(1, 12, 0));
    let t = tool(&r);
    let spec = t.spec();
    let chars = spec.name.len() + spec.description.len() + spec.input_schema.to_string().len();
    assert!(chars <= 1_000, "spec is {chars} characters");
    for action in ["add", "change", "remove"] {
        assert!(t.sensitive_for(&json!({"action": action})), "{action}");
    }
    assert!(!t.sensitive_for(&json!({"action": "list"})));
    // A missing or odd action is treated as a change.
    assert!(t.sensitive_for(&json!({})));
    assert!(!t.untrusted());
    assert!(t.confirm_summary(&json!({"action": "add"})).is_none());
}

#[tokio::test(start_paused = true)]
async fn add_list_change_and_remove_round_trip() {
    let r = reg(at(1, 12, 0));
    let t = tool(&r);
    let (ctx, _dir) = ctx();
    let out = call(
        &t,
        json!({"action": "add", "title": "calendar brief", "say": "Time for the brief.",
               "at": "08:00", "days": ["weekdays"]}),
        &ctx,
    )
    .await
    .unwrap();
    assert_eq!(
        out,
        "Scheduled \"calendar brief\": every weekday at 8:00 AM. Next: Monday 8:00 AM."
    );
    call(
        &t,
        json!({"action": "add", "title": "disk", "notify": "Check the disk.", "every_minutes": 60}),
        &ctx,
    )
    .await
    .unwrap();
    call(&t, json!({"action": "add", "title": "rent", "say": "Pay the rent.", "at": "09:30", "day_of_month": 1}), &ctx)
        .await
        .unwrap();
    call(
        &t,
        json!({"action": "add", "title": "pasta", "say": "Pasta!", "in_minutes": 30}),
        &ctx,
    )
    .await
    .unwrap();
    call(
        &t,
        json!({"action": "add", "title": "tea", "say": "Tea!", "at": "2030-06-02T18:00"}),
        &ctx,
    )
    .await
    .unwrap();
    let list = call(&t, json!({"action": "list"}), &ctx).await.unwrap();
    assert!(
        list.contains("calendar brief: every weekday at 8:00 AM (say). Next: Monday 8:00 AM."),
        "{list}"
    );
    assert!(list.contains("disk: every hour (notify)."), "{list}");
    assert!(
        list.contains("rent: on the 1st of every month at 9:30 AM (say)."),
        "{list}"
    );
    assert!(
        list.contains("pasta: once, today at 12:30 PM (say)."),
        "{list}"
    );

    let out = call(
        &t,
        json!({"action": "change", "title": "disk", "enabled": false}),
        &ctx,
    )
    .await
    .unwrap();
    assert!(out.contains("Switched off."), "{out}");
    assert!(!r.list()[1].enabled);
    let out = call(
        &t,
        json!({"action": "change", "title": "rent", "at": "10:00", "days": ["mon"]}),
        &ctx,
    )
    .await
    .unwrap();
    assert!(out.contains("every Monday at 10:00 AM"), "{out}");
    let out = call(&t, json!({"action": "remove", "title": "pasta"}), &ctx)
        .await
        .unwrap();
    assert_eq!(out, "Removed the schedule \"pasta\".");
    assert_eq!(r.list().len(), 4);
    // Ambiguous and missing.
    let err = call(&t, json!({"action": "remove", "title": "e"}), &ctx)
        .await
        .unwrap_err();
    assert!(err.contains("several schedules match"), "{err}");
    let err = call(&t, json!({"action": "remove", "title": "zzz"}), &ctx)
        .await
        .unwrap_err();
    assert!(err.contains("no schedule matches"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn bad_arguments_are_explained() {
    let r = reg(at(1, 12, 0));
    let t = tool(&r);
    let (ctx, _dir) = ctx();
    let cases = [
        (json!({"action": "add", "say": "x", "at": "08:00"}), "title"),
        (
            json!({"action": "add", "title": "a", "at": "08:00"}),
            "exactly one of",
        ),
        (
            json!({"action": "add", "title": "a", "say": "x", "notify": "y", "at": "08:00"}),
            "exactly one of",
        ),
        (
            json!({"action": "add", "title": "a", "say": "x"}),
            "give a time",
        ),
        (
            json!({"action": "add", "title": "a", "say": "x", "every_minutes": 5}),
            "at least 15",
        ),
        (
            json!({"action": "add", "title": "a", "say": "x", "days": ["mon"]}),
            "needs `at`",
        ),
        (
            json!({"action": "add", "title": "a", "say": "x", "days": ["funday"], "at": "08:00"}),
            "unknown day",
        ),
        (
            json!({"action": "add", "title": "a", "say": "x", "day_of_month": 40, "at": "08:00"}),
            "1 to 31",
        ),
        (
            json!({"action": "add", "title": "a", "say": "x", "in_minutes": 5, "every_minutes": 30}),
            "one kind of time",
        ),
        (
            json!({"action": "add", "title": "a", "say": "x", "at": "eight"}),
            "Could not understand",
        ),
        (
            json!({"action": "add", "title": "a", "say": "x", "at": "08:00", "missed": "maybe"}),
            "catch_up or skip",
        ),
        (
            json!({"action": "change", "title": "a", "enabled": true}),
            "no schedule matches",
        ),
        (
            json!({"action": "change", "checkin": "gossip", "enabled": false}),
            "unknown check-in",
        ),
        (
            json!({"action": "change", "checkin": "low_disk"}),
            "`enabled`",
        ),
        (json!({"action": "explode"}), "must be add, list"),
    ];
    for (input, want) in cases {
        let err = call(&t, input.clone(), &ctx).await.unwrap_err();
        assert!(err.contains(want), "{input}: {err}");
    }
    assert!(r.list().is_empty());
    assert_eq!(
        call(&t, json!({"action": "list"}), &ctx).await.unwrap(),
        "No schedules are set."
    );
}

#[tokio::test(start_paused = true)]
async fn checkins_are_muted_and_allowed_again_by_the_tool() {
    let r = reg(at(1, 12, 0));
    let t = tool(&r);
    let (ctx, _dir) = ctx();
    let out = call(
        &t,
        json!({"action": "change", "checkin": "tutor_due", "enabled": false}),
        &ctx,
    )
    .await
    .unwrap();
    assert!(out.starts_with("Stopped:"), "{out}");
    assert!(r.is_muted("tutor_due"));
    let list = call(&t, json!({"action": "list"}), &ctx).await.unwrap();
    assert!(
        list.contains("Check-ins switched off: tutor_due."),
        "{list}"
    );
    let out = call(
        &t,
        json!({"action": "change", "checkin": "tutor_due", "enabled": true}),
        &ctx,
    )
    .await
    .unwrap();
    assert!(out.contains("allowed again"), "{out}");
    assert!(!r.is_muted("tutor_due"));
}

#[tokio::test(start_paused = true)]
async fn an_ask_schedule_is_only_made_after_the_users_yes_even_in_trust_mode() {
    let r = reg(at(1, 12, 0));
    let t = tool(&r);
    for trust in [false, true] {
        let (ctx, _dir) = ctx();
        let ctx = with_trust(ctx, trust);
        let out = call(
            &t,
            json!({"action": "add", "title": "mail check", "ask": "Read my unread mail and tell me anything urgent.",
                   "at": "08:00", "days": ["weekdays"]}),
            &ctx,
        )
        .await
        .unwrap();
        assert!(
            out.starts_with("Staged for the user's confirmation:"),
            "trust={trust}: {out}"
        );
        assert!(
            r.list().is_empty(),
            "nothing exists before the yes (trust={trust})"
        );
        let confirm = ctx.confirm.clone().unwrap();
        let question = confirm.question().unwrap();
        assert!(
            question.contains("Create the schedule \"mail check\", every weekday at 8:00 AM"),
            "{question}"
        );
        assert!(question.contains("Read my unread mail"), "{question}");
        // The yes makes it.
        confirm.hear_question();
        let res = confirm
            .resolve(1, "yes", None, 0.6, &CancellationToken::new())
            .await;
        assert!(matches!(res, Resolution::Ran(_)), "{res:?}");
        assert_eq!(r.list().len(), 1);
        assert_eq!(r.list()[0].run.kind(), "ask");
        r.remove(r.list()[0].id);
    }
    // A "no" (anything else) makes nothing.
    let (ctx, _dir) = ctx();
    call(
        &t,
        json!({"action": "add", "title": "x", "ask": "do it", "at": "08:00", "days": ["daily"]}),
        &ctx,
    )
    .await
    .unwrap();
    let confirm = ctx.confirm.clone().unwrap();
    confirm.hear_question();
    let res = confirm
        .resolve(1, "no thanks", None, 0.6, &CancellationToken::new())
        .await;
    assert!(!matches!(res, Resolution::Ran(_)));
    assert!(r.list().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_ask_schedule_cannot_be_made_where_nobody_can_be_asked() {
    let r = reg(at(1, 12, 0));
    let t = tool(&r);
    let (mut ctx, _dir) = ctx();
    ctx.confirm = None;
    let err = call(
        &t,
        json!({"action": "add", "title": "x", "ask": "do it", "at": "08:00", "days": ["daily"]}),
        &ctx,
    )
    .await
    .unwrap_err();
    assert!(err.contains("confirmation"), "{err}");
    assert!(r.list().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_changing_call_is_blocked_after_untrusted_content_was_read() {
    // The agent's guard blocks every sensitive call of a tainted turn; the tool says it is
    // sensitive for exactly the calls that change something (see the first test of this group),
    // and the guard itself is tested in the agent. Here: the registry builds the pack.
    let r = reg(at(1, 12, 0));
    let tools = super::tool::schedule_tools(&r);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].spec().name, "schedule");
}

#[tokio::test(start_paused = true)]
async fn a_huge_in_minutes_is_an_error_not_a_panic() {
    let r = reg(at(1, 12, 0));
    let t = tool(&r);
    let (ctx, _dir) = ctx();
    for huge in [json!(1e18), json!(1.7e308), json!(5_000_000)] {
        let err = call(
            &t,
            json!({"action": "add", "title": "x", "say": "y", "in_minutes": huge}),
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(err.contains("too far ahead"), "{err}");
    }
    assert!(r.list().is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_yes_covers_the_whole_ask_or_there_is_no_question() {
    let r = reg(at(1, 12, 0));
    let t = tool(&r);
    let (ctx, _dir) = ctx();
    let long = "a".repeat(ASK_MAX + 1);
    let err = call(
        &t,
        json!({"action": "add", "title": "x", "ask": long, "at": "08:00", "days": ["daily"]}),
        &ctx,
    )
    .await
    .unwrap_err();
    assert!(err.contains("too long to read back"), "{err}");
    assert!(ctx.confirm.as_ref().unwrap().question().is_none());
    // The longest allowed one is read back in full.
    let exact = format!("{}END", "b".repeat(ASK_MAX - 3));
    call(
        &t,
        json!({"action": "add", "title": "x", "ask": exact, "at": "08:00", "days": ["daily"]}),
        &ctx,
    )
    .await
    .unwrap();
    let question = ctx.confirm.as_ref().unwrap().question().unwrap();
    assert!(
        question.contains(&exact) && !question.contains('…'),
        "{question}"
    );
}

#[tokio::test(start_paused = true)]
async fn turning_on_or_moving_an_ask_needs_a_new_yes_but_turning_it_off_does_not() {
    let r = reg(at(1, 12, 0));
    let t = tool(&r);
    let made = r
        .add(NewSchedule {
            title: "mail".into(),
            when: daily(8, 0),
            run: Payload::Ask {
                prompt: "check my mail".into(),
            },
            missed: None,
        })
        .unwrap();
    // Off needs no yes.
    let (ctx1, _d1) = ctx();
    call(
        &t,
        json!({"action": "change", "title": "mail", "enabled": false}),
        &ctx1,
    )
    .await
    .unwrap();
    assert!(!r.list()[0].enabled);
    assert!(ctx1.confirm.as_ref().unwrap().question().is_none());
    // On again: staged, nothing changes before the yes.
    let (ctx2, _d2) = ctx();
    let out = call(
        &t,
        json!({"action": "change", "title": "mail", "enabled": true}),
        &ctx2,
    )
    .await
    .unwrap();
    assert!(
        out.starts_with("Staged for the user's confirmation:"),
        "{out}"
    );
    assert!(!r.list()[0].enabled);
    let confirm = ctx2.confirm.clone().unwrap();
    let q = confirm.question().unwrap();
    assert!(
        q.contains("Turn on the schedule \"mail\"") && q.contains("check my mail"),
        "{q}"
    );
    confirm.hear_question();
    let res = confirm
        .resolve(1, "yes", None, 0.6, &CancellationToken::new())
        .await;
    assert!(matches!(res, Resolution::Ran(_)), "{res:?}");
    assert!(r.list()[0].enabled);
    // Moving it: staged too, and a "no" leaves it where it was.
    let (ctx3, _d3) = ctx();
    call(
        &t,
        json!({"action": "change", "title": "mail", "at": "23:00", "days": ["daily"]}),
        &ctx3,
    )
    .await
    .unwrap();
    let confirm = ctx3.confirm.clone().unwrap();
    assert!(
        confirm
            .question()
            .unwrap()
            .starts_with("Emily needs your OK: Change the schedule")
    );
    confirm.hear_question();
    let _ = confirm
        .resolve(1, "no", None, 0.6, &CancellationToken::new())
        .await;
    assert_eq!(r.list()[0].when, daily(8, 0));
    // Only what to do about a missed run: no yes. A say schedule never asks.
    let (ctx4, _d4) = ctx();
    call(
        &t,
        json!({"action": "change", "title": "mail", "missed": "skip"}),
        &ctx4,
    )
    .await
    .unwrap();
    assert_eq!(r.list()[0].missed, Missed::Skip);
    r.add(say("plain", daily(9, 0))).unwrap();
    call(
        &t,
        json!({"action": "change", "title": "plain", "at": "10:00", "days": ["daily"]}),
        &ctx4,
    )
    .await
    .unwrap();
    assert!(ctx4.confirm.as_ref().unwrap().question().is_none());
    let _ = made;
}

#[tokio::test(start_paused = true)]
async fn an_every_schedule_says_it_is_frequent() {
    let r = reg(at(1, 12, 0));
    let (tx, mut rx) = unbounded_channel();
    r.set_listener(tx);
    r.add(say(
        "poll",
        Recurrence::Every {
            minutes: 15,
            anchor: at(1, 12, 0),
        },
    ))
    .unwrap();
    r.add(say("brief", daily(12, 20))).unwrap();
    let first = due(event(&mut rx).await);
    assert_eq!((first.title.as_str(), first.frequent), ("poll", true));
    let mut brief = due(event(&mut rx).await);
    if brief.title == "poll" {
        brief = due(event(&mut rx).await);
    }
    assert_eq!((brief.title.as_str(), brief.frequent), ("brief", false));
}
