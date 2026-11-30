//! What `ui_look` and `ui_act` on Windows never touch or must ask about first: the same policy
//! as the Mac tool (`mac/control/ui.rs`), with Windows process names instead of bundle ids and
//! Windows keys (Ctrl is the "command" key of the Mac policy).
//!
//! Plain Rust, no PowerShell: tested on every system.

use crate::error::AgentError;

// ---------------------------------------------------------------------------------------------
// Roles: Mac accessibility roles and UI Automation control types, one table
// ---------------------------------------------------------------------------------------------

/// One kind of element, in the words of both systems.
pub(crate) struct Role {
    /// The UI Automation control type (what the script reports).
    pub uia: &'static str,
    /// The Mac role it stands for (`mac/control/ui.rs`).
    #[allow(dead_code)]
    pub mac: &'static str,
    /// What the model reads: the same word on both systems.
    pub label: &'static str,
    /// Listed by `ui_look` and a possible target of `ui_act` (read by the tests; the scripts
    /// carry the same list).
    #[allow(dead_code)]
    pub actionable: bool,
    /// Text can be typed into it.
    pub text_input: bool,
}

const fn role(
    uia: &'static str,
    mac: &'static str,
    label: &'static str,
    actionable: bool,
    text_input: bool,
) -> Role {
    Role {
        uia,
        mac,
        label,
        actionable,
        text_input,
    }
}

/// The vocabulary. Mac `AXPopUpButton` is a UI Automation `ComboBox`; Mac tabs are radio
/// buttons, here `TabItem`s (`tab`).
pub(crate) const ROLES: &[Role] = &[
    role("Button", "AXButton", "button", true, false),
    role("CheckBox", "AXCheckBox", "checkbox", true, false),
    role("RadioButton", "AXRadioButton", "radio button", true, false),
    role("Edit", "AXTextField", "text field", true, true),
    role("Document", "AXTextArea", "text area", true, true),
    role("ComboBox", "AXComboBox", "combo box", true, true),
    role("SplitButton", "AXMenuButton", "menu button", true, false),
    role("Hyperlink", "AXLink", "link", true, false),
    role("Slider", "AXSlider", "slider", true, false),
    role("Spinner", "AXIncrementor", "stepper", true, false),
    role("ListItem", "AXRow", "row", true, false),
    role("DataItem", "AXCell", "cell", true, false),
    role("TreeItem", "AXRow", "row", true, false),
    role("TabItem", "AXRadioButton", "tab", true, false),
    role("Text", "AXStaticText", "text", false, false),
    role("MenuItem", "AXMenuItem", "menu item", false, false),
];

fn find_role(uia: &str) -> Option<&'static Role> {
    ROLES.iter().find(|r| r.uia == uia)
}

/// The word the model reads for a control type (`Edit` is a "text field").
pub(crate) fn role_label(uia: &str, secure: bool) -> String {
    if secure {
        return "secure text field".into();
    }
    find_role(uia).map_or_else(|| uia.to_owned(), |r| r.label.to_owned())
}

/// Whether text can be typed into this control type.
pub(crate) fn is_text_role(uia: &str) -> bool {
    find_role(uia).is_some_and(|r| r.text_input)
}

/// The control types `ui_look` lists (the script has the same list).
#[cfg(test)]
pub(crate) fn actionable_roles() -> Vec<&'static str> {
    ROLES
        .iter()
        .filter(|r| r.actionable)
        .map(|r| r.uia)
        .collect()
}

/// The control types that take typed text (the script has the same list).
#[cfg(test)]
pub(crate) fn text_roles() -> Vec<&'static str> {
    ROLES
        .iter()
        .filter(|r| r.text_input)
        .map(|r| r.uia)
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Apps Emily never touches
// ---------------------------------------------------------------------------------------------

pub(crate) const BLOCKED_MESSAGE: &str = "I do not operate password, permission or security prompts, or my own settings. \
     Tell the user to do that step themselves.";

/// Lowercase, trimmed, without `.exe`: the form every list below uses.
pub(crate) fn norm_app(name: &str) -> String {
    let n = name.trim().to_lowercase();
    n.strip_suffix(".exe").map_or(n.clone(), str::to_owned)
}

