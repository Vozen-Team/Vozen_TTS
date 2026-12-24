//! The order in which menus offer voices when Discord cannot show all of them at once.

/// The languages that take the places when more voices match than Discord shows, most used first.
/// The others appear when somebody types their name.
pub(crate) const COMMON_VOICE_LOCALES: &[&str] = &[
    "en_US", "es_ES", "pt_BR", "fr_FR", "de_DE", "it_IT", "ru_RU", "ja_JP", "tr_TR", "pl_PL",
    "nl_NL", "ko_KR", "zh_CN", "ar_JO", "id_ID", "hi_IN", "vi_VN", "tl_PH", "uk_UA", "sv_SE",
    "ro_RO", "es_MX", "cs_CZ", "el_GR", "en_GB",
];

pub(crate) fn voice_locale(model: &str) -> &str {
    model.split('-').next().unwrap_or(model)
}

/// The place of a voice, or of a voice locale. First the language of the person's Discord, in that
/// same region or in the most used one, then the common languages.
pub(crate) fn voice_priority(model: &str, discord_locale: &str) -> usize {
    fn language(locale: &str) -> &str {
        locale.split(['_', '-']).next().unwrap_or(locale)
    }
    let locale = voice_locale(model);
    if locale == discord_locale.replace('-', "_") {
        return 0;
    }
    let common = COMMON_VOICE_LOCALES
        .iter()
        .position(|common| *common == locale);
    if language(locale) == language(discord_locale) {
        return if common.is_some() { 1 } else { 2 };
    }
    common.map_or(usize::MAX, |position| position + 3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_persons_language_comes_before_the_common_ones() {
        let first = |discord_locale: &str| {
            [
                "af_ZA-google-medium",
                "en_GB-alan-medium",
                "en_US-amy-medium",
                "es_ES-davefx-medium",
                "nl_BE-nathalie-medium",
                "nl_NL-mls-medium",
                "pt_BR-cadu-medium",
                "sq_AL-edon-medium",
            ]
            .into_iter()
            .min_by_key(|model| voice_priority(model, discord_locale))
            .expect("a voice")
        };
        assert_eq!(first("pt-BR"), "pt_BR-cadu-medium");
        assert_eq!(first("es-419"), "es_ES-davefx-medium");
        assert_eq!(first("nl"), "nl_NL-mls-medium");
        assert_eq!(first("en-US"), "en_US-amy-medium");
        assert_eq!(first("en-GB"), "en_GB-alan-medium");
        // No voice speaks this language.
        assert_eq!(first("th"), "en_US-amy-medium");
        assert!(voice_priority("sq_AL-edon-medium", "th") > voice_priority("en_GB", "th"));
    }
}
