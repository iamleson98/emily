//! The voice check and the tuning to the learner's voice: "I said it right" eases a pair, a clean
//! pass tightens it again, and a short check of twelve takes measures the voice.

use super::*;

impl Shared {
    /// What a step means for the voice tuning: "I said it right" on a wrong sound eases that
    /// pair (once per pair, three pairs at most in a drill), a clean recall pass tightens it
    /// again, and a drill that goes badly offers the voice check once. `speech` is the reply,
    /// which may gain a sentence.
    pub(super) fn tune(
        &self,
        state: &mut State,
        step: &Step,
        check: Option<&Check>,
        item: &DrillItem,
        speech: &mut String,
    ) {
        if let Some(pair) = &step.loosen {
            let raw = check
                .and_then(|c| c.picked.as_ref())
                .filter(|p| p.pair == *pair)
                .map(|p| p.raw);
            let result = state.tuning.dispute(pair);
            tracing::info!(pair = %pair, raw_gain = raw, result = ?result, "dispute");
            self.save_tuning(state);
            let line = match result {
                Dispute::Loosened => "I'll listen more carefully for that one.".to_owned(),
                Dispute::AtCap => {
                    format!(
                        "I can't go any easier on 「{}」. Let's practise it.",
                        item.text
                    )
                }
            };
            *speech = match speech.strip_prefix(DISPUTE_LEAD) {
                Some(rest) => format!("{DISPUTE_LEAD} {line}{rest}"),
                None => format!("{DISPUTE_LEAD} {line} {speech}"),
            };
        } else if let (Some((_, Grade::Good | Grade::Hard)), Some(check), false) =
            (&step.record, check, step.retract)
            && check.moras.len() == 1
            && item.is_kana()
        {
            // A right recall: the rivals that came no closer than the clean limit tighten.
            let gains: Vec<(String, f64)> = check
                .rivals
                .iter()
                .map(|(_, said, gain)| (said.clone(), *gain))
                .collect();
            let before = state.tuning.clone();
            state.tuning.passed(&check.target, &gains);
            if state.tuning != before {
                self.save_tuning(state);
            }
        }
        // The check is offered once, after the second dispute or the fifth miss of a drill.
        let struggling = state
            .drill
            .as_ref()
            .or(state.after.drill.as_ref())
            .is_some_and(Drill::struggling);
        if struggling && !state.offered && self.checker.available() && !state.tuning.calibrated() {
            state.offered = true;
            state.offer_pending = true;
            state.offer_open = true;
            speech.push(' ');
            speech.push_str(&voicecheck::OFFER.join(" "));
        }
    }

    /// Write the voice tuning, or say why not.
    pub(super) fn save_tuning(&self, state: &State) {
        if let Err(error) = state.tuning.save() {
            tracing::warn!(%error, "could not save the Japanese voice tuning");
        }
    }

    /// A kana as the voice check asks for it, to tell attempts from questions.
    pub(super) fn voice_item(&self, kana: &str) -> DrillItem {
        DrillItem {
            key: kana.to_owned(),
            text: kana.to_owned(),
            kana: romaji::hiragana(kana),
            romaji: romaji::to_romaji(kana),
            ..DrillItem::default()
        }
    }

    /// "Forget my voice tuning": the tuning and its file go, and what a running voice check has
    /// measured so far with them (it must not write it back when it ends).
    pub(super) fn answer_reset(&self) -> TurnReply {
        let (speech, card) = {
            let mut state = self.lock();
            state.undo = None;
            state.tuning.reset();
            self.save_tuning(&state);
            if let Some(voice) = state.voice.as_mut() {
                voice.forget_takes();
                (
                    format!("{} {}", voicecheck::RESET_LINE, voice.prompt()),
                    Some(voice.card()),
                )
            } else {
                match &state.drill {
                    Some(drill) => (
                        format!("{} {}", voicecheck::RESET_LINE, drill.prompt()),
                        None,
                    ),
                    None => (voicecheck::RESET_LINE.to_owned(), None),
                }
            }
        };
        TurnReply {
            speech,
            card,
            heard: None,
        }
    }

    /// "No thanks" to the offer of the voice check: the practice goes on.
    pub(super) fn answer_declined(&self) -> TurnReply {
        let speech = match &self.lock().drill {
            Some(drill) => format!("{} {}", voicecheck::DECLINED_LINE, drill.prompt()),
            None => voicecheck::DECLINED_LINE.to_owned(),
        };
        TurnReply {
            speech,
            card: None,
            heard: None,
        }
    }

    /// "Stop the voice check": it ends, nothing is kept, and the drill that waited goes on.
    pub(super) fn answer_voice_stop(&self) -> TurnReply {
        let mut state = self.lock();
        state.undo = Some(Self::snapshot(&state));
        let (line, card) = self.end_voice_check(&mut state);
        TurnReply {
            speech: format!("{} {line}", voicecheck::STOPPED_LINE)
                .trim_end()
                .to_owned(),
            card,
            heard: None,
        }
    }

    /// End the voice check without keeping anything: the drill that waited runs again. Returns
    /// what to say to carry on, and its card.
    pub(super) fn end_voice_check(&self, state: &mut State) -> (String, Option<Card>) {
        let Some(mut voice) = state.voice.take() else {
            return (String::new(), None);
        };
        match voice.take_parked() {
            Some(mut drill) => {
                drill.rewind();
                let (line, card) = drill.resume_opening();
                state.drill = Some(drill);
                (line, Some(card))
            }
            None => (String::new(), None),
        }
    }

