//! When Emily may speak first.
//!
//! A schedule that came due, an `ask` run's result and a check-in are not spoken at once: they
//! wait in [`Proactive`] until [`decide`] says the moment is right, and are dropped to a plain
//! notification when it never is. The gate is a pure function of what is known now, so the
//! rules are tested as a table. The presence probe is read only while something waits.
//!
//! The rules, in order:
//!
//! 1. Waiting too long (a schedule 2 hours, a check-in 30 minutes) or Emily switched off: no
//!    speech, notification only. (The notification of a schedule was posted when it came due.)
//! 2. Quiet hours: wait. A schedule whose own time is inside the quiet hours still speaks.
//! 3. The user is away or busy (a call, a presentation): wait.
//! 4. Emily is in a conversation, or has a question waiting for a yes: wait.
//! 5. A check-in also waits for two minutes of conversation silence.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::NaiveTime;
use emily_agent::SaidNote;
use emily_core::config::in_quiet_window;

use crate::presence::{Presence, PresenceProbe};

/// A schedule waits this long for a good moment.
pub const SCHEDULE_HOLD: Duration = Duration::from_secs(2 * 3600);
/// A check-in waits this long.
pub const CHECKIN_HOLD: Duration = Duration::from_secs(30 * 60);
/// A check-in waits for this much quiet after the last conversation.
pub const CHECKIN_SILENCE: Duration = Duration::from_secs(2 * 60);
/// Most things waiting at once; the oldest is dropped beyond this.
pub const MAX_HELD: usize = 10;
/// A conversation this recent counts as the user being here, even when the keyboard and mouse
/// have been quiet (voice-only use).
pub const RECENT_CONVERSATION: Duration = Duration::from_secs(10 * 60);
/// A check-in nobody answered within this long counts as ignored.
pub const IGNORED_AFTER: Duration = Duration::from_secs(10 * 60);

/// What is waiting to be said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    /// The user asked for it at this time.
    Schedule,
    /// Emily's own idea.
    CheckIn,
}

/// Emily's side of the moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmilyState {
    /// Switched off: she says nothing unprompted.
    Off,
    /// In a conversation, speaking, or a question waits for the user's yes.
    Busy,
    /// Standing by. `silent_for`: how long since the conversation last did anything
    /// (`None`: there is no conversation).
    Idle {
        /// Time since the last turn.
        silent_for: Option<Duration>,
    },
}

/// Everything the gate looks at besides how long the thing has waited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    /// Is the user here and free?
    pub presence: Presence,
    /// Emily.
    pub emily: EmilyState,
    /// It is quiet hours now.
    pub quiet_now: bool,
    /// The schedule's own time is inside the quiet hours (the user chose it).
    pub own_time_quiet: bool,
}

/// What to do with something that waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Say it now.
    SpeakNow,
    /// Not now: ask again at the next tick.
    Hold,
    /// Never aloud: a notification is all it gets.
    NotifyOnly,
}

/// The gate (see the module docs for the rules).
pub fn decide(urgency: Urgency, held_for: Duration, f: &Facts) -> Decision {
    let limit = match urgency {
        Urgency::Schedule => SCHEDULE_HOLD,
        Urgency::CheckIn => CHECKIN_HOLD,
    };
    if held_for > limit || f.emily == EmilyState::Off {
        return Decision::NotifyOnly;
    }
    if f.quiet_now && !(urgency == Urgency::Schedule && f.own_time_quiet) {
        return Decision::Hold;
    }
    if f.presence != Presence::Here {
        return Decision::Hold;
    }
    match f.emily {
        EmilyState::Busy | EmilyState::Off => Decision::Hold,
        EmilyState::Idle { silent_for } => {
            if urgency == Urgency::CheckIn && silent_for.is_some_and(|d| d < CHECKIN_SILENCE) {
                Decision::Hold
            } else {
                Decision::SpeakNow
            }
        }
    }
}

/// Something waiting for a good moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Held {
    /// What it is.
    pub what: What,
    /// When it started waiting.
    pub since: Instant,
    /// The schedule's own time is inside the quiet hours.
    pub own_time_quiet: bool,
}

/// What waits.
#[derive(Debug, Clone, PartialEq)]
pub enum What {
    /// A sentence to say.
    Say {
        /// The sentence.
        text: String,
        /// What the model is told about it for the next minutes.
        note: SaidNote,
        /// A check-in of this kind (else it came from a schedule).
        checkin: Option<String>,
    },
    /// An `ask` schedule to run (its result is spoken afterwards).
    Ask {
        /// The schedule's number.
        id: u64,
        /// Its name.
        title: String,
        /// The request.
        prompt: String,
    },
}

