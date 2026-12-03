//! Starting a drill: `start` for kana and the review, `drill` for the cards the model wrote, the
//! drill that was saved when the conversation ended, and the items each focus hands over.

use super::*;

impl Shared {
    /// Switch practice on for `focus` (and, for kana, the `row` and `script` asked for) with
    /// fresh counters.
    /// A drill saved earlier the same day for the same focus (and row, when one is given) is
    /// picked up again; anything else starts fresh and forgets the saved drill. Returns the
    /// items to hand over (at most [`MAX_START_ITEMS`] and [`MAX_START_CHARS`] characters). A
    /// drill that runs now is replaced.
    pub fn start(&self, focus: Focus, row: Option<&str>, script: Option<Script>) -> Started {
        // A row the learner named is theirs to choose; without one, `new_per_day` holds.
        let opts = Opts {
            scope: Scope {
                capped: row.is_none(),
                script,
                ..Scope::default()
            },
            ..Opts::default()
        };
        self.start_with(focus, row, opts)
    }

    /// [`Shared::start`] with the options of [`Opts`].
    pub(super) fn start_with(&self, focus: Focus, row: Option<&str>, opts: Opts) -> Started {
        let Opts { force, scope } = opts;
        let (review, script) = (scope.review, scope.script);
        let mut state = self.lock();
        // The same focus, row and script while a drill runs: keep it where it is.
        let same = state.focus == Some(focus)
            && row.is_none_or(|r| state.row.as_deref() == Some(r))
            && script.is_none_or(|sc| {
                state.scope.script == Some(sc)
                    || state.drill.as_ref().and_then(Drill::script) == Some(sc)
            })
            && state.drill.is_some();
        if same {
            state.heard_note = None;
            state.after.next = None;
            state.undo = None;
            if let Some(drill) = state.drill.as_mut() {
                drill.rewind();
            }
            state.resumed = true;
            return Started {
                resumed: true,
                ..Started::default()
            };
        }
        let had_drill = state.drill.is_some();
        // A start that follows "nothing new today" for the same set is the go-ahead to review.
        let force = force
            || (state.after.force && state.after.kept == Some((focus, row.map(str::to_owned))));
        self.begin(&mut state, focus, row);
        state.scope = Scope {
            script: row.map(Script::of_row).or(script),
            ..scope
        };
        if self.resume(&mut state, focus, row, script) {
            return Started {
                resumed: true,
                ..Started::default()
            };
        }
        self.clear_saved(&mut state);
        let items = self.first_items(&state, focus, row);
        // Nothing is new and a set was done today: the same review would only start again.
        let today = (self.today)();
        let due = items
            .iter()
            .filter(|i| state.progress.is_due(&i.key, today))
            .count();
        let fresh = items.iter().any(|i| !state.progress.started(&i.key));
        if !force
            && !review
            && !had_drill
            && !fresh
            && due > 0
            && state.after.day == Some(today)
            && focus != Focus::Review
        {
            state.after.next = Some((focus, row.map(str::to_owned)));
            state.after.kept = state.after.next.clone();
            state.after.force = true;
            state.after.pending = true;
            return Started {
                nothing_new: Some(due),
                ..Started::default()
            };
        }
        // Kana and the review run as a drill: graded by listening with the scorer, on the
        // learner's own word without it.
        if !items.is_empty() {
            let drill = match focus {
                Focus::Kana => self.kana_drill(&state, &items, row),
                _ => self.review_drill(&mut state, &items),
            };
            state.drill = drill.map(|drill| self.listening(drill));
            self.checker.prewarm();
        }
        self.save_profile(&state);
        Started {
            items,
            ..Started::default()
        }
    }

    /// Switch practice on for `focus` with nothing carried over: fresh counters, no drill, no
    /// pending notes. The one place that says what a start resets.
    pub(super) fn begin(&self, state: &mut State, focus: Focus, row: Option<&str>) {
        state.focus = Some(focus);
        state.row = row.map(str::to_owned);
        state.scope = Scope::default();
        state.after.forget();
        state.after.force = false;
        state.after.pending = false;
        state.profile_pending = true;
        state.heard_note = None;
        state.last_shown = None;
        state.paused = false;
        state.resumed = false;
        state.undo = None;
        state.drill = None;
        state.voice = None;
        state.offer_open = false;
        state.offer_pending = false;
        state.done = 0;
        state.correct = 0;
        state.weak.clear();
        state.pitch_weak.clear();
    }

