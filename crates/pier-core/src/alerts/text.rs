//! Language of the messages sent to the notification channels.
//!
//! Alerts leave from background tasks, where there is no browser to tell the
//! language, so it is a setting of its own (Settings → Notifications).

use crate::i18n::tr;
use crate::state::SharedState;

pub const LOCALE_SETTING: &str = "alerts.locale";

/// Language of the messages while none was chosen.
pub const DEFAULT_LOCALE: &str = "pt-BR";

pub fn is_supported(locale: &str) -> bool {
    rust_i18n::available_locales!()
        .iter()
        .any(|known| *known == locale)
}

/// The language alerts are sent in. Takes the DB lock.
pub fn alert_locale(state: &SharedState) -> String {
    state
        .db
        .lock()
        .ok()
        .and_then(|db| {
            db.query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [LOCALE_SETTING],
                |row| row.get::<_, String>(0),
            )
            .ok()
        })
        .filter(|locale| is_supported(locale))
        .unwrap_or_else(|| DEFAULT_LOCALE.to_string())
}

/// The `alert_messages` text `key` in the language alerts are sent in.
/// Takes the DB lock.
pub fn say(state: &SharedState, key: &str, args: &[(&str, &str)]) -> String {
    tr(
        &alert_locale(state),
        &format!("alert_messages.{key}"),
        args,
    )
}

/// The `alert_messages` text `key`, or `fallback` when there is none.
pub fn label(locale: &str, key: &str, fallback: &str) -> String {
    crate::_rust_i18n_try_translate(locale, format!("alert_messages.{key}"))
        .map(|text| text.to_string())
        .unwrap_or_else(|| fallback.to_string())
}

/// Name of a rule for display. Built-in rules are stored with their English
/// name; one that was renamed keeps the name it was given.
pub fn rule_name(locale: &str, id: &str, name: &str) -> String {
    let Some(preset) = id.strip_prefix("preset-") else {
        return name.to_string();
    };
    let key = format!("preset_{}", preset.replace('-', "_"));
    if label("en", &key, "") == name {
        label(locale, &key, name)
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_locale_is_supported() {
        assert!(is_supported(DEFAULT_LOCALE));
        assert!(!is_supported("xx"));
    }

    #[test]
    fn built_in_rules_are_translated_and_renamed_ones_kept() {
        let id = "preset-deploy-failed";
        assert_eq!(
            rule_name("pt-BR", id, "Deployment failed"),
            "Falha no deploy"
        );
        assert_eq!(rule_name("pt-BR", id, "Meu alerta"), "Meu alerta");
        assert_eq!(
            rule_name("pt-BR", "a1", "Deployment failed"),
            "Deployment failed"
        );
    }

    /// A built-in rule whose name has no catalog entry would stay in English.
    #[test]
    fn every_built_in_rule_has_a_translation() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::schema::run_migrations(&db).unwrap();
        let mut stmt = db
            .prepare("SELECT id, name FROM alert_rules WHERE id LIKE 'preset-%'")
            .unwrap();
        let rules: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(rules.len() >= 15);
        for (id, name) in rules {
            assert_ne!(rule_name("pt-BR", &id, &name), name, "{id}");
        }
    }
}