/// Processes (lowercase) whose windows are password, sign-in or permission prompts.
const BLOCKED_APPS: &[&str] = &[
    "consent",
    "logonui",
    "lockapp",
    "winlogon",
    "credentialuibroker",
    "credwiz",
    "securityhealthui",
    "securityhealthsystray",
    "windowsdefender",
    "msascui",
    "msascuil",
    "passwords",
];

/// Window-title words (lowercase) of the same prompts.
const BLOCKED_TITLES: &[&str] = &[
    "user account control",
    "windows security",
    "windows hello",
    "credential manager",
];

/// Whether a process is a password manager: `ui_look` would read revealed passwords and
/// one-time codes to the model. `name` is lowercase.
pub(crate) fn is_password_manager(name: &str) -> bool {
    const NAME_PARTS: &[&str] = &[
        "1password",
        "bitwarden",
        "dashlane",
        "keepass",
        "enpass",
        "lastpass",
        "nordpass",
        "proton pass",
        "protonpass",
        "roboform",
        "keeper",
        "keychain",
    ];
    name == "passwords" || NAME_PARTS.iter().any(|p| name.contains(p))
}

/// Whether this is the Settings app, or a tool that changes the system (registry editor, group
/// policy, management console, system configuration): never acted on.
fn is_system_settings(name: &str) -> bool {
    matches!(
        name,
        "systemsettings"
            | "settings"
            | "regedit"
            | "mmc"
            | "gpedit"
            | "secpol"
            | "msconfig"
            | "control"
    )
}

/// Window-title words of the Settings pages `ui_look` does not read.
const SETTINGS_SECRET_WORDS: &[&str] = &[
    "privacy",
    "security",
    "password",
    "passkey",
    "sign-in",
    "sign in",
    "windows hello",
    "lock screen",
    "accounts",
    "bitlocker",
    "credential",
];

/// Whether `app` (with its front window title) is off limits: Emily herself, a password manager
/// or a security prompt, always; Settings and system tools when `acting` (Emily never changes
/// permissions or settings through the UI) or, when only looking, on their sensitive pages.
pub(crate) fn is_blocked_app(app: &str, window: &str, display_name: &str, acting: bool) -> bool {
    let a = norm_app(app);
    let w = window.to_lowercase();
    if a.is_empty() && w.is_empty() {
        return false;
    }
    if a == "emily"
        || (!a.is_empty() && a == norm_app(display_name))
        || BLOCKED_APPS.contains(&a.as_str())
        || BLOCKED_TITLES.iter().any(|t| w.contains(t))
        || is_password_manager(&a)
    {
        return true;
    }
    if is_system_settings(&a) {
        if acting {
            return true;
        }
        return SETTINGS_SECRET_WORDS.iter().any(|k| w.contains(k));
    }
    false
}

/// The name an app was asked for, before anything runs (the window is known only after the
/// script looked).
pub(crate) fn check_app_allowed(
    app: Option<&str>,
    display_name: &str,
    acting: bool,
) -> Result<(), AgentError> {
    match app {
        Some(a) if is_blocked_app(a, "", display_name, acting) => {
            Err(AgentError::tool(BLOCKED_MESSAGE))
        }
        _ => Ok(()),
    }
}

/// Terminal-like, editor, automation and messaging apps (lowercase process names): a typed line
/// or a key there runs a command or sends a message, so every type, key and click is staged for
/// the user's yes.
const STAGE_ALWAYS_APPS: &[&str] = &[
    // Terminals.
    "windowsterminal",
    "wt",
    "cmd",
    "conhost",
    "openconsole",
    "powershell",
    "pwsh",
    "powershell_ise",
    "mintty",
    "putty",
    "kitty",
    "alacritty",
    "wezterm",
    "wezterm-gui",
    "hyper",
    "ghostty",
    "warp",
    "tabby",
    "wsl",
    "wslhost",
    "bash",
    "ubuntu",
    // Editors, IDEs and automation tools: a menu or key there runs code.
    "code",
    "code - insiders",
    "cursor",
    "zed",
    "devenv",
    "idea64",
    "idea",
    "pycharm64",
    "webstorm64",
    "goland64",
    "clion64",
    "rider64",
    "rubymine64",
    "phpstorm64",
    "datagrip64",
    "studio64",
    "notepad++",
    "sublime_text",
    "autohotkey",
    "autohotkey32",
    "autohotkey64",
    "autohotkeyu32",
    "autohotkeyu64",
    "powertoys.powerlauncher",
    "flow.launcher",
    "keypirinha",
    "taskmgr",
    // Mail and messaging.
    "outlook",
    "olk",
    "hxoutlook",
    "mail",
    "thunderbird",
    "whatsapp",
    "whatsapp.root",
    "telegram",
    "signal",
    "slack",
    "discord",
    "zalo",
    "messenger",
    "teams",
    "ms-teams",
    "msteams",
    "skype",
    "viber",
    "wechat",
    "lark",
    "feishu",
];