    /// The drill over the kana `items` of a kana `start`: new ones are met, the rest recalled,
    /// and a mix-up that was heard before gets a side-by-side step.
    pub(super) fn kana_drill(
        &self,
        state: &State,
        items: &[Item],
        row: Option<&str>,
    ) -> Option<Drill> {
        let today = (self.today)();
        let mut drill_items: Vec<DrillItem> = items.iter().map(|i| i.drill.clone()).collect();
        for item in &mut drill_items {
            item.fresh = !state.progress.started(&item.key);
        }
        let curriculum = self.curriculum(state);
        let confusions = curriculum.contrast_candidates(&drill_items);
        let set = curriculum.set_name(row, &drill_items);
        let known = KnownKana::from_progress(&state.progress, self.table);
        // A kana brought back only for a contrast, and not due, must not move its box.
        let practice: Vec<String> = confusions
            .iter()
            .map(|(target, _)| target.clone())
            .filter(|t| state.progress.started(t) && !state.progress.is_due(t, today))
            .collect();
        let next = curriculum.next_phrase(set.as_deref(), &drill_items);
        // The next set would start new kana: is there room for them today, after this one?
        let fresh = drill_items.iter().filter(|i| i.fresh).count();
        let limit = next.is_some() && curriculum.kana_room_today() <= fresh;
        Drill::new(drill_items, self.credit()).map(|drill| {
            drill
                .knowing(known)
                .planned(set, confusions)
                .practising(practice)
                .then(next)
                .limited(limit)
        })
    }

    /// The drill over the due `items` of a review: every one is only recalled. Readings are
    /// checked again first (a word taught before the voice was there may be confirmed now).
    pub(super) fn review_drill(&self, state: &mut State, items: &[Item]) -> Option<Drill> {
        let known = KnownKana::from_progress(&state.progress, self.table);
        let mut unverified = Vec::new();
        let mut drill_items = Vec::new();
        for item in items {
            let mut drill_item = item.drill.clone();
            if !drill_item.is_kana() && !self.recheck(state, &mut drill_item) {
                unverified.push(drill_item.key.clone());
            }
            drill_items.push(drill_item);
        }
        self.save_deck(state);
        let confusions = self.curriculum(state).contrast_candidates(&drill_items);
        Drill::new(drill_items, self.credit()).map(|drill| {
            drill
                .knowing(known)
                .planned(None, confusions)
                .unverified(unverified)
        })
    }

    /// Check the reading of a deck item again with the voice, and take its pitch. A reading the
    /// voice would give another way is kept as the item's `alt`; the taught reading is never
    /// rewritten. Returns whether the reading is confirmed.
    pub(super) fn recheck(&self, state: &mut State, item: &mut DrillItem) -> bool {
        let written = item.written();
        let Ok(checked) = verify::verify(self.analyzer.as_ref(), written, Some(&item.kana)) else {
            return false;
        };
        if item.kind.spec().pitch {
            item.tones = checked.tones;
        }
        let Some(mut kept) = state.deck.get(&item.text).cloned() else {
            return checked.trust == Trust::Verified;
        };
        // A voice that is not there now does not undo what it confirmed before.
        if checked.trust == Trust::Verified
            && (kept.trust, &kept.alt) != (Trust::Verified, &checked.alt)
        {
            kept.trust = Trust::Verified;
            kept.alt = checked.alt.clone();
            state.deck.put(kept.clone());
        }
        item.alt = kept.alt.clone();
        kept.trust == Trust::Verified
    }

