//! The order of the steps of a drill.

use super::{DrillItem, MAX_CONTRASTS, Stage};
use crate::kana::rows;

/// How many new kana are met before they are recalled.
pub(super) const GROUP: usize = 3;

/// How many words are repeated before they are recalled.
pub(super) const WORD_GROUP: usize = 3;

/// The steps of a drill and the partner kana of each contrast step (by step position).
pub(super) struct Planned {
    pub(super) steps: Vec<(usize, Stage)>,
    pub(super) contrasts: Vec<(usize, DrillItem)>,
}

/// The marked-kana family of a kana (the rule that goes with it), if it has one.
pub(super) fn family(item: &DrillItem) -> Option<String> {
    rows::rule_for(&item.key).map(|(_, short)| short)
}

/// The order of the steps.
///
/// - Items the learner has practised before are only recalled, first.
/// - New kana are met in groups, recalled in reverse. A group of marked kana (が, ざ, ぱ ...) never
///   mixes two families and starts with that family's note. After a group, one contrast step for
///   a kana in it that `confusions` asks for, up to [`MAX_CONTRASTS`] in all.
/// - Other new items are taken [`WORD_GROUP`] at a time: each is repeated, then each is
///   recalled, then one contrast step for a word that `confusions` asks for. A note starts a
///   group of its own: it comes first, then the words it is about.
pub(super) fn plan(items: &[DrillItem], confusions: &[(String, DrillItem)]) -> Planned {
    let asked = |i: &usize| !items[*i].is_note();
    let (new, review): (Vec<usize>, Vec<usize>) =
        (0..items.len()).partition(|&i| items[i].fresh || items[i].is_note());
    let review: Vec<usize> = review.into_iter().filter(asked).collect();
    let mut plan = Planned {
        steps: review.iter().map(|&i| (i, Stage::Recall)).collect(),
        contrasts: Vec::new(),
    };
    contrast_after(&mut plan, items, &review, confusions);
    let (new_kana, new_other): (Vec<usize>, Vec<usize>) =
        new.into_iter().partition(|&i| items[i].is_kana());
    plan_kana(&mut plan, items, &new_kana, confusions);
    plan_words(&mut plan, items, &new_other, confusions);
    plan
}

/// New kana: runs of the same family, met in groups of [`GROUP`] and recalled in reverse.
fn plan_kana(
    plan: &mut Planned,
    items: &[DrillItem],
    new: &[usize],
    confusions: &[(String, DrillItem)],
) {
    let mut runs: Vec<Vec<usize>> = Vec::new();
    for &i in new {
        match runs.last_mut() {
            Some(run) if family(&items[run[0]]) == family(&items[i]) => run.push(i),
            _ => runs.push(vec![i]),
        }
    }
    for run in &runs {
        if family(&items[run[0]]).is_some() {
            plan.steps.push((run[0], Stage::Note));
        }
        for group in run.chunks(GROUP) {
            plan.steps.extend(group.iter().map(|&i| (i, Stage::Meet)));
            plan.steps
                .extend(group.iter().rev().map(|&i| (i, Stage::Recall)));
            contrast_after(plan, items, group, confusions);
        }
    }
}

/// New words (and notes): groups of [`WORD_GROUP`] different texts, repeated then recalled. The
/// same text asked in two kinds is repeated once. After a group, a side-by-side step for a word in
/// it that `confusions` asks for.
fn plan_words(
    plan: &mut Planned,
    items: &[DrillItem],
    new: &[usize],
    confusions: &[(String, DrillItem)],
) {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut texts: Vec<&str> = Vec::new();
    for &i in new {
        let item = &items[i];
        let seen = texts.contains(&item.text.as_str());
        let starts_group = item.is_note() || (!seen && texts.len() >= WORD_GROUP);
        if starts_group || groups.is_empty() {
            groups.push(Vec::new());
            texts.clear();
        }
        if !seen || starts_group {
            texts.push(&item.text);
        }
        if let Some(group) = groups.last_mut() {
            group.push(i);
        }
    }
    for group in groups {
        let mut said: Vec<&str> = Vec::new();
        for &i in &group {
            if items[i].is_note() {
                plan.steps.push((i, Stage::Note));
            } else if items[i].kind.spec().repeats && !said.contains(&items[i].text.as_str()) {
                said.push(&items[i].text);
                plan.steps.push((i, Stage::Repeat));
            }
        }
        // What a word means comes before reading it, and reading before saying it; a word asked
        // two ways is not asked twice in a row (the others come between).
        let mut asked: Vec<usize> = group
            .iter()
            .copied()
            .filter(|&i| !items[i].is_note())
            .collect();
        asked.sort_by_key(|&i| items[i].kind.spec().rank);
        plan.steps
            .extend(asked.into_iter().map(|i| (i, Stage::Recall)));
        contrast_after(plan, items, &group, confusions);
    }
}

/// Add one contrast step after `group` if a wanted confusion is about one of its kana and the
/// drill has room left for it.
pub(super) fn contrast_after(
    plan: &mut Planned,
    items: &[DrillItem],
    group: &[usize],
    confusions: &[(String, DrillItem)],
) {
    if plan.contrasts.len() >= MAX_CONTRASTS {
        return;
    }
    let taken = |key: &str| {
        plan.contrasts
            .iter()
            .any(|(at, _)| items[plan.steps[*at].0].key == key)
    };
    let found = confusions.iter().find_map(|(target, partner)| {
        let at = group.iter().copied().find(|&i| items[i].key == *target)?;
        (!taken(target)).then(|| (at, partner.clone()))
    });
    if let Some((item, partner)) = found {
        plan.contrasts.push((plan.steps.len(), partner));
        plan.steps.push((item, Stage::Contrast));
    }
}
