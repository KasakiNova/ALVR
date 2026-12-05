use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Language {
    En = 0,
    ZhCn = 1,
}

const UNINITIALIZED: u8 = u8::MAX;
static CURRENT_LANGUAGE: AtomicU8 = AtomicU8::new(UNINITIALIZED);

impl Language {
    pub fn from_locale_tag(tag: &str) -> Self {
        let base = tag.trim().split(['.', '@']).next().unwrap_or("");
        let normalized = base.to_ascii_lowercase().replace('_', "-");

        match normalized.as_str() {
            "zh" | "zh-cn" | "zh-sg" | "zh-hans" => Self::ZhCn,
            s if s.starts_with("zh-hans-") => Self::ZhCn,
            _ => Self::En,
        }
    }

    #[inline]
    fn from_raw(raw: u8) -> Self {
        if raw == Self::ZhCn as u8 {
            Self::ZhCn
        } else {
            Self::En
        }
    }
}

#[cfg(windows)]
pub fn detect_system_language() -> Language {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultLocaleName(lp_locale_name: *mut u16, cch_locale_name: i32) -> i32;
    }

    const LOCALE_NAME_MAX_LENGTH: usize = 85;
    let mut buf = [0u16; LOCALE_NAME_MAX_LENGTH];
    // SAFETY: `buf` is valid for writes of `LOCALE_NAME_MAX_LENGTH` UTF-16 code units.
    let len = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return Language::En;
    }

    let slice = &buf[..(len as usize).min(buf.len())];
    let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    let tag = String::from_utf16_lossy(&slice[..nul_pos]);
    Language::from_locale_tag(&tag)
}

#[cfg(all(unix, not(target_os = "android")))]
pub fn detect_system_language() -> Language {
    fn is_usable_locale_tag(tag: &str) -> bool {
        let trimmed = tag.trim();
        if trimmed.is_empty() {
            return false;
        }
        let base = trimmed.split(['.', '@']).next().unwrap_or("");
        !base.eq_ignore_ascii_case("c") && !base.eq_ignore_ascii_case("posix")
    }

    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(var)
            && is_usable_locale_tag(&val)
        {
            return Language::from_locale_tag(&val);
        }
    }

    if let Ok(val) = std::env::var("LANGUAGE") {
        for entry in val.split(':') {
            if is_usable_locale_tag(entry) {
                return Language::from_locale_tag(entry);
            }
        }
    }

    Language::En
}

#[cfg(not(any(windows, all(unix, not(target_os = "android")))))]
pub fn detect_system_language() -> Language {
    Language::En
}

pub fn language() -> Language {
    let raw = CURRENT_LANGUAGE.load(Ordering::Relaxed);
    if raw != UNINITIALIZED {
        return Language::from_raw(raw);
    }

    let detected = detect_system_language();
    match CURRENT_LANGUAGE.compare_exchange(
        UNINITIALIZED,
        detected as u8,
        Ordering::Relaxed,
        Ordering::Relaxed,
    ) {
        Ok(_) => detected,
        Err(existing) => Language::from_raw(existing),
    }
}

pub fn set_language(lang: Language) {
    CURRENT_LANGUAGE.store(lang as u8, Ordering::Relaxed);
}

pub fn init_from_locale_tag(tag: &str) -> Language {
    let lang = Language::from_locale_tag(tag);
    set_language(lang);
    lang
}

#[inline]
pub fn tr(en: &'static str, zh_cn: &'static str) -> &'static str {
    match language() {
        Language::En => en,
        Language::ZhCn => zh_cn,
    }
}

#[inline]
pub fn tr_with<T>(en: impl FnOnce() -> T, zh_cn: impl FnOnce() -> T) -> T {
    match language() {
        Language::En => en(),
        Language::ZhCn => zh_cn(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static GLOBAL_LANG_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn from_locale_tag_simplified_chinese() {
        for tag in [
            "zh-CN",
            "zh_CN.UTF-8",
            "zh-Hans-CN",
            "zh-Hans",
            "zh-SG",
            "zh",
            "zh_CN@euro",
            "  zh-Hans-SG.UTF-8  ",
        ] {
            assert_eq!(
                Language::from_locale_tag(tag),
                Language::ZhCn,
                "expected ZhCn for locale tag {tag:?}"
            );
        }
    }

    #[test]
    fn from_locale_tag_traditional_and_other_locales_fallback_to_en() {
        for tag in [
            "zh-TW",
            "zh-HK",
            "zh-MO",
            "zh-Hant",
            "zh-Hant-TW",
            "zh_TW.UTF-8",
            "en-US",
            "ja-JP",
            "C",
            "POSIX",
            "",
        ] {
            assert_eq!(
                Language::from_locale_tag(tag),
                Language::En,
                "expected En for locale tag {tag:?}"
            );
        }
    }

    #[test]
    fn set_language_tr_and_tr_with() {
        let _guard = GLOBAL_LANG_LOCK.lock().unwrap();
        let prev = CURRENT_LANGUAGE.load(Ordering::Relaxed);

        set_language(Language::En);
        assert_eq!(language(), Language::En);
        assert_eq!(tr("Hello", "你好"), "Hello");
        assert_eq!(
            tr_with(|| format!("Count: {}", 3), || format!("数量: {}", 3)),
            "Count: 3"
        );

        set_language(Language::ZhCn);
        assert_eq!(language(), Language::ZhCn);
        assert_eq!(tr("Hello", "你好"), "你好");
        assert_eq!(
            tr_with(|| format!("Count: {}", 3), || format!("数量: {}", 3)),
            "数量: 3"
        );

        assert_eq!(init_from_locale_tag("zh_CN.UTF-8"), Language::ZhCn);
        assert_eq!(language(), Language::ZhCn);
        assert_eq!(init_from_locale_tag("zh-TW"), Language::En);
        assert_eq!(language(), Language::En);

        CURRENT_LANGUAGE.store(prev, Ordering::Relaxed);
    }
}