impl What {
    /// What it is about: a newer item with the same key replaces an older one.
    fn key(&self) -> String {
        match self {
            Self::Say {
                checkin: Some(kind),
                ..
            } => format!("checkin:{kind}"),
            Self::Say { note, .. } => format!("{}:{}", note.source, note.id),
            Self::Ask { id, .. } => format!("schedule:{id}"),
        }
    }

    fn urgency(&self) -> Urgency {
        match self {
            Self::Say {
                checkin: Some(_), ..
            } => Urgency::CheckIn,
            _ => Urgency::Schedule,
        }
    }
}

/// What the orchestrator should do after a poll.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    /// Say it (and remember it for the model's next message).
    Speak {
        /// The sentence.
        text: String,
        /// The note for the model.
        note: SaidNote,
        /// The check-in kind, when it is one.
        checkin: Option<String>,
    },
    /// Post this notification (something that will not be spoken).
    Notify {
        /// The text.
        text: String,
        /// The check-in kind when it is one: it counts as made (so it is not made again at
        /// once).
        checkin: Option<String>,
    },
    /// Run this `ask` schedule now.
    RunAsk {
        /// The schedule's number.
        id: u64,
        /// Its name.
        title: String,
        /// The request.
        prompt: String,
        /// The schedule's own time is inside the quiet hours (so is its result's speech).
        own_time_quiet: bool,
    },
}

/// The state of the hold queue and of the last check-in.
pub struct Proactive {
    held: Vec<Held>,
    probe: Arc<dyn PresenceProbe>,
    running_ask: bool,
    /// The last spoken check-in and when, until it is answered or counted as ignored.
    pending_checkin: Option<(String, Instant)>,
}

/// What a poll looks at.
#[derive(Debug, Clone, Copy)]
pub struct Env {
    /// Now.
    pub now: Instant,
    /// The local time of day.
    pub time: NaiveTime,
    /// The quiet hours.
    pub quiet: Option<(NaiveTime, NaiveTime)>,
    /// Emily.
    pub emily: EmilyState,
}

impl Proactive {
    /// A queue that asks `probe` about the user.
    pub fn new(probe: Arc<dyn PresenceProbe>) -> Self {
        Self {
            held: Vec::new(),
            probe,
            running_ask: false,
            pending_checkin: None,
        }
    }

    /// Whether anything waits.
    #[cfg(test)]
    pub fn is_waiting(&self) -> bool {
        !self.held.is_empty()
    }

    /// The check-in kinds that wait.
    pub fn waiting_kinds(&self) -> Vec<String> {
        self.held
            .iter()
            .filter_map(|h| match &h.what {
                What::Say {
                    checkin: Some(kind),
                    ..
                } => Some(kind.clone()),
                _ => None,
            })
            .collect()
    }

    /// Put something in the queue. It replaces an older item about the same thing (the same
    /// schedule or check-in), and the queue never holds more than [`MAX_HELD`]: the oldest goes.
    pub fn hold(&mut self, held: Held) {
        let key = held.what.key();
        self.held.retain(|h| h.what.key() != key);
        self.held.push(held);
        while self.held.len() > MAX_HELD {
            let dropped = self.held.remove(0);
            tracing::warn!(key = %dropped.what.key(), "too many things waiting; the oldest was dropped");
        }
    }

    /// Emily is closing: what will never be run or said. A run that did not happen is worth a
    /// notification (the words of a schedule were posted when it came due).
    pub fn drain_for_shutdown(&mut self) -> Vec<String> {
        std::mem::take(&mut self.held)
            .into_iter()
            .filter_map(|h| match h.what {
                What::Ask { title, .. } => Some(format!(
                    "Your \"{title}\" task did not run because I was closing."
                )),
                What::Say { .. } => None,
            })
            .collect()
    }

    /// Whether an `ask` run is going on.
    #[cfg(test)]
    pub fn is_running_ask(&self) -> bool {
        self.running_ask
    }

    /// An `ask` run ended (whatever the outcome): the next one may start.
    pub fn ask_finished(&mut self) {
        self.running_ask = false;
    }

    /// A check-in was spoken: if it is not answered within [`IGNORED_AFTER`] it counts as ignored.
    pub fn checkin_spoken(&mut self, kind: &str, now: Instant) -> Option<String> {
        self.pending_checkin
            .replace((kind.to_owned(), now))
            .map(|(old, _)| old)
    }