    /// "Voice check": begin it.
    pub(super) fn answer_voice_check(&self) -> TurnReply {
        match self.start_voice_check() {
            Ok((speech, card)) => TurnReply {
                speech,
                card: Some(card),
                heard: None,
            },
            Err(why) => TurnReply {
                speech: why.to_owned(),
                card: None,
                heard: None,
            },
        }
    }

    /// Begin the voice check: practice goes on with it, a drill that was running waits. Needs
    /// the scoring model. Returns what to say and the first card.
    pub fn start_voice_check(&self) -> Result<(String, Card), &'static str> {
        if !self.checker.available() {
            return Err("The voice check needs the pronunciation model, which is not installed.");
        }
        let mut state = self.lock();
        state.undo = Some(Self::snapshot(&state));
        let started: Vec<&str> = self
            .table
            .kana()
            .map(|k| k.char.as_str())
            .filter(|c| crate::score::ctc::moras(&crate::score::ctc::to_hiragana(c)).len() == 1)
            .filter(|c| state.progress.started(c))
            .collect();
        let takes = voicecheck::plan(&state.progress.misses(&started));
        let parked = state.drill.take().or_else(|| {
            // A voice check inside a voice check keeps the drill it was started from.
            state.voice.as_mut().and_then(VoiceCheck::take_parked)
        });
        let Some(check) = VoiceCheck::new(takes, parked) else {
            return Err("There is nothing to check yet.");
        };
        state.focus.get_or_insert(Focus::Kana);
        state.undo = None;
        state.heard_note = None;
        state.after.forget();
        state.offer_pending = false;
        let reply = (check.prompt(), check.card());
        state.voice = Some(check);
        self.checker.prewarm();
        Ok(reply)
    }

    /// One turn of the voice check: a take is scored (numbers only, nothing is said about it),
    /// a command is run.
    pub(super) fn answer_voice(&self, turn: &TurnInput) -> TurnReply {
        let item = match &self.lock().voice {
            Some(voice) => self.voice_item(voice.current()),
            None => return TurnReply::default(),
        };
        // "Next" and "pass" may be a kana (ね), but in a check they skip: no take is made of them.
        let heard = match classify(&turn.text, turn.confidence, seconds(&turn.audio), &item) {
            Heard::CommandOrAttempt(command) => Heard::Command(command),
            other => other,
        };
        let attempt = matches!(heard, Heard::Attempt | Heard::Unsure);
        let check = attempt
            .then(|| self.checker.check(&turn.audio, &item.kana, None))
            .flatten();
        let mut state = self.lock();
        state.undo = Some(Self::snapshot(&state));
        let Some(voice) = state.voice.as_mut() else {
            return TurnReply::default();
        };
        let (lead, done) = match heard {
            Heard::Command(Command::Again | Command::Slower) => (String::new(), false),
            Heard::Command(Command::Skip | Command::DontKnow) => (String::new(), voice.skip()),
            Heard::Command(Command::SaidRight) => {
                ("There's nothing to take back.".to_owned(), false)
            }
            Heard::Other => return TurnReply::default(),
            _ => match check.filter(|c| !c.unrelated && !c.heard.is_empty()) {
                Some(check) => {
                    tracing::info!(
                        kana = %item.kana,
                        rivals = %check
                            .rivals
                            .iter()
                            .map(|(_, said, gain)| format!("{said}:{gain:.1}"))
                            .collect::<Vec<_>>()
                            .join(" "),
                        "voice check take"
                    );
                    (voicecheck::GOT_IT.to_owned(), voice.record(&check))
                }
                None => match voice.unheard() {
                    None => (voicecheck::NOT_HEARD.to_owned(), false),
                    Some(done) => (voicecheck::NOT_HEARD.to_owned(), done),
                },
            },
        };
        if !done {
            let (prompt, card) = (voice.prompt(), voice.card());
            let speech = if lead.is_empty() {
                prompt
            } else {
                format!("{lead} {prompt}")
            };
            return TurnReply {
                speech,
                card: Some(card),
                heard: None,
            };
        }
        // The last take: keep the numbers, and carry on with the drill that waited.
        let Some(mut voice) = state.voice.take() else {
            return TurnReply::default();
        };
        let summary = voice.finish(&mut state.tuning);
        self.save_tuning(&state);
        let mut speech = format!("{lead} {summary}").trim().to_owned();
        let mut card = None;
        if let Some(mut drill) = voice.take_parked() {
            drill.rewind();
            let (line, drill_card) = drill.resume_opening();
            speech.push(' ');
            speech.push_str(&line);
            card = Some(drill_card);
            state.drill = Some(drill);
        }
        TurnReply {
            speech,
            card,
            heard: None,
        }
    }

    /// "Forget my voice tuning" from the tool.
    pub fn reset_tuning(&self) -> &'static str {
        let mut state = self.lock();
        state.tuning.reset();
        self.save_tuning(&state);
        voicecheck::RESET_LINE
    }

    /// One line on the voice tuning, for the tool: which sounds are eased.
    pub fn tuning_status(&self) -> String {
        let state = self.lock();
        let running = if state.voice.is_some() {
            " A voice check is running."
        } else {
            ""
        };
        format!("Voice tuning: {}.{running}", state.tuning.status())
    }
}
