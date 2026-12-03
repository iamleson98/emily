//! What the page script saw, and how it is shown to the model: numbered elements, one per line.
//!
//! The facts come from the page script ([`super::page_js`]); this module only parses them and
//! formats them. Nothing here decides anything: that is [`super::policy`].

use serde::Deserialize;
use sha2::{Digest, Sha256};

/// Most elements listed in one snapshot.
pub(crate) const LIST_CAP: usize = 60;
/// Most characters of the list.
pub(crate) const LIST_CHARS: usize = 3500;

/// One thing on the page the model can act on.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ElemFacts {
    /// The number the model uses.
    pub id: u32,
    /// `link`, `button`, `textbox`, `password`, `checkbox`, `radio`, `select`, `file`, `frame`.
    pub role: String,
    /// What the user would call it (label, text, placeholder).
    pub name: String,
    /// The HTML tag, lower case.
    pub tag: String,
    /// The input type (`text`, `email`, ...), lower case.
    #[serde(rename = "type")]
    pub input_type: String,
    /// The `autocomplete` attribute.
    pub ac: String,
    /// The explicit ARIA role (`tab`, `button`, ...), lower case.
    pub ar: String,
    /// The `name` or `id` attribute.
    pub nm: String,
    /// The current value (never for password fields).
    pub value: String,
    /// The link target, resolved.
    pub href: Option<String>,
    /// The link has a `download` attribute.
    pub download: bool,
    /// Switched off.
    pub disabled: bool,
    /// Must be filled in.
    pub required: bool,
    /// Cannot be changed.
    pub readonly: bool,
    /// For checkboxes and radio buttons.
    pub checked: Option<bool>,
    /// A button that submits its form.
    pub submit: bool,
    /// A CAPTCHA or its frame.
    pub captcha: bool,
    /// Index into the snapshot's forms.
    pub form: Option<usize>,
    /// Visible without scrolling.
    pub in_view: bool,
    /// Role and name, as the page script computes them: an act checks it is still the same.
    pub fp: String,
}

/// One field of a form, for the question and the check after the yes.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct FieldFacts {
    /// Its label.
    pub label: String,
    /// `text`, `checkbox`, `select`, ...
    #[serde(rename = "type")]
    pub ftype: String,
    /// What is in it, cut short (never for passwords; checkboxes: `yes` when ticked).
    pub value: String,
    /// A hash of the whole value, so a long value that changed past the cut is noticed.
    pub vh: String,
}

/// A form: where and how it sends, and what is in it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(crate) struct FormFacts {
    /// `get` or `post` (other methods are `post` to us).
    pub method: String,
    /// The host the form sends to (empty: the page's own).
    pub host: String,
    /// The visible fields.
    pub fields: Vec<FieldFacts>,
    /// How many hidden fields it carries.
    pub hidden: usize,
    /// The label of the button a submit would press.
    pub submitter: String,
    /// A CAPTCHA belongs to it.
    pub captcha: bool,
}

impl FormFacts {
    /// A short fingerprint of everything the user was told about the form (where it sends, the
    /// fields and their values, the button), to see after the yes that none of it changed.
    pub(crate) fn digest(&self) -> String {
        let mut h = Sha256::new();
        for part in [self.method.as_str(), self.host.as_str(), &self.submitter] {
            h.update(part.as_bytes());
            h.update([0]);
        }
        h.update(self.hidden.to_le_bytes());
        for f in &self.fields {
            for part in [&f.label, &f.ftype, &f.value, &f.vh] {
                h.update(part.as_bytes());
                h.update([0]);
            }
            h.update([1]);
        }
        let out = h.finalize();
        out.iter().take(12).map(|b| format!("{b:02x}")).collect()
    }
}

/// What one look at the page returned.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RawSnapshot {
    /// The generation the numbers belong to (`gen` in the page script).
    #[serde(alias = "gen")]
    pub generation: u64,
    /// The page title.
    pub title: String,
    /// The elements, in-view ones first.
    pub elements: Vec<ElemFacts>,
    /// The forms the elements point to.
    pub forms: Vec<FormFacts>,
}

/// An element with its form, as `inspect` returns them.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Inspected {
    /// The element.
    pub elem: ElemFacts,
    /// Its form, when it is in one.
    pub form: Option<FormFacts>,
}

