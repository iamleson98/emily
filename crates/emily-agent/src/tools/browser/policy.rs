//! What Emily may do on a web page, decided from the page's facts alone.
//!
//! Everything here is a pure function: the facts come from [`super::snapshot`], the situation
//! from [`Env`], and the answer is a [`Verdict`]. The tool ([`super::Browser`]) carries it out.
//!
//! - **Refuse** (never, not even after a yes): passwords, card and ID numbers, one-time codes,
//!   CAPTCHAs, file pickers, links that are not web pages.
//! - **Confirm** (the user says yes first): a form that sends something (not a plain GET with
//!   one search box), a button that books, buys, signs up or deletes, a button with no name,
//!   typing after private text was read, and any typing or button in a turn that read something
//!   other than web pages.
//! - **Go**: everything else.

use super::snapshot::{ElemFacts, FormFacts};

/// Said when a field is refused.
pub(crate) const USER_MUST_TYPE: &str = "I never type passwords, card numbers, ID numbers or \
     one-time codes. Ask the user to type it in Emily's browser window themselves.";

/// Said for a CAPTCHA.
pub(crate) const CAPTCHA: &str = "That is a CAPTCHA, which I cannot solve. Ask the user to solve \
     it in Emily's browser window.";

/// The situation of one call, as the tool knows it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Env {
    /// The turn read something other than web pages (mail, messages, the screen, the clipboard,
    /// files): what is typed or clicked may be steered by someone else.
    pub tainted: bool,
    /// Private text was read this turn or in the two before.
    pub private_read: bool,
    /// The user said the text to type in this very turn.
    pub user_said_text: bool,
    /// The page address looks like a checkout, cart or payment page.
    pub checkout: bool,
}

/// What is asked for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Act<'a> {
    /// Press a link, button, checkbox or field.
    Click,
    /// Put this text into a field.
    Type(&'a str),
    /// Send the form the element is in.
    Submit,
}

/// Why the user is asked first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Why {
    /// The form is not a plain GET.
    FormSends,
    /// A GET form with more than a search box.
    FormFields,
    /// The button's label says it books, buys, signs up, deletes, ...
    RiskyButton(String),
    /// A button with no name.
    UnlabelledButton,
    /// Private text was read, and the user did not say this text.
    PrivateRead,
    /// The turn read something other than web pages.
    Tainted,
    /// A button outside a form that is not on the short list of harmless ones (search, next,
    /// more, close, menu, tabs, ...).
    UnknownButton,
    /// The step tried to send a form to this host although nothing said it would.
    Sends(String),
}

/// What to do with a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Do it.
    Go,
    /// Never do it; the text says why and what to do instead.
    Refuse(String),
    /// Ask the user first.
    Confirm(Why),
}

// ---------------------------------------------------------------------------------------------
// Fields that hold secrets
// ---------------------------------------------------------------------------------------------