/// Whether every type, key and click in this app needs the user's yes.
pub(crate) fn stages_always(app: &str) -> bool {
    STAGE_ALWAYS_APPS.contains(&norm_app(app).as_str())
}

/// Editors and IDEs (lowercase process names): in trust mode they are ordinary apps, unlike
/// terminals, automation tools and messaging apps.
pub(crate) fn is_editor(app: &str) -> bool {
    const NAMES: &[&str] = &[
        "code",
        "code - insiders",
        "cursor",
        "zed",
        "devenv",
        "idea64",
        "idea",
        "pycharm64",
        "webstorm64",
        "goland64",
        "clion64",
        "rider64",
        "rubymine64",
        "phpstorm64",
        "datagrip64",
        "studio64",
        "notepad++",
        "sublime_text",
    ];
    NAMES.contains(&norm_app(app).as_str())
}

/// File Explorer.
pub(crate) fn is_explorer(app: &str) -> bool {
    norm_app(app) == "explorer"
}

/// Web browsers, mail and messaging apps: what they show was written by someone else.
pub(crate) fn shows_outside_content(app: &str) -> bool {
    const NAMES: &[&str] = &[
        "chrome",
        "msedge",
        "firefox",
        "brave",
        "opera",
        "opera_gx",
        "vivaldi",
        "chromium",
        "arc",
        "iexplore",
        "duckduckgo",
        "waterfox",
        "librewolf",
        "zen",
        "outlook",
        "olk",
        "hxoutlook",
        "mail",
        "thunderbird",
        "whatsapp",
        "whatsapp.root",
        "telegram",
        "signal",
        "slack",
        "discord",
        "zalo",
        "messenger",
        "teams",
        "ms-teams",
        "msteams",
        "skype",
        "viber",
        "wechat",
    ];
    NAMES.contains(&norm_app(app).as_str())
}

// ---------------------------------------------------------------------------------------------
// Risky words and field names
// ---------------------------------------------------------------------------------------------

/// Words that make an action need the user's yes (matched on whole words, ignoring case).
const RISKY_WORDS: &[&str] = &[
    "delete",
    "remove",
    "erase",
    "trash",
    "empty",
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
    "format",
    "overwrite",
    "replace",
    "quit",
    "exit",
    "restart",
    "logout",
    "signout",
    "shutdown",
    "run",
    "execute",
    "evaluate",
];

/// Two-word phrases that are risky although neither word is.
const RISKY_PHRASES: &[&str] = &[
    "sign out",
    "log out",
    "shut down",
    "dont save",
    "force quit",
    "end task",
    "recycle bin",
];

/// The risky word in a label or menu path, if any.
pub(crate) fn risky_word(text: &str) -> Option<String> {
    let lowered: String = text
        .chars()
        .filter(|c| !matches!(c, '\'' | '’' | '‘'))
        .flat_map(char::to_lowercase)
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let words: Vec<&str> = lowered.split_whitespace().collect();
    for pair in words.windows(2) {
        let p = format!("{} {}", pair[0], pair[1]);
        if RISKY_PHRASES.contains(&p.as_str()) {
            return Some(p);
        }
    }
    for w in &words {
        let base = w.strip_suffix('s').unwrap_or(w);
        if let Some(hit) = RISKY_WORDS.iter().find(|r| **r == *w || **r == base) {
            return Some((*hit).to_owned());
        }
    }
    None
}

/// Whether `text` contains `word` as a whole word (ignoring case).
fn has_word(text: &str, word: &str) -> bool {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w == word)
}

/// [`risky_word`] plus the words that are risky only in some apps: "open" in File Explorer (it
/// launches files) and "paste" where pasted text is then run (terminals, editors, automation).
pub(crate) fn risky_word_in(text: &str, app: &str) -> Option<String> {
    if let Some(w) = risky_word(text) {
        return Some(w);
    }
    if is_explorer(app) && has_word(text, "open") {
        return Some("open".into());
    }
    if stages_always(app) && has_word(text, "paste") {
        return Some("paste".into());
    }
    None
}