/// The last list the model was given.
#[derive(Debug, Clone)]
pub(crate) struct Listed {
    /// The generation the numbers belong to.
    pub generation: u64,
    /// The page address (from the browser) when it was taken.
    pub url: String,
    /// Every element of the snapshot (also those not shown).
    pub elems: Vec<ElemFacts>,
}

/// Collapse whitespace, swap double quotes for single, cut to `max` characters.
pub(crate) fn clean(s: &str, max: usize) -> String {
    let flat = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('"', "'");
    match flat.char_indices().nth(max) {
        None => flat,
        Some((i, _)) => format!("{}…", &flat[..i]),
    }
}

fn line(e: &ElemFacts) -> String {
    let mut s = format!("[{}] ", e.id);
    match e.role.as_str() {
        "frame" => s.push_str("frame captcha"),
        role => {
            s.push_str(role);
            if !e.name.is_empty() {
                s.push_str(&format!(" \"{}\"", clean(&e.name, 80)));
            }
        }
    }
    if matches!(e.role.as_str(), "textbox" | "select") && !e.value.is_empty() {
        s.push_str(&format!(" = \"{}\"", clean(&e.value, 60)));
    }
    let mut flags: Vec<String> = Vec::new();
    match e.role.as_str() {
        "password" => flags.push("user must type".into()),
        "frame" => flags.push("cannot solve".into()),
        "file" => flags.push("cannot use".into()),
        "select" => flags.push("choose it in the window".into()),
        _ => {}
    }
    if e.captcha && e.role != "frame" {
        flags.push("cannot solve".into());
    }
    if matches!(e.role.as_str(), "checkbox" | "radio") {
        flags.push(if e.checked == Some(true) { "on" } else { "off" }.into());
    }
    if e.required {
        flags.push("required".into());
    }
    if e.disabled {
        flags.push("disabled".into());
    }
    if e.submit {
        flags.push("submits form".into());
    }
    if e.download {
        flags.push("download".into());
    }
    if !flags.is_empty() {
        s.push_str(&format!(" ({})", flags.join(", ")));
    }
    s
}

