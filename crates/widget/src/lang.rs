//! The widget's language, Japanese or English, chosen once at start: `KAWARIBANKO_LANG` if set
//! (a value starting with `ja` is Japanese, anything else English), else the user's Windows UI
//! language (`LANG` off Windows).

use std::sync::OnceLock;

/// Whether the widget speaks Japanese.
pub fn ja() -> bool {
    static JA: OnceLock<bool> = OnceLock::new();
    *JA.get_or_init(|| pick(std::env::var("KAWARIBANKO_LANG").ok().as_deref(), system))
}

/// The words in the widget's language.
pub fn tr<'a>(ja: &'a str, en: &'a str) -> &'a str {
    if self::ja() {
        ja
    } else {
        en
    }
}

/// The name the page knows the language by.
pub fn code() -> &'static str {
    if ja() {
        "ja"
    } else {
        "en"
    }
}

fn pick(env: Option<&str>, system: impl FnOnce() -> bool) -> bool {
    match env.filter(|v| !v.is_empty()) {
        Some(v) => v.starts_with("ja"),
        None => system(),
    }
}

#[cfg(windows)]
fn system() -> bool {
    use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
    const LANG_JAPANESE: u16 = 0x11;
    // SAFETY: takes nothing and only returns a language id.
    let id = unsafe { GetUserDefaultUILanguage() };
    id & 0x3ff == LANG_JAPANESE
}

#[cfg(not(windows))]
fn system() -> bool {
    std::env::var("LANG").is_ok_and(|l| l.starts_with("ja"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_variable_wins_over_the_system() {
        assert!(pick(Some("ja_JP.UTF-8"), || false));
        assert!(!pick(Some("en"), || true));
        assert!(!pick(Some("de"), || true));
        assert!(pick(None, || true));
        assert!(!pick(Some(""), || false));
        assert!(pick(Some(""), || true));
    }
}