/// Words in a field name that say it holds a secret.
pub(crate) fn is_password_name(name: &str) -> bool {
    let n = name.to_lowercase();
    ["password", "passcode", "passphrase"]
        .iter()
        .any(|k| n.contains(k))
}

/// Words in a field name that say it holds payment or identity numbers.
pub(crate) fn is_sensitive_field_name(name: &str) -> bool {
    let n = name.to_lowercase();
    [
        "card number",
        "credit card",
        "cvv",
        "cvc",
        "security code",
        "social security",
    ]
    .iter()
    .any(|k| n.contains(k))
        || n.split(|c: char| !c.is_alphanumeric())
            .any(|w| w == "pin" || w == "ssn")
}

// ---------------------------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------------------------

/// A parsed key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyPress {
    /// `ctrl`, `alt`, `shift`, in that fixed order, whatever order they were typed in.
    pub mods: Vec<&'static str>,
    /// The key's canonical name (`s`, `return`, `delete`).
    pub name: String,
    /// Canonical text (`ctrl+shift+s`, `return`).
    pub canonical: String,
    /// The same key press as a SendKeys string (`^+s`, `{ENTER}`).
    pub sendkeys: String,
}

/// Named keys: (names the model may use, canonical name, SendKeys text).
const NAMED_KEYS: &[(&[&str], &str, &str)] = &[
    (&["return", "enter"], "return", "{ENTER}"),
    (&["tab"], "tab", "{TAB}"),
    (&["esc", "escape"], "esc", "{ESC}"),
    (&["delete", "backspace"], "delete", "{BACKSPACE}"),
    (
        &["forwarddelete", "forward delete"],
        "forwarddelete",
        "{DELETE}",
    ),
    (&["space"], "space", " "),
    (&["left"], "left", "{LEFT}"),
    (&["right"], "right", "{RIGHT}"),
    (&["down"], "down", "{DOWN}"),
    (&["up"], "up", "{UP}"),
    (&["pageup", "page up"], "pageup", "{PGUP}"),
    (&["pagedown", "page down"], "pagedown", "{PGDN}"),
    (&["home"], "home", "{HOME}"),
    (&["end"], "end", "{END}"),
];

/// Characters SendKeys treats as commands; sent as `{c}`.
const SENDKEYS_SPECIAL: &str = "+^%~(){}[]";

/// One literal character for SendKeys.
pub(crate) fn sendkeys_char(c: char) -> String {
    if SENDKEYS_SPECIAL.contains(c) {
        format!("{{{c}}}")
    } else {
        c.to_string()
    }
}

/// Escape typed text for SendKeys: every command character is wrapped in braces. The type
/// script does the same in PowerShell; this copy is the reference the tests check it against.
#[cfg(test)]
pub(crate) fn sendkeys_escape(text: &str) -> String {
    text.chars().map(sendkeys_char).collect()
}

/// Shorten text for display: whitespace collapsed, quotes softened, cut at `max` characters.
pub(crate) fn clean(s: &str, max: usize) -> String {
    let s: String = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('"', "'");
    match s.char_indices().nth(max) {
        None => s,
        Some((i, _)) => format!("{}…", &s[..i]),
    }
}

