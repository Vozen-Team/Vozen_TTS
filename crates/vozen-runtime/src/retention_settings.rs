//! Switches for the retention measures. Only the setup autojoin experiment assigns servers by
//! default; every other measure stays off until its variable is set, one test at a time.

use std::sync::OnceLock;

use vozen_store::{ExperimentMode, ExperimentVariant};

/// R5: `off`, `assign` (default), or `control`/`test` to force one variant on the QA bot.
pub const SETUP_AUTOJOIN_ENV: &str = "VOZEN_EXPERIMENT_SETUP_AUTOJOIN";
/// R9: same values as R5; off by default.
pub const QUIET_DEFAULT_ENV: &str = "VOZEN_EXPERIMENT_QUIET_DEFAULT";
/// R6: one line on how to come back when the bot leaves a server's first session.
pub const SESSION_CLOSE_HINT_ENV: &str = "VOZEN_SESSION_CLOSE_HINT_ENABLED";
/// R8: one `/voice` suggestion after a member's first read in a server.
pub const VOICE_INVITE_ENV: &str = "VOZEN_VOICE_INVITE_ENABLED";
/// R7: the "Check reading" button in `/help`.
pub const CHECK_READING_ENV: &str = "VOZEN_HELP_CHECK_READING_ENABLED";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionSettings {
    pub setup_autojoin: ExperimentMode,
    pub quiet_default: ExperimentMode,
    pub session_close_hint: bool,
    pub voice_invite: bool,
    pub check_reading: bool,
}

impl RetentionSettings {
    pub const DEFAULT: Self = Self {
        setup_autojoin: ExperimentMode::Assign,
        quiet_default: ExperimentMode::Off,
        session_close_hint: false,
        voice_invite: false,
        check_reading: false,
    };

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            setup_autojoin: parse_mode(
                lookup(SETUP_AUTOJOIN_ENV).as_deref(),
                Self::DEFAULT.setup_autojoin,
            ),
            quiet_default: parse_mode(
                lookup(QUIET_DEFAULT_ENV).as_deref(),
                Self::DEFAULT.quiet_default,
            ),
            session_close_hint: parse_switch(lookup(SESSION_CLOSE_HINT_ENV).as_deref()),
            voice_invite: parse_switch(lookup(VOICE_INVITE_ENV).as_deref()),
            check_reading: parse_switch(lookup(CHECK_READING_ENV).as_deref()),
        }
    }
}

impl Default for RetentionSettings {
    fn default() -> Self {
        Self::DEFAULT
    }
}

static SETTINGS: OnceLock<RetentionSettings> = OnceLock::new();

/// Reads the switches once at startup.
pub fn init_from_env() -> RetentionSettings {
    *SETTINGS.get_or_init(|| RetentionSettings::from_lookup(|name| std::env::var(name).ok()))
}

/// The switches read at startup, or the defaults when startup did not read them (tests).
pub fn current() -> RetentionSettings {
    SETTINGS.get().copied().unwrap_or_default()
}

/// An unknown value fails closed: no new enrollments, so nobody gets an untested screen.
fn parse_mode(raw: Option<&str>, default: ExperimentMode) -> ExperimentMode {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return default;
    };
    match raw.to_ascii_lowercase().as_str() {
        "assign" | "on" | "true" => ExperimentMode::Assign,
        "control" => ExperimentMode::Force(ExperimentVariant::Control),
        "test" => ExperimentMode::Force(ExperimentVariant::Test),
        _ => ExperimentMode::Off,
    }
}

fn parse_switch(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_setup_autojoin_experiment_is_on_by_default() {
        let settings = RetentionSettings::from_lookup(|_| None);
        assert_eq!(settings, RetentionSettings::DEFAULT);
        assert_eq!(settings.setup_autojoin, ExperimentMode::Assign);
        assert_eq!(settings.quiet_default, ExperimentMode::Off);
        assert!(!settings.session_close_hint && !settings.voice_invite && !settings.check_reading);
    }

    #[test]
    fn the_qa_bot_can_force_a_variant_and_turn_each_switch_on() {
        let settings = RetentionSettings::from_lookup(|name| {
            Some(
                match name {
                    SETUP_AUTOJOIN_ENV => "test",
                    QUIET_DEFAULT_ENV => "Control",
                    _ => " TRUE ",
                }
                .to_owned(),
            )
        });
        assert_eq!(
            settings.setup_autojoin,
            ExperimentMode::Force(ExperimentVariant::Test)
        );
        assert_eq!(
            settings.quiet_default,
            ExperimentMode::Force(ExperimentVariant::Control)
        );
        assert!(settings.session_close_hint && settings.voice_invite && settings.check_reading);
    }

    #[test]
    fn unknown_values_fail_closed() {
        let settings = RetentionSettings::from_lookup(|_| Some("yes please".to_owned()));
        assert_eq!(settings.setup_autojoin, ExperimentMode::Off);
        assert_eq!(settings.quiet_default, ExperimentMode::Off);
        assert!(!settings.session_close_hint && !settings.voice_invite && !settings.check_reading);
        let off = RetentionSettings::from_lookup(|name| {
            (name == SETUP_AUTOJOIN_ENV).then(|| "off".to_owned())
        });
        assert_eq!(off.setup_autojoin, ExperimentMode::Off);
    }
}
