//! The enabled plugins of a running app, seen as one.

use std::sync::Arc;

use emily_agent::{Tool, TurnNotes};

use crate::{CheckIn, ListenPolicy, Plugin, TurnInput};

/// The plugins that are enabled, in a fixed order (the order they were registered in). Built
/// once per runtime; an empty set costs nothing.
#[derive(Default, Clone)]
pub struct PluginSet {
    plugins: Vec<Arc<dyn Plugin>>,
}

impl PluginSet {
    /// A set of already built plugins.
    pub fn new(plugins: Vec<Arc<dyn Plugin>>) -> Self {
        Self { plugins }
    }

    /// No plugin is enabled.
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// The ids of the plugins, in order.
    pub fn ids(&self) -> Vec<&'static str> {
        self.plugins.iter().map(|p| p.id()).collect()
    }

    /// Every plugin's tools.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.plugins.iter().flat_map(|p| p.tools()).collect()
    }

    /// The first plugin that wants to answer this turn itself.
    pub fn claimant(&self, turn: &TurnInput) -> Option<Arc<dyn Plugin>> {
        self.plugins.iter().find(|p| p.claims(turn)).cloned()
    }

    /// How to listen now: for each field, the first plugin that has a wish decides.
    pub fn listen_policy(&self) -> ListenPolicy {
        let mut merged = ListenPolicy::default();
        for policy in self.plugins.iter().filter_map(|p| p.listen_policy()) {
            merged.languages = merged.languages.or(policy.languages);
            merged.min_end_silence_ms = merged.min_end_silence_ms.or(policy.min_end_silence_ms);
            merged.audio_graded = merged.audio_graded.or(policy.audio_graded);
            merged.min_follow_up_secs = merged.min_follow_up_secs.or(policy.min_follow_up_secs);
            merged.keep_doubtful = merged.keep_doubtful.or(policy.keep_doubtful);
            merged.nudge = merged.nudge.or(policy.nudge);
            for word in policy.vocabulary {
                if !merged.vocabulary.contains(&word) {
                    merged.vocabulary.push(word);
                }
            }
        }
        merged
    }

    /// The plugins' notes for the model as `(id, text)`.
    pub fn notes(&self) -> Vec<(String, String)> {
        self.plugins
            .iter()
            .filter_map(|p| Some((p.id().to_owned(), p.note()?)))
            .collect()
    }

    /// What the plugins would like to say on their own now.
    pub fn check_ins(&self) -> Vec<CheckIn> {
        self.plugins.iter().filter_map(|p| p.check_in()).collect()
    }

    /// Let every plugin look at a voice turn nobody claimed, before the model answers it.
    pub fn hear(&self, turn: &TurnInput) {
        for plugin in &self.plugins {
            plugin.hear(turn);
        }
    }

    /// Tell every plugin the conversation ended.
    pub fn session_ended(&self) {
        for plugin in &self.plugins {
            plugin.session_ended();
        }
    }
}