/// Parse `ctrl+shift+s`, `return`, `ctrl+tab`. `cmd` and `command` mean Ctrl here (the key the
/// Mac tool calls Command). Modifiers are normalised: `alt+ctrl+delete` and `ctrl+alt+delete`
/// are the same key press.
pub(crate) fn parse_key(text: &str) -> Result<KeyPress, AgentError> {
    let lowered = text.trim().to_lowercase();
    let bad = || {
        AgentError::tool(format!(
            "could not understand the key `{}`; use e.g. ctrl+s, return, esc, tab, down",
            clean(text, 30)
        ))
    };
    if lowered.is_empty() {
        return Err(bad());
    }
    // A trailing "+" after a modifier ("ctrl++") is the plus key.
    let (mods_part, key) = if lowered == "+" {
        ("", "+")
    } else if let Some(head) = lowered.strip_suffix("++") {
        (head, "+")
    } else {
        match lowered.rsplit_once('+') {
            Some((m, k)) => (m, k.trim()),
            None => ("", lowered.as_str()),
        }
    };
    let mut held = [false; 3];
    for m in mods_part
        .split('+')
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        let index = match m {
            "ctrl" | "control" | "cmd" | "command" | "⌘" | "⌃" => 0,
            "alt" | "opt" | "option" | "⌥" => 1,
            "shift" | "⇧" => 2,
            _ => return Err(bad()),
        };
        held[index] = true;
    }
    let (sendkeys_key, key_name) =
        match NAMED_KEYS.iter().find(|(names, _, _)| names.contains(&key)) {
            Some((_, name, send)) => ((*send).to_owned(), (*name).to_owned()),
            None => {
                let mut chars = key.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => (sendkeys_char(c), key.to_owned()),
                    _ => return Err(bad()),
                }
            }
        };
    let mut mods: Vec<&'static str> = Vec::new();
    let mut sendkeys = String::new();
    for (i, (name, code)) in [("ctrl", '^'), ("alt", '%'), ("shift", '+')]
        .iter()
        .enumerate()
    {
        if held[i] {
            mods.push(name);
            sendkeys.push(*code);
        }
    }
    sendkeys.push_str(&sendkeys_key);
    let mut canon: Vec<&str> = mods.clone();
    canon.push(&key_name);
    Ok(KeyPress {
        mods,
        canonical: canon.join("+"),
        sendkeys,
        name: key_name,
    })
}

/// Letters, digits and punctuation that, with only Ctrl held, are ordinary and non-destructive:
/// select all, copy, find, find next, go to location, new, open, reload, save, new tab, paste,
/// close, cut, undo, tab numbers, back/forward, zoom.
const SAFE_CTRL_KEYS: &str = "acfglnorstvwxz0123456789[],-=+";
/// The same with Ctrl and Shift held: redo, find previous, reopen tab, new window, zoom.
const SAFE_CTRL_SHIFT_KEYS: &str = "zgtn345[]=+";

impl KeyPress {
    fn has(&self, modifier: &str) -> bool {
        self.mods.contains(&modifier)
    }

    /// Keys that confirm, send or destroy things, whatever the focus and whichever other
    /// modifiers are held: Return (any modifiers: ctrl+return and shift+return send in many
    /// apps), ctrl+m and ctrl+j (Return as a control character), the delete keys with Ctrl
    /// (clear history in a browser) or Shift (delete for good in File Explorer), ctrl+shift+d
    /// and ctrl+q (quit).
    pub(crate) fn is_risky(&self) -> bool {
        let ctrl = self.has("ctrl");
        match self.name.as_str() {
            "return" => true,
            "delete" | "forwarddelete" => ctrl || self.has("shift"),
            "m" | "j" => ctrl,
            "d" => ctrl && self.has("shift"),
            "q" => ctrl,
            _ => false,
        }
    }

    /// The allow-list: keys that may run without the user's yes. Everything else is staged.
    ///
    /// - Escape, with no modifiers.
    /// - Tab (not with Alt: Alt+Tab switches apps) and the navigation keys (arrows, page
    ///   up/down, home, end), unless Ctrl or Alt is held.
    /// - Delete, forward delete, space and plain characters (with at most Shift), only when
    ///   the focused element is a text input (`focus_text`): elsewhere they press the focused
    ///   button, delete a selected file or trigger a site's one-key shortcuts.
    /// - Ctrl with a letter, digit or punctuation key from [`SAFE_CTRL_KEYS`], or Ctrl and
    ///   Shift with one from [`SAFE_CTRL_SHIFT_KEYS`].
    ///
    /// Nothing [`is_risky`](Self::is_risky) is ever safe.
    #[cfg(test)]
    pub(crate) fn is_safe(&self, focus_text: bool) -> bool {
        self.is_safe_in(focus_text, false)
    }

    /// [`is_safe`](Self::is_safe) for a given app: in File Explorer Ctrl+O is not on the list.
    pub(crate) fn is_safe_in(&self, focus_text: bool, explorer: bool) -> bool {
        if self.is_risky() || (explorer && self.name == "o" && self.has("ctrl")) {
            return false;
        }
        let (ctrl, alt, shift) = (self.has("ctrl"), self.has("alt"), self.has("shift"));
        match self.name.as_str() {
            "esc" => self.mods.is_empty(),
            "tab" => !alt,
            "left" | "right" | "up" | "down" | "pageup" | "pagedown" | "home" | "end" => {
                !ctrl && !alt
            }
            "delete" | "forwarddelete" => focus_text && !ctrl && !alt,
            "space" => focus_text && !ctrl && !alt,
            single => {
                if ctrl && !alt {
                    if shift {
                        SAFE_CTRL_SHIFT_KEYS.contains(single)
                    } else {
                        SAFE_CTRL_KEYS.contains(single)
                    }
                } else {
                    focus_text && !ctrl && !alt
                }
            }
        }
    }
}