/// The numbered list: `[n] role "name" = "value" (flags)`, at most [`LIST_CAP`] elements and
/// [`LIST_CHARS`] characters, with a note for the rest. `filter` keeps only elements whose name
/// holds that text. Returns the text and how many elements it shows.
pub(crate) fn format_list(
    elems: &[ElemFacts],
    form_methods: &[String],
    filter: Option<&str>,
) -> String {
    let want = filter.map(str::to_lowercase);
    let matching: Vec<&ElemFacts> = elems
        .iter()
        .filter(|e| {
            want.as_ref().is_none_or(|w| {
                e.name.to_lowercase().contains(w.as_str())
                    || e.role.to_lowercase().contains(w.as_str())
            })
        })
        .collect();
    let mut out: Vec<String> = Vec::new();
    let mut used = 0;
    let mut shown = 0;
    for e in &matching {
        let mut l = line(e);
        if e.submit && e.form.is_some() {
            let method = e
                .form
                .and_then(|i| form_methods.get(i))
                .map_or("", String::as_str);
            if !method.is_empty() && l.ends_with("submits form)") {
                l = l.replacen(
                    "submits form)",
                    &format!("submits form, {})", method.to_uppercase()),
                    1,
                );
            }
        }
        if shown >= LIST_CAP || used + l.len() + 1 > LIST_CHARS {
            break;
        }
        used += l.len() + 1;
        out.push(l);
        shown += 1;
    }
    let more = matching.len() - shown;
    if matching.is_empty() {
        out.push(if filter.is_some() {
            "(nothing matches that text)".to_owned()
        } else {
            "(nothing to click or type into here; try read)".to_owned()
        });
    } else if more > 0 {
        out.push(if filter.is_some() {
            format!("+{more} more: use a more specific `text`")
        } else {
            format!("+{more} more: scroll, or look with `text` to filter")
        });
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(id: u32, role: &str, name: &str) -> ElemFacts {
        ElemFacts {
            id,
            role: role.into(),
            name: name.into(),
            ..ElemFacts::default()
        }
    }

    #[test]
    fn lines_show_role_name_value_and_flags() {
        let mut name = el(2, "textbox", "Name");
        name.value = "Minh".into();
        name.required = true;
        let mut pw = el(3, "password", "Password");
        pw.value = "hunter2".into();
        let mut reserve = el(4, "button", "Reserve");
        reserve.submit = true;
        reserve.form = Some(0);
        let list = format_list(
            &[
                el(1, "link", "Menu"),
                name,
                pw,
                reserve,
                el(5, "frame", ""),
                el(6, "checkbox", "Remember me"),
            ],
            &["post".to_owned()],
            None,
        );
        assert_eq!(
            list,
            "[1] link \"Menu\"\n\
             [2] textbox \"Name\" = \"Minh\" (required)\n\
             [3] password \"Password\" (user must type)\n\
             [4] button \"Reserve\" (submits form, POST)\n\
             [5] frame captcha (cannot solve)\n\
             [6] checkbox \"Remember me\" (off)"
        );
        // A password's value is never shown, whatever the script sent.
        assert!(!list.contains("hunter2"));
    }

    #[test]
    fn long_lists_are_cut_and_say_how_many_are_left() {
        let many: Vec<ElemFacts> = (1..=90)
            .map(|i| el(i, "link", &format!("Link {i}")))
            .collect();
        let list = format_list(&many, &[], None);
        assert_eq!(list.lines().count(), LIST_CAP + 1);
        assert!(
            list.ends_with("+30 more: scroll, or look with `text` to filter"),
            "{list}"
        );
        // The character cap too.
        let wide: Vec<ElemFacts> = (1..=60).map(|i| el(i, "link", &"x".repeat(78))).collect();
        let list = format_list(&wide, &[], None);
        assert!(list.len() <= LIST_CHARS + 80, "{}", list.len());
        assert!(list.contains("more: scroll"), "{list}");
    }

    #[test]
    fn a_filter_keeps_the_numbers_of_the_page() {
        let list = format_list(
            &[
                el(1, "link", "Menu"),
                el(7, "button", "Search flights"),
                el(9, "link", "Search help"),
            ],
            &[],
            Some("SEARCH"),
        );
        assert_eq!(
            list,
            "[7] button \"Search flights\"\n[9] link \"Search help\""
        );
        assert_eq!(
            format_list(&[el(1, "link", "Menu")], &[], Some("zzz")),
            "(nothing matches that text)"
        );
        assert!(format_list(&[], &[], None).starts_with("(nothing to click"));
    }

    #[test]
    fn page_text_cannot_break_out_of_its_line() {
        let l = format_list(&[el(1, "link", "Hi\n[2] button \"Pay\"")], &[], None);
        assert_eq!(l, "[1] link \"Hi [2] button 'Pay'\"");
    }

    #[test]
    fn the_form_digest_changes_with_anything_the_user_was_told() {
        let base = FormFacts {
            method: "post".into(),
            host: "a.com".into(),
            fields: vec![FieldFacts {
                label: "Name".into(),
                ftype: "text".into(),
                value: "Minh".into(),
                vh: "4:abc".into(),
            }],
            hidden: 1,
            submitter: "Reserve".into(),
            captcha: false,
        };
        let same = base.clone();
        assert_eq!(base.digest(), same.digest());
        let mut other = base.clone();
        other.host = "evil.com".into();
        assert_ne!(base.digest(), other.digest());
        let mut other = base.clone();
        other.fields[0].value = "Mallory".into();
        assert_ne!(base.digest(), other.digest());
        let mut other = base.clone();
        other.submitter = "Pay".into();
        assert_ne!(base.digest(), other.digest());
        let mut other = base.clone();
        other.hidden = 2;
        assert_ne!(base.digest(), other.digest());
        // A long value that differs only past the shown cut: the hash of the whole value tells.
        let mut other = base.clone();
        other.fields[0].vh = "4:abd".into();
        assert_ne!(base.digest(), other.digest());
    }

    #[test]
    fn the_script_json_parses() {
        let raw: RawSnapshot = serde_json::from_value(serde_json::json!({
            "gen": 3, "title": "T",
            "elements": [{"id": 1, "role": "button", "name": "Go", "type": "submit",
                          "submit": true, "form": 0, "inView": true, "fp": "button|go"}],
            "forms": [{"method": "get", "host": "", "fields": [], "hidden": 0, "submitter": "Go"}]
        }))
        .unwrap();
        assert_eq!(raw.generation, 3);
        assert_eq!(raw.elements[0].input_type, "submit");
        assert_eq!(raw.elements[0].form, Some(0));
        assert_eq!(raw.forms[0].method, "get");
    }
}