/// Each note reaches the model as `<plugin_<id>>…</plugin_<id>>`.
impl TurnNotes for PluginSet {
    fn notes(&self) -> Vec<(String, String)> {
        PluginSet::notes(self)
            .into_iter()
            .map(|(id, text)| (format!("plugin_{id}"), text))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::future::BoxFuture;

    use super::*;
    use crate::TurnReply;

    struct Fake {
        id: &'static str,
        keyword: &'static str,
        policy: Option<ListenPolicy>,
        note: Option<&'static str>,
        ended: AtomicUsize,
        answered: Mutex<Vec<String>>,
    }

    impl Fake {
        fn new(id: &'static str, keyword: &'static str) -> Self {
            Self {
                id,
                keyword,
                policy: None,
                note: None,
                ended: AtomicUsize::new(0),
                answered: Mutex::new(Vec::new()),
            }
        }
    }

    impl Plugin for Fake {
        fn id(&self) -> &'static str {
            self.id
        }
        fn claims(&self, turn: &TurnInput) -> bool {
            turn.text.contains(self.keyword)
        }
        fn answer(&self, turn: TurnInput) -> BoxFuture<'_, TurnReply> {
            self.answered.lock().unwrap().push(turn.text);
            Box::pin(async { TurnReply::default() })
        }
        fn note(&self) -> Option<String> {
            self.note.map(str::to_owned)
        }
        fn listen_policy(&self) -> Option<ListenPolicy> {
            self.policy.clone()
        }
        fn session_ended(&self) {
            self.ended.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn input(text: &str) -> TurnInput {
        TurnInput {
            text: text.into(),
            language: None,
            confidence: None,
            audio: Arc::from(Vec::new()),
        }
    }

    #[test]
    fn an_empty_set_has_no_effect() {
        let set = PluginSet::default();
        assert!(set.is_empty());
        assert!(set.tools().is_empty());
        assert!(set.claimant(&input("anything")).is_none());
        assert_eq!(set.listen_policy(), ListenPolicy::default());
        assert!(set.notes().is_empty());
        assert!(set.check_ins().is_empty());
    }

    #[test]
    fn check_ins_come_from_the_plugins_that_have_one() {
        struct Nudge;
        impl Plugin for Nudge {
            fn id(&self) -> &'static str {
                "nudge"
            }
            fn check_in(&self) -> Option<crate::CheckIn> {
                Some(crate::CheckIn {
                    kind: "tutor_due",
                    text: "Hello.".into(),
                })
            }
        }
        let set = PluginSet::new(vec![Arc::new(Fake::new("a", "x")), Arc::new(Nudge)]);
        let found = set.check_ins();
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].kind, found[0].text.as_str()), ("tutor_due", "Hello."));
    }

    #[test]
    fn the_first_plugin_that_claims_a_turn_answers_it() {
        let set = PluginSet::new(vec![
            Arc::new(Fake::new("a", "practice")),
            Arc::new(Fake::new("b", "practice")),
            Arc::new(Fake::new("c", "quiz")),
        ]);
        assert_eq!(set.ids(), ["a", "b", "c"]);
        assert_eq!(set.claimant(&input("let us practice")).unwrap().id(), "a");
        assert_eq!(set.claimant(&input("a quiz")).unwrap().id(), "c");
        assert!(set.claimant(&input("hello")).is_none());
    }

    #[test]
    fn a_claimed_turn_is_answered_by_the_claimant_only() {
        let (a, b) = (Arc::new(Fake::new("a", "x")), Arc::new(Fake::new("b", "y")));
        let set = PluginSet::new(vec![a.clone(), b.clone()]);
        let claimant = set.claimant(&input("y")).unwrap();
        drop(claimant.answer(input("y")));
        assert!(a.answered.lock().unwrap().is_empty());
        assert_eq!(*b.answered.lock().unwrap(), ["y"]);
    }

    #[test]
    fn the_listen_policy_takes_the_first_wish_for_each_field() {
        let mut a = Fake::new("a", "x");
        a.policy = Some(ListenPolicy {
            languages: Some(vec!["ja".into()]),
            min_end_silence_ms: None,
            audio_graded: Some(true),
            min_follow_up_secs: None,
            keep_doubtful: None,
            nudge: None,
            vocabulary: vec!["Kanji".into()],
        });
        let mut b = Fake::new("b", "x");
        b.policy = Some(ListenPolicy {
            languages: Some(vec!["en".into()]),
            min_end_silence_ms: Some(1200),
            audio_graded: Some(false),
            min_follow_up_secs: Some(30),
            keep_doubtful: Some(true),
            nudge: Some("Take your time.".into()),
            vocabulary: vec!["Kanji".into(), "kana".into()],
        });
        let set = PluginSet::new(vec![
            Arc::new(a),
            Arc::new(Fake::new("c", "x")),
            Arc::new(b),
        ]);
        assert_eq!(
            set.listen_policy(),
            ListenPolicy {
                languages: Some(vec!["ja".into()]),
                min_end_silence_ms: Some(1200),
                audio_graded: Some(true),
                min_follow_up_secs: Some(30),
                keep_doubtful: Some(true),
                nudge: Some("Take your time.".into()),
                vocabulary: vec!["Kanji".into(), "kana".into()],
            }
        );
    }

    #[test]
    fn notes_come_tagged_by_plugin_and_only_from_plugins_that_have_one() {
        let mut a = Fake::new("tutor", "x");
        a.note = Some("5 attempts");
        let set = PluginSet::new(vec![Arc::new(a), Arc::new(Fake::new("quiet", "x"))]);
        assert_eq!(set.notes(), [("tutor".to_owned(), "5 attempts".to_owned())]);
        assert_eq!(
            TurnNotes::notes(&set),
            [("plugin_tutor".to_owned(), "5 attempts".to_owned())]
        );
    }

    #[test]
    fn the_end_of_a_conversation_reaches_every_plugin() {
        let (a, b) = (Arc::new(Fake::new("a", "x")), Arc::new(Fake::new("b", "x")));
        let set = PluginSet::new(vec![a.clone(), b.clone()]);
        set.session_ended();
        assert_eq!(a.ended.load(Ordering::SeqCst), 1);
        assert_eq!(b.ended.load(Ordering::SeqCst), 1);
    }
}