/// Split `File > Export as PDF…` into its parts.
pub(crate) fn parse_menu_path(path: &str) -> Vec<String> {
    path.split('>')
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_role_table_is_consistent() {
        let mut seen = std::collections::HashSet::new();
        for r in ROLES {
            assert!(seen.insert(r.uia), "{} twice", r.uia);
            assert!(!r.label.is_empty() && r.mac.starts_with("AX"));
            if r.text_input {
                assert!(r.actionable, "{} takes text but is not listed", r.uia);
            }
        }
        assert_eq!(role_label("Edit", false), "text field");
        assert_eq!(role_label("Edit", true), "secure text field");
        assert_eq!(role_label("Document", false), "text area");
        assert_eq!(role_label("SomethingNew", false), "SomethingNew");
        assert!(is_text_role("Edit") && is_text_role("Document") && is_text_role("ComboBox"));
        assert!(!is_text_role("Button") && !is_text_role("Text") && !is_text_role("Nope"));
        // Same words as the Mac tool for the roles both have.
        for (uia, label) in [
            ("Button", "button"),
            ("CheckBox", "checkbox"),
            ("RadioButton", "radio button"),
            ("Hyperlink", "link"),
            ("Slider", "slider"),
            ("Spinner", "stepper"),
            ("Text", "text"),
        ] {
            assert_eq!(role_label(uia, false), label);
        }
    }

    #[test]
    fn risky_words_match_whole_words() {
        for t in [
            "Delete",
            "Move to Trash",
            "Empty Recycle Bin",
            "Send",
            "Place your order",
            "Sign Out",
            "Log out",
            "Don't Save",
            "Dont save",
            "Install updates",
            "Allow",
            "Reset all settings",
            "File > Share > Mail",
            "Remove 3 items",
            "Exit",
            "End task",
            "Overwrite",
        ] {
            assert!(risky_word(t).is_some(), "{t}");
        }
        for t in [
            "Back",
            "Search",
            "Export as PDF…",
            "Save",
            "Cancel",
            "Reorder tabs",
            "Sender settings",
            "Compose",
            "Recycling",
        ] {
            assert_eq!(risky_word(t), None, "{t}");
        }
    }

    #[test]
    fn open_and_paste_are_risky_only_in_some_apps() {
        assert_eq!(risky_word_in("Open", "explorer"), Some("open".into()));
        assert_eq!(risky_word_in("Open", "Explorer.exe"), Some("open".into()));
        assert_eq!(risky_word_in("Open", "notepad"), None);
        assert_eq!(
            risky_word_in("Paste", "WindowsTerminal"),
            Some("paste".into())
        );
        assert_eq!(risky_word_in("Paste", "notepad"), None);
    }

    #[test]
    fn field_names() {
        assert!(is_password_name("Password"));
        assert!(is_password_name("Confirm passcode"));
        assert!(!is_password_name("Search"));
        assert!(is_sensitive_field_name("Card number"));
        assert!(is_sensitive_field_name("PIN"));
        assert!(!is_sensitive_field_name("Pinterest board"));
    }

    #[test]
    fn blocked_apps() {
        let blocked =
            |app: &str, window: &str, acting: bool| is_blocked_app(app, window, "Emily", acting);
        for app in [
            "Emily",
            "emily.exe",
            "CredentialUIBroker",
            "consent",
            "LogonUI",
            "1Password",
            "Bitwarden",
            "KeePassXC",
            "Dashlane",
            "ProtonPass",
        ] {
            assert!(blocked(app, "w", false), "{app}");
            assert!(blocked(app, "w", true), "{app}");
        }
        // A window title can be a prompt too (any process).
        assert!(blocked("somehost", "Windows Security", false));
        assert!(blocked("somehost", "User Account Control", false));
        // The assistant's display name is blocked as well.
        assert!(is_blocked_app("Jarvis", "w", "Jarvis", false));
        // Ordinary apps are not.
        for app in ["notepad", "chrome", "explorer", "Calculator", "WINWORD"] {
            assert!(!blocked(app, "Untitled", false), "{app}");
            assert!(!blocked(app, "Untitled", true), "{app}");
        }
        assert!(!blocked("", "", true));
    }

    #[test]
    fn settings_is_never_acted_on_but_may_be_read() {
        let blocked =
            |app: &str, window: &str, acting: bool| is_blocked_app(app, window, "Emily", acting);
        for app in ["SystemSettings", "regedit", "mmc"] {
            assert!(blocked(app, "Display", true), "{app}");
            assert!(!blocked(app, "Display", false), "{app} may be read");
        }
        assert!(blocked("SystemSettings", "Privacy & security", false));
        assert!(blocked("SystemSettings", "Sign-in options", false));
        assert!(blocked("SystemSettings", "Accounts", false));
        assert!(!blocked("SystemSettings", "Bluetooth & devices", false));
    }

    #[test]
    fn app_classes_by_process_name() {
        for app in [
            "WindowsTerminal",
            "cmd.exe",
            "pwsh",
            "Code",
            "devenv",
            "idea64",
            "OUTLOOK",
            "Slack",
            "Discord",
            "ms-teams",
            "Zalo",
        ] {
            assert!(stages_always(app), "{app}");
        }
        for app in ["notepad", "chrome", "Calculator", "WINWORD", "explorer"] {
            assert!(!stages_always(app), "{app}");
        }
        for app in [
            "chrome", "msedge", "firefox", "Brave", "OUTLOOK", "Slack", "olk",
        ] {
            assert!(shows_outside_content(app), "{app}");
        }
        for app in ["notepad", "Calculator", "WINWORD", "explorer", "Code"] {
            assert!(!shows_outside_content(app), "{app}");
        }
        assert!(is_explorer("explorer") && is_explorer("Explorer.EXE") && !is_explorer("chrome"));
    }

    #[test]
    fn key_parsing_and_sendkeys() {
        let k = parse_key("ctrl+shift+s").unwrap();
        assert_eq!(k.canonical, "ctrl+shift+s");
        assert_eq!(k.sendkeys, "^+s");
        assert_eq!(parse_key("cmd+s").unwrap().sendkeys, "^s");
        assert_eq!(parse_key("return").unwrap().sendkeys, "{ENTER}");
        assert_eq!(parse_key("Enter").unwrap().canonical, "return");
        assert_eq!(parse_key("backspace").unwrap().sendkeys, "{BACKSPACE}");
        assert_eq!(parse_key("forwarddelete").unwrap().sendkeys, "{DELETE}");
        assert_eq!(parse_key("space").unwrap().sendkeys, " ");
        assert_eq!(parse_key("page down").unwrap().sendkeys, "{PGDN}");
        assert_eq!(parse_key("alt+left").unwrap().sendkeys, "%{LEFT}");
        // SendKeys commands are sent as plain characters.
        assert_eq!(parse_key("ctrl++").unwrap().sendkeys, "^{+}");
        assert_eq!(parse_key("+").unwrap().sendkeys, "{+}");
        assert_eq!(parse_key("ctrl+[").unwrap().sendkeys, "^{[}");
        assert_eq!(parse_key("shift+9").unwrap().sendkeys, "+9");
        assert_eq!(parse_key("ctrl+%").unwrap().sendkeys, "^{%}");
        for bad in [
            "",
            "ctrl+",
            "ctrl+foo",
            "win+r",
            "super+d",
            "ctrl+ab",
            "ctrl+shift",
        ] {
            assert!(parse_key(bad).is_err(), "{bad:?}");
        }
        // Modifiers are normalised.
        let a = parse_key("shift+alt+ctrl+x").unwrap();
        assert_eq!(a.canonical, "ctrl+alt+shift+x");
        assert_eq!(a.sendkeys, "^%+x");
        assert_eq!(a, parse_key("Control+Option+Shift+X").unwrap());
        // "cmd" and "ctrl" are one key here.
        assert_eq!(parse_key("cmd+ctrl+s").unwrap().canonical, "ctrl+s");
    }

    #[test]
    fn typed_text_is_escaped_for_sendkeys() {
        assert_eq!(sendkeys_escape("hello"), "hello");
        assert_eq!(sendkeys_escape("a+b"), "a{+}b");
        assert_eq!(
            sendkeys_escape("^%~(){}[]+"),
            "{^}{%}{~}{(}{)}{{}{}}{[}{]}{+}"
        );
        assert_eq!(sendkeys_escape("Xin chào"), "Xin chào");
        assert_eq!(sendkeys_escape("100%"), "100{%}");
    }

    #[test]
    fn risky_keys_in_any_modifier_order() {
        for k in [
            "return",
            "enter",
            "ctrl+return",
            "shift+return",
            "alt+return",
            "ctrl+shift+alt+enter",
            "ctrl+m",
            "ctrl+j",
            "shift+ctrl+j",
            "ctrl+delete",
            "ctrl+backspace",
            "alt+ctrl+delete",
            "ctrl+shift+delete",
            "shift+delete",
            "shift+forwarddelete",
            "ctrl+forwarddelete",
            "ctrl+shift+d",
            "shift+ctrl+d",
            "ctrl+alt+shift+d",
            "ctrl+q",
            "shift+ctrl+q",
            "alt+ctrl+q",
            "cmd+q",
        ] {
            assert!(parse_key(k).unwrap().is_risky(), "{k}");
            assert!(!parse_key(k).unwrap().is_safe(true), "{k} is never safe");
        }
        for k in [
            "ctrl+s",
            "tab",
            "down",
            "esc",
            "ctrl+shift+4",
            "ctrl+tab",
            "ctrl+d",
            "j",
        ] {
            assert!(!parse_key(k).unwrap().is_risky(), "{k}");
        }
    }

    #[test]
    fn the_allow_list_of_safe_keys() {
        for k in [
            "esc",
            "tab",
            "shift+tab",
            "ctrl+tab",
            "left",
            "right",
            "up",
            "down",
            "pageup",
            "pagedown",
            "home",
            "end",
            "shift+down",
            "ctrl+c",
            "ctrl+v",
            "ctrl+x",
            "ctrl+a",
            "ctrl+z",
            "ctrl+f",
            "ctrl+g",
            "ctrl+s",
            "ctrl+t",
            "ctrl+w",
            "ctrl+r",
            "ctrl+l",
            "ctrl+1",
            "ctrl+[",
            "ctrl++",
            "ctrl+shift+z",
            "ctrl+shift+4",
            "ctrl+shift+t",
            "cmd+c",
        ] {
            let key = parse_key(k).unwrap();
            assert!(key.is_safe(false), "{k} should be safe anywhere");
            assert!(key.is_safe(true), "{k} should be safe in a text field");
        }
        // Only in a text input.
        for k in [
            "delete",
            "backspace",
            "forwarddelete",
            "space",
            "a",
            "shift+a",
            "5",
        ] {
            let key = parse_key(k).unwrap();
            assert!(!key.is_safe(false), "{k} needs a text input");
            assert!(key.is_safe(true), "{k} is fine in a text input");
        }
        // Not on the list at all: staged, whatever the focus.
        for k in [
            "ctrl+down",
            "ctrl+up",
            "alt+tab",
            "alt+left",
            "alt+home",
            "ctrl+alt+esc",
            "alt+a",
            "ctrl+h",
            "ctrl+p",
            "ctrl+e",
            "ctrl+k",
            "ctrl+y",
            "ctrl+.",
            "ctrl+alt+z",
            "alt+delete",
            "ctrl+alt+shift+z",
        ] {
            assert!(!parse_key(k).unwrap().is_safe(true), "{k} must be staged");
        }
    }

    #[test]
    fn ctrl_o_is_staged_in_file_explorer_only() {
        let k = parse_key("ctrl+o").unwrap();
        assert!(k.is_safe_in(false, false));
        assert!(!k.is_safe_in(false, true));
        assert!(parse_key("ctrl+c").unwrap().is_safe_in(false, true));
    }

    #[test]
    fn menu_paths() {
        assert_eq!(
            parse_menu_path("File > Export as PDF…"),
            ["File", "Export as PDF…"]
        );
        assert_eq!(parse_menu_path(" > File >> Save "), ["File", "Save"]);
        assert!(parse_menu_path("").is_empty());
    }

    #[test]
    fn clean_shortens_and_softens() {
        assert_eq!(clean("  a \n b  \"q\" ", 20), "a b 'q'");
        assert_eq!(clean("abcdef", 3), "abc…");
        assert_eq!(clean("Xin chào", 8), "Xin chào");
    }
}