    /// The user spoke. Returns the kind of the check-in this answers, when one was spoken in the
    /// last [`IGNORED_AFTER`].
    pub fn user_spoke(&mut self, now: Instant) -> Option<String> {
        let (kind, at) = self.pending_checkin.take()?;
        (now.saturating_duration_since(at) <= IGNORED_AFTER).then_some(kind)
    }

    /// The check-in nobody answered for [`IGNORED_AFTER`], if any (and it is forgotten).
    pub fn ignored_checkin(&mut self, now: Instant) -> Option<String> {
        match &self.pending_checkin {
            Some((_, at)) if now.saturating_duration_since(*at) > IGNORED_AFTER => {
                self.pending_checkin.take().map(|(kind, _)| kind)
            }
            _ => None,
        }
    }

    /// Decide about everything that waits. Reads the presence probe only when something waits.
    /// At most one sentence is returned per call, so two things never talk over each other.
    pub fn poll(&mut self, env: &Env) -> Vec<Act> {
        if self.held.is_empty() {
            return Vec::new();
        }
        let signals = self.probe.signals();
        let mut presence = signals.presence();
        // Voice-only use leaves the keyboard and mouse idle: a conversation a moment ago says
        // the user is there. Only the idle time is overruled: a call, a mirrored screen or a
        // sleeping display still count.
        if presence == Presence::Away
            && !signals.display_asleep
            && !signals.mic_in_use
            && !signals.mirrored
            && matches!(env.emily, EmilyState::Idle { silent_for: Some(d) } if d < RECENT_CONVERSATION)
        {
            presence = Presence::Here;
        }
        let quiet_now = in_quiet_window(env.quiet, env.time);
        let mut acts = Vec::new();
        let mut spoke = false;
        let mut keep = Vec::new();
        for item in std::mem::take(&mut self.held) {
            let facts = Facts {
                presence,
                emily: env.emily,
                quiet_now,
                own_time_quiet: item.own_time_quiet,
            };
            let held_for = env.now.saturating_duration_since(item.since);
            match (decide(item.what.urgency(), held_for, &facts), item.what) {
                (Decision::Hold, what) => keep.push(Held { what, ..item }),
                (Decision::NotifyOnly, What::Say { text, checkin, .. }) => {
                    // A schedule's notification was posted when it came due; a check-in has not
                    // been shown anywhere yet.
                    if checkin.is_some() {
                        acts.push(Act::Notify { text, checkin });
                    }
                }
                (Decision::NotifyOnly, What::Ask { title, .. }) => acts.push(Act::Notify {
                    text: format!(
                        "I skipped your \"{title}\" task because you were not available."
                    ),
                    checkin: None,
                }),
                (Decision::SpeakNow, what @ What::Say { .. }) if spoke => {
                    keep.push(Held { what, ..item });
                }
                (
                    Decision::SpeakNow,
                    What::Say {
                        text,
                        note,
                        checkin,
                    },
                ) => {
                    spoke = true;
                    acts.push(Act::Speak {
                        text,
                        note,
                        checkin,
                    });
                }
                (Decision::SpeakNow, what @ What::Ask { .. }) if self.running_ask => {
                    keep.push(Held { what, ..item });
                }
                (
                    Decision::SpeakNow,
                    What::Ask {
                        id, title, prompt, ..
                    },
                ) => {
                    self.running_ask = true;
                    acts.push(Act::RunAsk {
                        id,
                        title,
                        prompt,
                        own_time_quiet: item.own_time_quiet,
                    });
                }
            }
        }
        self.held = keep;
        acts
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::presence::Signals;

    const MIN: Duration = Duration::from_secs(60);

    fn facts(presence: Presence, emily: EmilyState, quiet_now: bool, own: bool) -> Facts {
        Facts {
            presence,
            emily,
            quiet_now,
            own_time_quiet: own,
        }
    }

    fn idle() -> EmilyState {
        EmilyState::Idle { silent_for: None }
    }

    fn free() -> Facts {
        facts(Presence::Here, idle(), false, false)
    }

    #[test]
    fn the_gate_table() {
        use Decision::*;
        use Urgency::*;
        let s = |silent| EmilyState::Idle {
            silent_for: Some(silent),
        };
        let rows: Vec<(&str, Urgency, Duration, Facts, Decision)> = vec![
            ("free", Schedule, Duration::ZERO, free(), SpeakNow),
            ("free check-in", CheckIn, Duration::ZERO, free(), SpeakNow),
            (
                "off",
                Schedule,
                Duration::ZERO,
                facts(Presence::Here, EmilyState::Off, false, false),
                NotifyOnly,
            ),
            (
                "off check-in",
                CheckIn,
                Duration::ZERO,
                facts(Presence::Here, EmilyState::Off, false, false),
                NotifyOnly,
            ),
            (
                "quiet",
                Schedule,
                Duration::ZERO,
                facts(Presence::Here, idle(), true, false),
                Hold,
            ),
            (
                "quiet check-in",
                CheckIn,
                Duration::ZERO,
                facts(Presence::Here, idle(), true, true),
                Hold,
            ),
            (
                "own time in quiet hours",
                Schedule,
                Duration::ZERO,
                facts(Presence::Here, idle(), true, true),
                SpeakNow,
            ),
            (
                "away",
                Schedule,
                30 * MIN,
                facts(Presence::Away, idle(), false, false),
                Hold,
            ),
            (
                "busy (a call)",
                Schedule,
                MIN,
                facts(Presence::Busy, idle(), false, false),
                Hold,
            ),
            (
                "own time but away",
                Schedule,
                MIN,
                facts(Presence::Away, idle(), true, true),
                Hold,
            ),
            (
                "talking",
                Schedule,
                Duration::ZERO,
                facts(Presence::Here, EmilyState::Busy, false, false),
                Hold,
            ),
            (
                "check-in after a chat",
                CheckIn,
                Duration::ZERO,
                facts(Presence::Here, s(MIN), false, false),
                Hold,
            ),
            (
                "check-in after quiet",
                CheckIn,
                Duration::ZERO,
                facts(Presence::Here, s(2 * MIN), false, false),
                SpeakNow,
            ),
            (
                "schedule right after a chat",
                Schedule,
                Duration::ZERO,
                facts(Presence::Here, s(MIN), false, false),
                SpeakNow,
            ),
            // Expiry beats everything, even a free moment: it is too late to be useful.
            (
                "schedule at 2 h",
                Schedule,
                120 * MIN,
                facts(Presence::Away, idle(), false, false),
                Hold,
            ),
            (
                "schedule past 2 h away",
                Schedule,
                121 * MIN,
                facts(Presence::Away, idle(), false, false),
                NotifyOnly,
            ),
            (
                "schedule past 2 h free",
                Schedule,
                121 * MIN,
                free(),
                NotifyOnly,
            ),
            (
                "check-in at 30 min",
                CheckIn,
                30 * MIN,
                facts(Presence::Away, idle(), false, false),
                Hold,
            ),
            (
                "check-in past 30 min",
                CheckIn,
                31 * MIN,
                facts(Presence::Away, idle(), false, false),
                NotifyOnly,
            ),
        ];
        for (name, urgency, held_for, f, want) in rows {
            assert_eq!(decide(urgency, held_for, &f), want, "{name}");
        }
    }

    struct Fake(Mutex<Signals>, Mutex<u32>);

    impl PresenceProbe for Fake {
        fn signals(&self) -> Signals {
            *self.1.lock().unwrap() += 1;
            *self.0.lock().unwrap()
        }
    }

    fn fake() -> Arc<Fake> {
        Arc::new(Fake(Mutex::new(Signals::default()), Mutex::new(0)))
    }

    fn note() -> SaidNote {
        SaidNote {
            source: "schedule",
            id: "1".into(),
            title: "brief".into(),
            extra: None,
        }
    }

    /// A schedule sentence; each text is its own schedule.
    fn say(text: &str, since: Instant) -> Held {
        Held {
            what: What::Say {
                text: text.into(),
                note: SaidNote {
                    id: text.into(),
                    ..note()
                },
                checkin: None,
            },
            since,
            own_time_quiet: false,
        }
    }

    fn checkin(kind: &str, since: Instant) -> Held {
        Held {
            what: What::Say {
                text: format!("{kind} text"),
                note: note(),
                checkin: Some(kind.into()),
            },
            since,
            own_time_quiet: false,
        }
    }

    fn ask(since: Instant) -> Held {
        Held {
            what: What::Ask {
                id: 4,
                title: "mail".into(),
                prompt: "check mail".into(),
            },
            since,
            own_time_quiet: false,
        }
    }

    fn env(now: Instant, emily: EmilyState) -> Env {
        Env {
            now,
            time: NaiveTime::from_hms_opt(12, 0, 0).unwrap(),
            quiet: Some((
                NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
                NaiveTime::from_hms_opt(7, 30, 0).unwrap(),
            )),
            emily,
        }
    }

    #[test]
    fn the_probe_is_read_only_while_something_waits() {
        let probe = fake();
        let mut p = Proactive::new(probe.clone());
        let t0 = Instant::now();
        assert!(p.poll(&env(t0, idle())).is_empty());
        assert_eq!(*probe.1.lock().unwrap(), 0, "nothing waits: no probe");
        p.hold(say("hello", t0));
        assert_eq!(p.poll(&env(t0, idle())).len(), 1);
        assert_eq!(*probe.1.lock().unwrap(), 1);
        assert!(!p.is_waiting());
    }

    #[test]
    fn something_that_cannot_be_said_now_is_held_then_spoken_when_the_user_is_back() {
        let probe = fake();
        let mut p = Proactive::new(probe.clone());
        let t0 = Instant::now();
        p.hold(say("brief", t0));
        *probe.0.lock().unwrap() = Signals {
            idle: Some(Duration::from_secs(900)),
            ..Signals::default()
        };
        assert!(p.poll(&env(t0 + 5 * MIN, idle())).is_empty());
        assert!(p.is_waiting(), "held while away");
        // Back, but in the middle of a conversation: still held.
        *probe.0.lock().unwrap() = Signals::default();
        assert!(p.poll(&env(t0 + 6 * MIN, EmilyState::Busy)).is_empty());
        assert!(p.is_waiting());
        let acts = p.poll(&env(t0 + 7 * MIN, idle()));
        assert!(matches!(acts.as_slice(), [Act::Speak { text, .. }] if text == "brief"));
        assert!(!p.is_waiting());
    }

    #[test]
    fn a_schedule_nobody_could_hear_for_two_hours_is_dropped_and_a_checkin_is_posted() {
        let probe = fake();
        *probe.0.lock().unwrap() = Signals {
            display_asleep: true,
            ..Signals::default()
        };
        let mut p = Proactive::new(probe);
        let t0 = Instant::now();
        p.hold(say("brief", t0));
        p.hold(checkin("low_disk", t0));
        p.hold(ask(t0));
        assert!(p.poll(&env(t0 + 29 * MIN, idle())).is_empty());
        // 31 minutes: the check-in gives up and is shown as a notification.
        let acts = p.poll(&env(t0 + 31 * MIN, idle()));
        assert_eq!(
            acts,
            [Act::Notify {
                text: "low_disk text".into(),
                checkin: Some("low_disk".into())
            }]
        );
        // 2 hours and a bit: the schedule is dropped silently (it was notified when due) and
        // the ask is skipped with a notification, never run.
        let acts = p.poll(&env(t0 + 121 * MIN, idle()));
        assert_eq!(
            acts,
            [Act::Notify {
                text: "I skipped your \"mail\" task because you were not available.".into(),
                checkin: None
            }]
        );
        assert!(!p.is_waiting());
    }

    #[test]
    fn one_sentence_per_poll_and_one_ask_at_a_time() {
        let mut p = Proactive::new(fake());
        let t0 = Instant::now();
        p.hold(say("one", t0));
        p.hold(say("two", t0));
        p.hold(ask(t0));
        p.hold(Held {
            what: What::Ask {
                id: 5,
                title: "other".into(),
                prompt: "p".into(),
            },
            since: t0,
            own_time_quiet: false,
        });
        let acts = p.poll(&env(t0, idle()));
        assert!(matches!(&acts[0], Act::Speak { text, .. } if text == "one"));
        assert!(matches!(&acts[1], Act::RunAsk { id: 4, .. }));
        assert_eq!(acts.len(), 2, "{acts:?}");
        // The second ask waits for the first to end.
        assert!(
            p.poll(&env(t0 + MIN, idle()))
                .iter()
                .all(|a| !matches!(a, Act::RunAsk { .. }))
        );
        p.ask_finished();
        let acts = p.poll(&env(t0 + 2 * MIN, idle()));
        assert!(acts.iter().any(|a| matches!(a, Act::RunAsk { .. })));
    }

    #[test]
    fn quiet_hours_hold_but_a_schedules_own_time_does_not() {
        let mut p = Proactive::new(fake());
        let t0 = Instant::now();
        let mut night = env(t0, idle());
        night.time = NaiveTime::from_hms_opt(23, 30, 0).unwrap();
        p.hold(say("by the clock", t0));
        p.hold(Held {
            own_time_quiet: true,
            ..say("chosen at night", t0)
        });
        p.hold(checkin("tutor_due", t0));
        let acts = p.poll(&night);
        assert!(matches!(acts.as_slice(), [Act::Speak { text, .. }] if text == "chosen at night"));
        // The other two wait (and speak in the morning).
        assert_eq!(p.waiting_kinds(), ["tutor_due"]);
        let mut morning = env(t0 + 25 * MIN, idle());
        morning.time = NaiveTime::from_hms_opt(8, 0, 0).unwrap();
        let acts = p.poll(&morning);
        assert!(matches!(acts.as_slice(), [Act::Speak { text, .. }] if text == "by the clock"));
    }

    #[test]
    fn a_recent_conversation_means_the_user_is_here_even_with_an_idle_keyboard() {
        let probe = fake();
        *probe.0.lock().unwrap() = Signals {
            idle: Some(Duration::from_secs(1800)),
            ..Signals::default()
        };
        let mut p = Proactive::new(probe.clone());
        let t0 = Instant::now();
        p.hold(say("brief", t0));
        let talked = |mins: u64| EmilyState::Idle {
            silent_for: Some(Duration::from_secs(mins * 60)),
        };
        // Last spoke 20 minutes ago: away.
        assert!(p.poll(&env(t0, talked(20))).is_empty());
        // Spoke 5 minutes ago: here.
        assert_eq!(p.poll(&env(t0, talked(5))).len(), 1);
        // A call still holds it back.
        *probe.0.lock().unwrap() = Signals {
            mic_in_use: true,
            idle: Some(Duration::from_secs(1800)),
            ..Signals::default()
        };
        p.hold(say("again", t0));
        assert!(p.poll(&env(t0, talked(5))).is_empty());
    }

    #[test]
    fn a_newer_item_replaces_the_same_one_and_the_queue_is_capped() {
        let mut p = Proactive::new(fake());
        let t0 = Instant::now();
        p.hold(say("first", t0));
        p.hold(Held {
            what: What::Say {
                text: "second".into(),
                note: SaidNote {
                    id: "first".into(),
                    ..note()
                },
                checkin: None,
            },
            since: t0,
            own_time_quiet: false,
        });
        // Same schedule: one waits, the newer.
        let acts = p.poll(&env(t0, idle()));
        assert_eq!(acts.len(), 1);
        assert!(matches!(&acts[0], Act::Speak { text, .. } if text == "second"));
        for i in 0..15u64 {
            p.hold(Held {
                what: What::Ask {
                    id: 100 + i,
                    title: format!("t{i}"),
                    prompt: "p".into(),
                },
                since: t0,
                own_time_quiet: false,
            });
        }
        assert_eq!(p.held.len(), MAX_HELD);
        // The oldest were dropped: t5..t14 stay.
        assert!(matches!(&p.held[0].what, What::Ask { title, .. } if title == "t5"));
    }

    #[test]
    fn at_shutdown_a_waiting_ask_is_announced_as_not_run() {
        let mut p = Proactive::new(fake());
        let t0 = Instant::now();
        p.hold(say("brief", t0));
        p.hold(ask(t0));
        let notes = p.drain_for_shutdown();
        assert_eq!(
            notes,
            ["Your \"mail\" task did not run because I was closing."]
        );
        assert!(!p.is_waiting());
    }

    #[test]
    fn a_checkin_is_answered_or_ignored() {
        let mut p = Proactive::new(fake());
        let t0 = Instant::now();
        assert_eq!(p.user_spoke(t0), None);
        assert_eq!(p.checkin_spoken("tutor_due", t0), None);
        assert_eq!(p.user_spoke(t0 + 2 * MIN), Some("tutor_due".into()));
        assert_eq!(p.user_spoke(t0 + 3 * MIN), None, "answered once");
        // Ignored: nobody spoke for ten minutes.
        p.checkin_spoken("low_disk", t0);
        assert_eq!(p.ignored_checkin(t0 + 9 * MIN), None);
        assert_eq!(p.ignored_checkin(t0 + 11 * MIN), Some("low_disk".into()));
        assert_eq!(p.ignored_checkin(t0 + 12 * MIN), None);
        // Speaking much later is not an answer to it.
        p.checkin_spoken("low_disk", t0);
        assert_eq!(p.user_spoke(t0 + 30 * MIN), None);
        // A newer check-in replaces the older one, which is then ignored.
        p.checkin_spoken("tutor_due", t0);
        assert_eq!(
            p.checkin_spoken("low_disk", t0 + 2 * MIN),
            Some("tutor_due".into())
        );
    }
}