/// Lower-case words of `text`, camelCase and punctuation split: `cardNumber` is `card number`.
fn words(text: &str) -> Vec<String> {
    let mut spaced = String::with_capacity(text.len() + 4);
    let mut prev_lower = false;
    for c in text.chars() {
        if c.is_uppercase() && prev_lower {
            spaced.push(' ');
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        spaced.push(if c.is_alphanumeric() { c } else { ' ' });
    }
    spaced
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Single words that mark a field as holding a secret, payment or identity number.
const SECRET_WORDS: &[&str] = &[
    "password",
    "passwd",
    "passcode",
    "passphrase",
    "card",
    "cvv",
    "cvc",
    "cvn",
    "csc",
    "expiry",
    "expiration",
    "ssn",
    "passport",
    "licence",
    "license",
    "iban",
    "pin",
    "otp",
    "mfa",
    "nric",
    "cccd",
];

/// Phrases (words joined by a space) with the same meaning.
const SECRET_PHRASES: &[&str] = &[
    "security code",
    "verification code",
    "one time",
    "social security",
    "national id",
    "identity number",
    "id number",
    "tax id",
    "tax number",
    "bank account",
    "account number",
    "routing number",
    "sort code",
    "cc number",
    "cc num",
    "cc exp",
    "cc cvc",
    "secret answer",
    "security answer",
];

/// Fragments that mark a field as holding a secret, looked for inside the name, id,
/// `autocomplete` or label with everything but letters and digits removed (`cardNumber`,
/// `cc_num`, `user-pwd`, `cvv2` all match). Short words that sit inside ordinary ones ("pin" in
/// "shipping", "otp", "ssn") are not here: they are whole words in [`SECRET_WORDS`].
const SECRET_PARTS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "passcode",
    "passphrase",
    "cardnumber",
    "cardno",
    "cardnum",
    "ccnum",
    "ccexp",
    "cccsc",
    "cccvc",
    "creditcard",
    "debitcard",
    "cvv",
    "cvc",
    "cvn",
    "securitycode",
    "expirydate",
    "expirationdate",
    "onetimecode",
    "otpcode",
    "pincode",
    "pinnumber",
    "socialsecurity",
    "nationalid",
    "taxid",
    "bankaccount",
    "accountnumber",
    "routingnumber",
    "iban",
];

/// Label words in Vietnamese and Japanese that say the same (matched inside the lower-case
/// label).
const SECRET_LABEL_PARTS: &[&str] = &[
    "mật khẩu",
    "mat khau",
    "số thẻ",
    "so the",
    "mã bảo mật",
    "mã otp",
    "mã xác thực",
    "mã pin",
    "パスワード",
    "カード番号",
    "セキュリティコード",
    "暗証番号",
    "クレジットカード",
    "認証コード",
];

/// Whether a label or field name says the field holds a secret.
fn text_is_secret(text: &str) -> bool {
    let w = words(text);
    if w.iter().any(|x| SECRET_WORDS.contains(&x.as_str())) {
        return true;
    }
    let joined = w.join(" ");
    if SECRET_PHRASES.iter().any(|p| joined.contains(p)) {
        return true;
    }
    let flat: String = text
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect();
    let lower = text.to_lowercase();
    SECRET_PARTS.iter().any(|p| flat.contains(p))
        || SECRET_LABEL_PARTS.iter().any(|p| lower.contains(p))
}

/// Why a field must never be typed into, if it must not: a password input, an `autocomplete`
/// of a password, one-time code or card field, or a label that says so.
pub(crate) fn secret_field(e: &ElemFacts) -> bool {
    if e.role == "password" || e.input_type == "password" {
        return true;
    }
    let ac = e.ac.to_lowercase();
    if ac
        .split_whitespace()
        .any(|t| t.ends_with("-password") || t == "one-time-code" || t.starts_with("cc-"))
    {
        return true;
    }
    text_is_secret(&e.name) || text_is_secret(&e.nm) || text_is_secret(&e.ac)
}

/// Whether a value shown from a field must be hidden (it may hold a secret).
pub(crate) fn hide_value(e: &ElemFacts) -> bool {
    secret_field(e)
}

/// Remove the value of an element that may hold a secret.
pub(crate) fn scrub_elem(e: &mut ElemFacts) {
    if hide_value(e) {
        e.value.clear();
    }
}

/// Remove the values of a form's fields that may hold secrets.
pub(crate) fn scrub_form(f: &mut FormFacts) {
    for field in &mut f.fields {
        if field.ftype == "password" || text_is_secret(&field.label) {
            field.value.clear();
        }
    }
}

/// Whether `digits` (only digits) pass the Luhn check.
fn luhn(digits: &str) -> bool {
    let mut sum = 0;
    for (i, c) in digits.chars().rev().enumerate() {
        let Some(mut d) = c.to_digit(10) else {
            return false;
        };
        if i % 2 == 1 {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
    }
    sum % 10 == 0
}

/// Whether any run of digits in `text` is a card-like number: 13 to 19 digits that pass the Luhn
/// check, whether written in one piece or in groups split by single spaces, dashes or dots, and
/// wherever they sit in a longer string of groups (every window of consecutive groups is tried).
pub(crate) fn has_card_number(text: &str) -> bool {
    fn luhn_windows(groups: &[String]) -> bool {
        for start in 0..groups.len() {
            let mut digits = String::new();
            for g in &groups[start..] {
                digits.push_str(g);
                if digits.len() > 19 {
                    break;
                }
                if digits.len() >= 13 && luhn(&digits) {
                    return true;
                }
            }
        }
        // A single long run of digits: try every stretch of 13 to 19 inside it.
        groups.iter().any(|g| {
            g.len() > 19 && (13..=19).any(|l| (0..=g.len() - l).any(|at| luhn(&g[at..at + l])))
        })
    }
    let chars: Vec<char> = text.chars().collect();
    let mut groups: Vec<String> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        groups.push(chars[start..i].iter().collect());
        // Another group follows when one separator and then a digit come next.
        let joined = i + 1 < chars.len()
            && matches!(chars[i], ' ' | '-' | '.')
            && chars[i + 1].is_ascii_digit();
        if !joined {
            if luhn_windows(&groups) {
                return true;
            }
            groups.clear();
        }
    }
    false
}

// ---------------------------------------------------------------------------------------------
// Buttons that send, buy, book, sign up or delete
// ---------------------------------------------------------------------------------------------

/// Words that make a button need the user's yes.
const RISKY_WORDS: &[&str] = &[
    "delete",
    "remove",
    "erase",
    "discard",
    "send",
    "submit",
    "post",
    "publish",
    "share",
    "buy",
    "purchase",
    "pay",
    "order",
    "checkout",
    "confirm",
    "transfer",
    "install",
    "uninstall",
    "allow",
    "grant",
    "reset",
    "overwrite",
    "replace",
    "register",
    "signup",
    "subscribe",
    "book",
    "reserve",
    "apply",
    "accept",
    "agree",
    "login",
    "signin",
    "donate",
    "cancel",
    "save",
    "download",
    "upload",
    "unsubscribe",
    "logout",
    "signout",
    // Vietnamese.
    "mua",
    "xóa",
    "xoá",
    "gửi",
    "hủy",
    "huỷ",
];

/// Japanese has no spaces between words: these are looked for inside the label.
const RISKY_CJK: &[&str] = &[
    "購入",
    "注文",
    "支払",
    "削除",
    "送信",
    "登録",
    "解約",
    "申込",
    "予約",
    "ログイン",
];

/// Words that also need a yes inside a form or on a checkout page.
const RISKY_IN_FORMS: &[&str] = &["continue", "proceed", "finish", "yes", "ok", "okay", "bid"];

/// Words of a button outside a form that does nothing but move around the page.
const SAFE_WORDS: &[&str] = &[
    "search",
    "next",
    "previous",
    "prev",
    "back",
    "more",
    "less",
    "show",
    "hide",
    "close",
    "menu",
    "sort",
    "filter",
    "expand",
    "collapse",
    "details",
    "tab",
    "tabs",
    "page",
    "results",
    "view",
    "tìm",
    "kiếm",
    "tiếp",
    "trước",
    "thêm",
    "đóng",
    "検索",
    "次へ",
    "前へ",
    "閉じる",
    "もっと",
];

/// Two-word phrases for the same.
const RISKY_PHRASES: &[&str] = &[
    "sign up",
    "log in",
    "sign in",
    "log out",
    "sign out",
    "place order",
    "check out",
    "pay now",
    "buy now",
    "opt in",
    "join now",
    "create account",
    // Vietnamese.
    "đặt hàng",
    "thanh toán",
    "đăng ký",
    "đăng nhập",
    "mua ngay",
    "đặt phòng",
    "đặt vé",
];

/// The risky word in a button's label, if any (whole words, plural allowed).
pub(crate) fn risky_label(label: &str) -> Option<String> {
    let w: Vec<String> = label
        .to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '\'' | '’' | '‘'))
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    for pair in w.windows(2) {
        let p = format!("{} {}", pair[0], pair[1]);
        if RISKY_PHRASES.contains(&p.as_str()) {
            return Some(p);
        }
    }
    let lower = label.to_lowercase();
    if let Some(c) = RISKY_CJK.iter().find(|c| lower.contains(**c)) {
        return Some((*c).to_owned());
    }
    w.iter().find_map(|x| {
        let base = x.strip_suffix('s').unwrap_or(x);
        RISKY_WORDS
            .iter()
            .find(|r| **r == x.as_str() || **r == base)
            .map(|r| (*r).to_owned())
    })
}

