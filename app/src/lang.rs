//! Which language Javis answers its fixed phrases in.
//!
//! The model replies in the user's language by itself; what has to be chosen here is the
//! handful of sentences Javis says on its own ("You're welcome.", "Sorry, I didn't catch that.",
//! error notices). They follow the language of the current turn, or the last one that was
//! detected, and fall back to English for languages without a translation.

/// A language with translated fixed phrases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Lang {
    /// English (also the fallback).
    #[default]
    En,
    /// Vietnamese.
    Vi,
}

impl Lang {
    /// Every supported language, English first.
    pub const ALL: [Lang; 2] = [Lang::En, Lang::Vi];

    /// The language for a recogniser's language code (`"vi"`, `"en"`, `"vi-VN"`, ...). Unknown
    /// or missing codes give English.
    pub fn from_code(code: Option<&str>) -> Self {
        let primary = code
            .map(|c| c.trim().to_ascii_lowercase())
            .unwrap_or_default();
        match primary.split(['-', '_']).next().unwrap_or_default() {
            "vi" | "vie" | "vietnamese" => Lang::Vi,
            _ => Lang::En,
        }
    }

    /// The two-letter code.
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Vi => "vi",
        }
    }

    /// The supported languages among the configured recogniser languages, English always
    /// first (it is the fallback), without repeats.
    pub fn from_configured(languages: &[String]) -> Vec<Lang> {
        let mut out = vec![Lang::En];
        for code in languages {
            let lang = Lang::from_code(Some(code));
            if !out.contains(&lang) {
                out.push(lang);
            }
        }
        out
    }
}

/// A sentence that exists in every supported language. Built once with [`Localized::build`],
/// so a message that depends on a runtime value (a provider's name) is rendered for each
/// language up front and the right one is picked when it is spoken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Localized {
    texts: [String; Lang::ALL.len()],
}

impl Localized {
    /// Render `f` for every language.
    pub fn build(f: impl Fn(Lang) -> String) -> Self {
        Self {
            texts: Lang::ALL.map(f),
        }
    }

    /// The text for `lang`.
    pub fn get(&self, lang: Lang) -> &str {
        let index = Lang::ALL.iter().position(|l| *l == lang).unwrap_or(0);
        &self.texts[index]
    }
}

/// The same words in every language (a message that is not translated).
impl From<&str> for Localized {
    fn from(text: &str) -> Self {
        Self::build(|_| text.to_owned())
    }
}

impl From<String> for Localized {
    fn from(text: String) -> Self {
        Self::build(|_| text.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_map_to_languages_with_english_as_the_fallback() {
        assert_eq!(Lang::from_code(Some("vi")), Lang::Vi);
        assert_eq!(Lang::from_code(Some("VI")), Lang::Vi);
        assert_eq!(Lang::from_code(Some("vi-VN")), Lang::Vi);
        assert_eq!(Lang::from_code(Some("en")), Lang::En);
        assert_eq!(Lang::from_code(Some("de")), Lang::En);
        assert_eq!(Lang::from_code(Some("")), Lang::En);
        assert_eq!(Lang::from_code(None), Lang::En);
        for lang in Lang::ALL {
            assert_eq!(Lang::from_code(Some(lang.code())), lang);
        }
    }

    #[test]
    fn configured_languages_keep_english_first_and_drop_repeats() {
        let langs = |l: &[&str]| {
            Lang::from_configured(&l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(langs(&[]), vec![Lang::En]);
        assert_eq!(langs(&["en"]), vec![Lang::En]);
        assert_eq!(langs(&["vi", "en", "vi", "fr"]), vec![Lang::En, Lang::Vi]);
    }

    #[test]
    fn localized_text_is_picked_by_language() {
        let l = Localized::build(|lang| format!("hello {}", lang.code()));
        assert_eq!(l.get(Lang::En), "hello en");
        assert_eq!(l.get(Lang::Vi), "hello vi");
        let same: Localized = "same".into();
        assert_eq!(same.get(Lang::Vi), "same");
    }
}
