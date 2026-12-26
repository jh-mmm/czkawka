use i18n_embed::{
    DefaultLocalizer, LanguageLoader, Localizer,
    fluent::{FluentLanguageLoader, fluent_language_loader},
};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "i18n/"]
struct Localizations;

pub static LANGUAGE_LOADER_CEDINIA: std::sync::LazyLock<FluentLanguageLoader> = std::sync::LazyLock::new(|| {
    let loader: FluentLanguageLoader = fluent_language_loader!();
    loader
        .load_fallback_language(&Localizations)
        .expect("Error while loading fallback language for cedinia");
    loader
});

#[macro_export]
macro_rules! flc {
    ( $($tt:tt)* ) => {{
        i18n_embed_fl::fl!($crate::localizer_cedinia::LANGUAGE_LOADER_CEDINIA, $($tt)*)
    }};
}

pub(crate) fn localizer_cedinia() -> Box<dyn Localizer> {
    Box::from(DefaultLocalizer::new(&*LANGUAGE_LOADER_CEDINIA, &Localizations))
}

// Exclude CJK scripts from auto-detection only on Android builds without the bundled CJK font.
// When `bundled_cjk_font` is enabled, NotoSansCJK-Regular.ttc covers SC, TC, JP, and KR.
#[cfg(any(feature = "bundled_cjk_font", not(target_os = "android")))]
const EXCLUDED_AUTO_CODES: &[&str] = &[];
#[cfg(all(not(feature = "bundled_cjk_font"), target_os = "android"))]
const EXCLUDED_AUTO_CODES: &[&str] = &["ko", "ja", "zh-TW", "zh-CN"];

pub(crate) fn detect_os_language_idx() -> i32 {
    #[cfg(not(target_os = "android"))]
    {
        let requested = i18n_embed::DesktopLanguageRequester::requested_languages();
        if let Some(lang) = requested.first() {
            let tag = lang.to_string();
            log::debug!("detect_os_language_idx: OS language tag={tag}");
            return matched_auto_language_idx(&tag);
        }
    }
    #[cfg(target_os = "android")]
    {
        if let Some(tag) = crate::file_picker_android::get_android_language_tag() {
            log::debug!("detect_os_language_idx: Android language tag={tag}");
            return matched_auto_language_idx(&tag);
        }
        log::debug!("detect_os_language_idx: could not get Android language, falling back to English");
    }
    0
}

fn matched_auto_language_idx(tag: &str) -> i32 {
    let idx = czkawka_core::localizer_core::find_language_idx(tag);
    let code = czkawka_core::localizer_core::LANGUAGE_LIST
        .get(idx)
        .map_or("en", |l| l.short_name);
    if EXCLUDED_AUTO_CODES.contains(&code) {
        log::debug!(
            "detect_os_language_idx: language '{code}' excluded from auto-detection, falling back to English"
        );
        return 0;
    }
    log::debug!("detect_os_language_idx: matched '{code}' at index {idx}");
    idx as i32
}

pub(crate) fn apply_language_preference(lang: &str) -> String {
    let localizer = localizer_cedinia();
    let core_localizer = czkawka_core::localizer_core::localizer_core();
    let resolved_code = if czkawka_core::localizer_core::LANGUAGE_LIST
        .iter()
        .any(|l| l.short_name == lang)
    {
        log::debug!("apply_language_preference: applying saved language '{lang}'");
        lang
    } else {
        let idx = usize::try_from(detect_os_language_idx()).unwrap_or(0);
        let detected = czkawka_core::localizer_core::LANGUAGE_LIST
            .get(idx)
            .map_or("en", |l| l.short_name);
        log::debug!("apply_language_preference: '{lang}' not in list, auto-detected '{detected}'");
        detected
    };

    if let Ok(lang_id) = resolved_code.parse::<i18n_embed::unic_langid::LanguageIdentifier>() {
        let _ = localizer.select(std::slice::from_ref(&lang_id));
        let _ = core_localizer.select(&[lang_id]);
    }
    resolved_code.to_string()
}