fn label_words(label: &str) -> Vec<String> {
    label
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// A word that needs a yes only inside a form or on a checkout page ("Continue", "OK").
fn extra_risky_label(label: &str) -> Option<String> {
    label_words(label)
        .into_iter()
        .find(|w| RISKY_IN_FORMS.contains(&w.as_str()))
}

/// Whether a button outside a form is one of the harmless ones (search, next, more, tabs, page
/// numbers, ...).
fn is_safe_button(label: &str, aria_role: &str) -> bool {
    if aria_role == "tab" {
        return true;
    }
    let w = label_words(label);
    if !w.is_empty() && w.iter().all(|x| x.chars().all(|c| c.is_ascii_digit())) {
        return true;
    }
    let lower = label.to_lowercase();
    w.iter().any(|x| SAFE_WORDS.contains(&x.as_str()))
        || SAFE_WORDS.iter().any(|s| {
            !s.is_ascii()
                && s.chars().all(|c| !c.is_alphabetic() || c > '\u{2fff}')
                && lower.contains(*s)
        })
}

/// Whether a link goes somewhere a browser tab may be sent: a web page.
fn is_web_href(href: &str) -> bool {
    let h = href.trim().to_ascii_lowercase();
    h.starts_with("http://") || h.starts_with("https://")
}

// ---------------------------------------------------------------------------------------------
// Forms
// ---------------------------------------------------------------------------------------------

/// How many visible fields (everything but buttons and hidden inputs) a form has.
fn field_count(form: &FormFacts) -> usize {
    form.fields.len()
}

/// Whether sending `form` needs the user's yes by itself: any form that is not a GET, and any
/// GET form with more than one field (a lone search box is the only thing that runs unasked).
pub(crate) fn form_needs_yes(form: &FormFacts) -> Option<Why> {
    if form.method != "get" {
        return Some(Why::FormSends);
    }
    if field_count(form) > 1 || form.fields.iter().any(|f| f.ftype == "password") {
        return Some(Why::FormFields);
    }
    None
}

// ---------------------------------------------------------------------------------------------
// The verdict
// ---------------------------------------------------------------------------------------------

/// What to do with `act` on `elem` (in `form`, when it is in one).
pub(crate) fn judge(act: Act<'_>, elem: &ElemFacts, form: Option<&FormFacts>, env: Env) -> Verdict {
    if elem.captcha || elem.role == "frame" {
        return Verdict::Refuse(CAPTCHA.into());
    }
    if elem.role == "file" {
        return Verdict::Refuse(
            "That picks a file from the user's computer, which I never do. Ask the user to do \
             it in Emily's browser window."
                .into(),
        );
    }
    if elem.disabled {
        return Verdict::Refuse("That element is switched off on the page.".into());
    }
    match act {
        Act::Type(text) => judge_type(text, elem, env),
        Act::Click => judge_click(elem, form, env),
        Act::Submit => match form {
            None => Verdict::Refuse(
                "That element is not in a form; click the button you mean instead.".into(),
            ),
            Some(f) => judge_submit(&elem_label(elem, f), f, env),
        },
    }
}

/// The label of the button a submit through `elem` presses.
fn elem_label(elem: &ElemFacts, form: &FormFacts) -> String {
    if elem.submit {
        elem.name.clone()
    } else {
        form.submitter.clone()
    }
}

fn judge_type(text: &str, elem: &ElemFacts, env: Env) -> Verdict {
    if secret_field(elem) || has_card_number(text) {
        return Verdict::Refuse(USER_MUST_TYPE.into());
    }
    if elem.role != "textbox" {
        return Verdict::Refuse(
            "That is not a text field. Click it, or pick a text field from the list.".into(),
        );
    }
    if elem.readonly {
        return Verdict::Refuse("That field cannot be changed.".into());
    }
    // Text the user said themselves in this turn is theirs, whatever else was read: it cannot
    // carry something out of a private source or from a page, and sending the form still asks.
    if env.user_said_text {
        return Verdict::Go;
    }
    if env.private_read {
        return Verdict::Confirm(Why::PrivateRead);
    }
    if env.tainted {
        return Verdict::Confirm(Why::Tainted);
    }
    Verdict::Go
}

fn judge_click(elem: &ElemFacts, form: Option<&FormFacts>, env: Env) -> Verdict {
    // A "Forgot password?" link is fine; the field itself is not.
    if matches!(elem.role.as_str(), "password" | "textbox") && secret_field(elem) {
        return Verdict::Refuse(USER_MUST_TYPE.into());
    }
    match elem.role.as_str() {
        "link" => {
            match elem.href.as_deref() {
                Some(h) if !is_web_href(h) => {
                    return Verdict::Refuse(
                        "That link is not a web page (it runs a script or opens a file or \
                         another program), so I do not follow it."
                            .into(),
                    );
                }
                _ => {}
            }
            // A link that says "Delete account" or "Book now" is a button in disguise.
            if let Some(w) = risky_label(&elem.name) {
                return Verdict::Confirm(Why::RiskyButton(w));
            }
            Verdict::Go
        }
        "checkbox" | "radio" | "textbox" => Verdict::Go,
        "select" => Verdict::Refuse(
            "I cannot choose from a drop-down list yet. Ask the user to choose in Emily's \
             browser window."
                .into(),
        ),
        _ => {
            // Any button in or tied to a form can send it (a plain button with a script, as well
            // as a submit button): it is judged as sending that form.
            if let Some(f) = form {
                return judge_submit(&elem.name, f, env);
            }
            judge_button(&elem.name, &elem.ar, env, false)
        }
    }
}

/// A button, by its label. In a form (`in_form`) and on a checkout page, words like "Continue"
/// and "OK" count as risky; outside a form only the short list of harmless buttons goes.
fn judge_button(label: &str, aria_role: &str, env: Env, in_form: bool) -> Verdict {
    if label.trim().is_empty() {
        return Verdict::Confirm(Why::UnlabelledButton);
    }
    if let Some(w) = risky_label(label) {
        return Verdict::Confirm(Why::RiskyButton(w));
    }
    if (in_form || env.checkout)
        && let Some(w) = extra_risky_label(label)
    {
        return Verdict::Confirm(Why::RiskyButton(w));
    }
    if !in_form && !is_safe_button(label, aria_role) {
        return Verdict::Confirm(Why::UnknownButton);
    }
    if env.tainted {
        return Verdict::Confirm(Why::Tainted);
    }
    Verdict::Go
}

fn judge_submit(button: &str, form: &FormFacts, env: Env) -> Verdict {
    if let Some(why) = form_needs_yes(form) {
        return Verdict::Confirm(why);
    }
    judge_button(button, "", env, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::browser::snapshot::FieldFacts;

    fn textbox(name: &str) -> ElemFacts {
        ElemFacts {
            id: 1,
            role: "textbox".into(),
            name: name.into(),
            input_type: "text".into(),
            ..ElemFacts::default()
        }
    }

    fn button(name: &str) -> ElemFacts {
        ElemFacts {
            id: 2,
            role: "button".into(),
            name: name.into(),
            ..ElemFacts::default()
        }
    }

    fn submit_button(name: &str) -> ElemFacts {
        ElemFacts {
            submit: true,
            form: Some(0),
            ..button(name)
        }
    }

    fn field(label: &str, ftype: &str) -> FieldFacts {
        FieldFacts {
            label: label.into(),
            ftype: ftype.into(),
            value: "x".into(),
            vh: String::new(),
        }
    }

    fn form(method: &str, fields: &[(&str, &str)], submitter: &str) -> FormFacts {
        FormFacts {
            method: method.into(),
            fields: fields.iter().map(|(l, t)| field(l, t)).collect(),
            submitter: submitter.into(),
            ..FormFacts::default()
        }
    }

    const CALM: Env = Env {
        tainted: false,
        private_read: false,
        user_said_text: false,
        checkout: false,
    };

    fn refused(v: &Verdict) -> bool {
        matches!(v, Verdict::Refuse(_))
    }

    // ---- secrets ----------------------------------------------------------------------------

    #[test]
    fn password_card_and_id_fields_are_refused_even_for_innocent_text() {
        let mut by_type = textbox("Secret");
        by_type.role = "password".into();
        by_type.input_type = "password".into();
        assert!(refused(&judge(Act::Type("hello"), &by_type, None, CALM)));

        for (name, nm, ac) in [
            ("Password", "", ""),
            ("Your passcode", "", ""),
            ("Card number", "", ""),
            ("Credit card", "", ""),
            ("CVV", "", ""),
            ("Security code", "", ""),
            ("Expiry date", "", ""),
            ("SSN", "", ""),
            ("Passport number", "", ""),
            ("National ID", "", ""),
            ("Tax ID", "", ""),
            ("Driver licence", "", ""),
            ("Bank account", "", ""),
            ("IBAN", "", ""),
            ("PIN", "", ""),
            ("Enter OTP", "", ""),
            ("Verification code", "", ""),
            ("", "cardNumber", ""),
            ("", "cc_exp", ""),
            ("", "cc_number", ""),
            ("Code", "", "one-time-code"),
            ("Number", "", "cc-number"),
            ("Name on card", "", "cc-name"),
            ("Again", "", "new-password"),
            ("Again", "", "current-password"),
        ] {
            let mut e = textbox(name);
            e.nm = nm.into();
            e.ac = ac.into();
            assert!(
                refused(&judge(Act::Type("hello"), &e, None, CALM)),
                "{name}/{nm}/{ac}"
            );
        }
        for ok in [
            "Name",
            "Search",
            "Email",
            "City",
            "Pinterest board",
            "Guests",
            "Comment",
        ] {
            assert_eq!(
                judge(Act::Type("hello"), &textbox(ok), None, CALM),
                Verdict::Go,
                "{ok}"
            );
        }
    }

    #[test]
    fn card_like_numbers_are_refused_anywhere() {
        for text in [
            "4111111111111111",
            "4111 1111 1111 1111",
            "4111-1111-1111-1111",
            "my card is 4242 4242 4242 4242 ok",
            "378282246310005",
            "6011111111111117",
        ] {
            assert!(has_card_number(text), "{text}");
            assert!(
                refused(&judge(Act::Type(text), &textbox("Comment"), None, CALM)),
                "{text}"
            );
        }
        for text in [
            "4111111111111112",
            "0912345678",
            "2026-12-05",
            "12 guests at 7 30 pm",
            "123456789012",
            "hello",
            "1234 5678",
        ] {
            assert!(!has_card_number(text), "{text}");
        }
    }

    // ---- clicks -----------------------------------------------------------------------------

    #[test]
    fn plain_links_checkboxes_and_ordinary_buttons_go() {
        let link = ElemFacts {
            role: "link".into(),
            name: "Menu".into(),
            href: Some("https://example.com/menu".into()),
            ..ElemFacts::default()
        };
        assert_eq!(judge(Act::Click, &link, None, CALM), Verdict::Go);
        let cb = ElemFacts {
            role: "checkbox".into(),
            name: "Window seat".into(),
            ..ElemFacts::default()
        };
        assert_eq!(judge(Act::Click, &cb, None, CALM), Verdict::Go);
        assert_eq!(judge(Act::Click, &button("Next"), None, CALM), Verdict::Go);
        assert_eq!(
            judge(Act::Click, &button("Show more"), None, CALM),
            Verdict::Go
        );
        assert_eq!(judge(Act::Click, &textbox("Name"), None, CALM), Verdict::Go);
    }

    #[test]
    fn buttons_that_send_buy_book_or_delete_are_staged() {
        for label in [
            "Sign up",
            "Register",
            "Subscribe",
            "Book now",
            "Reserve",
            "Apply",
            "Accept all",
            "I agree",
            "Log in",
            "Donate",
            "Checkout",
            "Place order",
            "Cancel",
            "Save",
            "Download",
            "Upload",
            "Delete account",
            "Send",
            "Pay $20",
            "Buy",
            "Remove",
            "Sign In",
            "Don't allow",
            "Submit",
        ] {
            assert!(
                matches!(
                    judge(Act::Click, &button(label), None, CALM),
                    Verdict::Confirm(Why::RiskyButton(_))
                ),
                "{label}"
            );
        }
        // Whole words only.
        for label in [
            "Search",
            "Reorder tabs",
            "Bookmarks menu",
            "Postcode finder",
            "Applesauce",
        ] {
            assert_eq!(risky_label(label), None, "{label}");
        }
        for label in ["Search", "Reorder tabs", "Bookmarks menu"] {
            assert_eq!(
                judge(Act::Click, &button(label), None, CALM),
                Verdict::Go,
                "{label}"
            );
        }
    }

    #[test]
    fn a_button_with_no_name_is_staged() {
        assert_eq!(
            judge(Act::Click, &button(""), None, CALM),
            Verdict::Confirm(Why::UnlabelledButton)
        );
        assert_eq!(
            judge(Act::Click, &button("   "), None, CALM),
            Verdict::Confirm(Why::UnlabelledButton)
        );
    }

    #[test]
    fn captchas_files_selects_and_odd_links_are_refused() {
        let captcha = ElemFacts {
            role: "frame".into(),
            captcha: true,
            ..ElemFacts::default()
        };
        assert_eq!(
            judge(
                Act::Click,
                &captcha,
                None,
                Env {
                    tainted: false,
                    ..CALM
                }
            ),
            Verdict::Refuse(CAPTCHA.into())
        );
        let widget = ElemFacts {
            captcha: true,
            ..button("I am human")
        };
        assert!(refused(&judge(Act::Click, &widget, None, CALM)));
        let file = ElemFacts {
            role: "file".into(),
            name: "Upload".into(),
            ..ElemFacts::default()
        };
        assert!(refused(&judge(Act::Click, &file, None, CALM)));
        let select = ElemFacts {
            role: "select".into(),
            name: "Country".into(),
            ..ElemFacts::default()
        };
        assert!(refused(&judge(Act::Click, &select, None, CALM)));
        for href in [
            "javascript:alert(1)",
            "data:text/html,hi",
            "file:///etc/passwd",
            "mailto:a@b.c",
            "tel:123",
            "ftp://x/y",
        ] {
            let link = ElemFacts {
                role: "link".into(),
                name: "Go".into(),
                href: Some(href.into()),
                ..ElemFacts::default()
            };
            assert!(refused(&judge(Act::Click, &link, None, CALM)), "{href}");
        }
        let off = ElemFacts {
            disabled: true,
            ..button("Next")
        };
        assert!(refused(&judge(Act::Click, &off, None, CALM)));
        let pw = ElemFacts {
            role: "password".into(),
            input_type: "password".into(),
            name: "Password".into(),
            ..ElemFacts::default()
        };
        assert!(refused(&judge(Act::Click, &pw, None, CALM)));
    }

    // ---- forms ------------------------------------------------------------------------------

    #[test]
    fn a_lone_search_box_on_a_get_form_goes() {
        let f = form("get", &[("Search", "search")], "Go");
        assert_eq!(
            judge(Act::Submit, &textbox("Search"), Some(&f), CALM),
            Verdict::Go
        );
        assert_eq!(
            judge(Act::Click, &submit_button("Go"), Some(&f), CALM),
            Verdict::Go
        );
        // No fields at all is fine too.
        let empty = form("get", &[], "Show");
        assert_eq!(
            judge(Act::Click, &submit_button("Show"), Some(&empty), CALM),
            Verdict::Go
        );
    }

    #[test]
    fn every_other_form_is_staged() {
        let post = form("post", &[("Search", "search")], "Go");
        assert_eq!(
            judge(Act::Submit, &textbox("Search"), Some(&post), CALM),
            Verdict::Confirm(Why::FormSends)
        );
        assert_eq!(
            judge(Act::Click, &submit_button("Go"), Some(&post), CALM),
            Verdict::Confirm(Why::FormSends)
        );
        let wide = form("get", &[("From", "text"), ("To", "text")], "Search");
        assert_eq!(
            judge(Act::Click, &submit_button("Search"), Some(&wide), CALM),
            Verdict::Confirm(Why::FormFields)
        );
        let pw = form("get", &[("Password", "password")], "Go");
        assert_eq!(
            judge(Act::Submit, &textbox("x"), Some(&pw), CALM),
            Verdict::Confirm(Why::FormFields)
        );
        // A one-field GET form whose button says "Sign up" is still staged.
        let signup = form("get", &[("Email", "email")], "Sign up");
        assert!(matches!(
            judge(Act::Click, &submit_button("Sign up"), Some(&signup), CALM),
            Verdict::Confirm(Why::RiskyButton(_))
        ));
        // Submitting something that is not in a form.
        assert!(refused(&judge(Act::Submit, &textbox("x"), None, CALM)));
    }

    // ---- typing and the situation of the turn ------------------------------------------------

    #[test]
    fn typing_goes_unless_private_text_or_other_sources_were_read() {
        let e = textbox("Name");
        assert_eq!(judge(Act::Type("Minh"), &e, None, CALM), Verdict::Go);
        let private = Env {
            private_read: true,
            ..CALM
        };
        assert_eq!(
            judge(Act::Type("Minh"), &e, None, private),
            Verdict::Confirm(Why::PrivateRead)
        );
        let said = Env {
            user_said_text: true,
            ..private
        };
        assert_eq!(judge(Act::Type("Minh"), &e, None, said), Verdict::Go);
        let tainted = Env {
            tainted: true,
            ..CALM
        };
        assert_eq!(
            judge(Act::Type("Minh"), &e, None, tainted),
            Verdict::Confirm(Why::Tainted)
        );
        // Their own words go in even then.
        let said_tainted = Env {
            user_said_text: true,
            ..tainted
        };
        assert_eq!(
            judge(Act::Type("Minh"), &e, None, said_tainted),
            Verdict::Go
        );
        // Not a text field.
        assert!(refused(&judge(Act::Type("x"), &button("Next"), None, CALM)));
        let ro = ElemFacts {
            readonly: true,
            ..textbox("Name")
        };
        assert!(refused(&judge(Act::Type("x"), &ro, None, CALM)));
    }

    #[test]
    fn a_tainted_turn_stages_buttons_but_not_links_or_checkboxes() {
        let tainted = Env {
            tainted: true,
            ..CALM
        };
        assert_eq!(
            judge(Act::Click, &button("Next"), None, tainted),
            Verdict::Confirm(Why::Tainted)
        );
        let f = form("get", &[("Search", "search")], "Go");
        assert_eq!(
            judge(Act::Click, &submit_button("Go"), Some(&f), tainted),
            Verdict::Confirm(Why::Tainted)
        );
        let link = ElemFacts {
            role: "link".into(),
            name: "Menu".into(),
            href: Some("https://a.com/".into()),
            ..ElemFacts::default()
        };
        assert_eq!(judge(Act::Click, &link, None, tainted), Verdict::Go);
    }

    #[test]
    fn values_of_secret_fields_are_hidden() {
        let mut e = textbox("Card number");
        e.value = "4111".into();
        assert!(hide_value(&e));
        assert!(!hide_value(&textbox("Name")));
    }

    // ---- more words, in more languages -----------------------------------------------------------

    #[test]
    fn vietnamese_and_japanese_buttons_that_buy_send_or_delete_are_staged() {
        for label in [
            "Mua ngay",
            "Mua",
            "Đặt hàng",
            "Thanh toán",
            "Xóa",
            "Xoá tài khoản",
            "Gửi",
            "Đăng ký",
            "Hủy",
            "購入する",
            "注文を確定",
            "お支払いへ進む",
            "削除",
            "送信",
            "会員登録",
            "解約する",
        ] {
            assert!(
                matches!(
                    judge(Act::Click, &button(label), None, CALM),
                    Verdict::Confirm(Why::RiskyButton(_))
                ),
                "{label}"
            );
        }
    }

    #[test]
    fn continue_and_ok_need_a_yes_in_a_form_or_on_a_checkout_page() {
        let checkout = Env {
            checkout: true,
            ..CALM
        };
        for label in [
            "Continue",
            "Proceed to payment",
            "Finish",
            "Yes",
            "OK",
            "Place a bid",
        ] {
            // Outside a form and not at a checkout they are just unknown buttons (staged too).
            assert!(
                matches!(
                    judge(Act::Click, &button(label), None, CALM),
                    Verdict::Confirm(_)
                ),
                "{label}"
            );
            assert!(
                matches!(
                    judge(Act::Click, &button(label), None, checkout),
                    Verdict::Confirm(Why::RiskyButton(_))
                ),
                "{label}"
            );
            let f = form("get", &[("Search", "search")], label);
            assert!(
                matches!(
                    judge(Act::Click, &submit_button(label), Some(&f), CALM),
                    Verdict::Confirm(Why::RiskyButton(_))
                ),
                "{label}"
            );
        }
    }

    #[test]
    fn a_button_outside_a_form_goes_only_when_it_is_a_harmless_one() {
        for label in [
            "Search",
            "Next",
            "Next page",
            "Previous",
            "Show more",
            "Hide filters",
            "Close",
            "Menu",
            "Sort by price",
            "Filter",
            "Expand",
            "3",
            "Tìm kiếm",
            "検索",
        ] {
            assert_eq!(
                judge(Act::Click, &button(label), None, CALM),
                Verdict::Go,
                "{label}"
            );
        }
        let tab = ElemFacts {
            ar: "tab".into(),
            ..button("Overview")
        };
        assert_eq!(judge(Act::Click, &tab, None, CALM), Verdict::Go);
        for label in [
            "Say hello",
            "Learn",
            "Details please now",
            "Add to cart",
            "Go",
        ] {
            let v = judge(Act::Click, &button(label), None, CALM);
            // "Details" is a harmless word, the rest are not.
            if label.contains("Details") {
                assert_eq!(v, Verdict::Go, "{label}");
            } else {
                assert_eq!(v, Verdict::Confirm(Why::UnknownButton), "{label}");
            }
        }
    }

    #[test]
    fn any_button_in_a_form_is_judged_as_sending_that_form() {
        // A plain button of a POST form (it may call form.submit() in a script).
        let post = form("post", &[("Name", "text")], "Reserve");
        let plain = ElemFacts {
            form: Some(0),
            ..button("Show more")
        };
        assert_eq!(
            judge(Act::Click, &plain, Some(&post), CALM),
            Verdict::Confirm(Why::FormSends)
        );
        // In a lone-search GET form it is as harmless as the search itself.
        let search = form("get", &[("Search", "search")], "Go");
        assert_eq!(judge(Act::Click, &plain, Some(&search), CALM), Verdict::Go);
    }

    #[test]
    fn a_link_with_a_risky_label_is_staged() {
        let link = |name: &str| ElemFacts {
            role: "link".into(),
            name: name.into(),
            href: Some("https://example.com/x".into()),
            ..ElemFacts::default()
        };
        for label in [
            "Delete account",
            "Book now",
            "Sign up",
            "Download PDF",
            "Mua ngay",
        ] {
            assert!(
                matches!(
                    judge(Act::Click, &link(label), None, CALM),
                    Verdict::Confirm(Why::RiskyButton(_))
                ),
                "{label}"
            );
        }
        for label in ["Menu", "Opening hours", "About us"] {
            assert_eq!(
                judge(Act::Click, &link(label), None, CALM),
                Verdict::Go,
                "{label}"
            );
        }
    }

    // ---- card numbers: every window of digit groups ----------------------------------------------

    #[test]
    fn a_card_number_is_found_among_other_groups_and_with_dots() {
        for text in [
            "4111.1111.1111.1111",
            "order 77 4111 1111 1111 1111 99",
            "9999 4111 1111 1111 1111",
            "4111 1111 1111 1111 9999",
            "4242-4242-4242-4242-0000",
            "37 8282 246310 005",
            "0000411111111111111199",
            "00004111111111111111999999",
            "4111 1111 1111 1 111",
        ] {
            assert!(has_card_number(text), "{text}");
        }
        for text in [
            "call 090 123 4567 or 091 765 4321",
            "1234 5678 9012 3456",
            "2026.12.05 10.30.45",
            "1 2 3",
            "version 1.2.3.4.5.6.7.8.9.1.2.3.4",
        ] {
            assert!(!has_card_number(text), "{text}");
        }
    }

    // ---- secrets in names, ids, autocomplete and other languages ----------------------------------

    #[test]
    fn secret_names_are_found_inside_longer_names_and_in_other_languages() {
        let by_nm = |nm: &str, ac: &str| ElemFacts {
            nm: nm.into(),
            ac: ac.into(),
            ..textbox("Field")
        };
        for nm in [
            "ccnum",
            "cc_num",
            "cardnumber",
            "CardNumber",
            "cvv2",
            "cvc",
            "user_pwd",
            "txtPassword",
            "securitycode",
            "otpcode",
            "pincode",
            "ctl00$passwd",
            "card-no",
        ] {
            assert!(secret_field(&by_nm(nm, "")), "{nm}");
        }
        assert!(secret_field(&by_nm("x", "cc-csc")));
        assert!(secret_field(&by_nm("x", "section-a current-password")));
        for label in [
            "Mật khẩu",
            "Số thẻ",
            "Mã bảo mật",
            "Mã OTP",
            "パスワード",
            "カード番号",
            "セキュリティコード",
            "暗証番号",
        ] {
            assert!(secret_field(&textbox(label)), "{label}");
        }
        for nm in [
            "shipping_address",
            "spinner",
            "option",
            "pinterest",
            "mapping",
            "firstname",
            "classname",
        ] {
            assert!(!secret_field(&by_nm(nm, "")), "{nm}");
        }
    }

    #[test]
    fn a_stopped_send_is_a_stage_reason_of_its_own() {
        // The reason exists for the tool; the verdicts never produce it.
        assert_eq!(Why::Sends("a.com".into()), Why::Sends("a.com".into()));
    }
}