    /// Run the cards the model sent (`drill`): each reading is checked, the items are kept in the
    /// deck, and a drill over them starts and replaces any other. `Err` says why nothing started.
    pub fn start_cards(&self, focus: Focus, drafts: &[Draft]) -> Result<Dealt, String> {
        let mut guard = self.lock();
        let state = &mut *guard;
        let known = KnownKana::from_progress(&state.progress, self.table);
        let kanji = crate::curriculum::kanji::known(&state.deck, &state.progress);
        let table = cards::Table {
            kanji: &kanji,
            analyzer: self.analyzer.as_ref(),
            progress: &state.progress,
            known: &known,
            gated: state.shapes_first,
        };
        let dealt = cards::deal(drafts, focus == Focus::Kanji, &table, &mut state.deck)?;
        state.deck.taught(dealt.tags.iter().cloned());
        self.save_deck(state);
        self.begin(state, focus, None);
        self.clear_saved(state);
        let mut pairs = dealt.pairs.clone();
        pairs.extend(self.curriculum(state).contrast_candidates(&dealt.items));
        state.drill = Drill::new(dealt.items.clone(), self.credit()).map(|drill| {
            let drill = drill
                .knowing(known)
                .planned(None, pairs)
                .unverified(dealt.unverified.clone())
                .practising(dealt.practice.clone());
            self.listening(drill)
        });
        self.checker.prewarm();
        self.save_profile(state);
        Ok(dealt)
    }

    /// The items `start` hands over: the plan for `focus`, cut to the size limits.
    pub(super) fn first_items(&self, state: &State, focus: Focus, row: Option<&str>) -> Vec<Item> {
        let mut items = self.items(state, focus, row);
        items.truncate(MAX_START_ITEMS);
        let mut chars = 0;
        let mut keep = 0;
        for item in &items {
            chars += item.line().chars().count();
            if keep > 0 && chars > MAX_START_CHARS {
                break;
            }
            keep += 1;
        }
        items.truncate(keep);
        items
    }

    /// Pick up the saved drill if it is from today, has this focus (and this row, when one is
    /// asked for) and can still be graded. Returns whether it was.
    pub(super) fn resume(
        &self,
        state: &mut State,
        focus: Focus,
        row: Option<&str>,
        script: Option<Script>,
    ) -> bool {
        let fits = state.saved.as_ref().is_some_and(|s| {
            s.focus == focus
                && s.date == (self.today)()
                && row.is_none_or(|r| s.row.as_deref() == Some(r))
                && script.is_none_or(|sc| {
                    s.row
                        .as_deref()
                        .map_or_else(|| s.drill.script(), |r| Some(Script::of_row(r)))
                        == Some(sc)
                })
        });
        if !fits {
            return false;
        }
        let Some(saved) = state.saved.take() else {
            return false;
        };
        self.forget_saved_file();
        let mut drill = self.listening(saved.drill);
        drill.rewind();
        state.scope.script = saved
            .row
            .as_deref()
            .map(Script::of_row)
            .or_else(|| drill.script())
            .or(state.scope.script);
        state.row = saved.row;
        state.drill = Some(drill);
        state.resumed = true;
        self.checker.prewarm();
        true
    }

    /// Forget the saved drill, in memory and on disk.
    pub(super) fn clear_saved(&self, state: &mut State) {
        state.saved = None;
        state.paused = false;
        self.forget_saved_file();
    }

    pub(super) fn forget_saved_file(&self) {
        if let Some(path) = &self.saved_path {
            Saved::remove(path);
        }
    }

    /// Keep `drill` for later, in memory and on disk.
    pub(super) fn save_drill(&self, state: &mut State, drill: Drill) {
        let Some(focus) = state.focus else {
            return;
        };
        let saved = Saved {
            version: saved::VERSION,
            drill,
            focus,
            row: state.row.clone(),
            date: (self.today)(),
        };
        if let Some(path) = &self.saved_path {
            saved.store(path);
        }
        state.saved = Some(saved);
    }

    /// What `start` hands over for `focus`: the kana of a kana lesson, or what is due for a
    /// review. A focus the model plans has nothing to hand over.
    pub(super) fn items(&self, state: &State, focus: Focus, row: Option<&str>) -> Vec<Item> {
        match focus {
            Focus::Kana => self.curriculum(state).kana_items(row),
            Focus::Review => self.due_items(state),
            _ => Vec::new(),
        }
    }

    /// Everything that is due today, from the deck and the kana.
    pub(super) fn due_items(&self, state: &State) -> Vec<Item> {
        review::due_items(&state.progress, &state.deck, self.table, (self.today)())
    }

    /// `drill`, set to rely on the learner's own word when nothing can listen (and to listen
    /// when something can: a drill saved without the scorer may be picked up with it).
    pub(super) fn listening(&self, drill: Drill) -> Drill {
        drill.listening(self.checker.available())
    }
}
