//! The last things auto-healing did, for the settings page.
//!
//! What happened is stored as a catalog key with its values, not as a
//! sentence, so everyone reads it in the language of their own panel.

use std::collections::BTreeMap;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::settings;
use crate::i18n::tr;

const KEY: &str = "healing.events";
const MAX_EVENTS: usize = 100;
/// Longest value kept: an error of Docker can be a page long.
const MAX_VALUE: usize = 300;

/// A text of the `healing_events` catalog section with its values.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Note {
    key: String,
    args: BTreeMap<String, String>,
}

impl Note {
    pub fn new(key: &str, args: &[(&str, &str)]) -> Self {
        let args = args
            .iter()
            .map(|(name, value)| (name.to_string(), value.chars().take(MAX_VALUE).collect()))
            .collect();
        Self {
            key: key.to_string(),
            args,
        }
    }

    pub fn render(&self, locale: &str) -> String {
        // The kind of trouble is itself a word to translate.
        let problem = self
            .args
            .get("problem")
            .map(|p| tr(locale, &format!("healing_events.problem_{p}"), &[]));
        let args: Vec<(&str, &str)> = self
            .args
            .iter()
            .map(|(name, value)| match (name.as_str(), &problem) {
                ("problem", Some(word)) => ("problem", word.as_str()),
                (name, _) => (name, value.as_str()),
            })
            .collect();
        tr(locale, &format!("healing_events.{}", self.key), &args)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Event {
    pub at: String,
    /// `crash`, `disk`, `ssl`, `sleep` or `wake`.
    pub kind: String,
    pub service_id: Option<String>,
    pub service: Option<String>,
    pub ok: bool,
    pub note: Note,
}

/// Newest first.
pub(crate) fn list(db: &Connection) -> Vec<Event> {
    settings::get_json(db, KEY).unwrap_or_default()
}

pub(crate) fn push(db: &Connection, event: Event) {
    let mut events = list(db);
    events.insert(0, event);
    events.truncate(MAX_EVENTS);
    let _ = settings::put_json(db, KEY, &events);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_events_first() {
        let db = crate::healing::tests::db();
        for n in 0..MAX_EVENTS + 5 {
            push(
                &db,
                Event {
                    at: n.to_string(),
                    kind: "wake".into(),
                    service_id: None,
                    service: None,
                    ok: false,
                    note: Note::new("wake_failed", &[("error", &"é".repeat(MAX_VALUE + 1))]),
                },
            );
        }
        let events = list(&db);
        assert_eq!(events.len(), MAX_EVENTS);
        assert_eq!(events[0].at, "104");
        assert_eq!(events[0].note.args["error"].chars().count(), MAX_VALUE);
    }

    #[test]
    fn a_note_is_read_in_any_language() {
        let note = Note::new(
            "crash_restarted",
            &[("problem", "restarting"), ("attempt", "2")],
        );
        assert_eq!(
            note.render("en"),
            "It was restarting in a loop. Restarted (attempt 2)."
        );
        assert_eq!(
            note.render("pt-BR"),
            "Estava reiniciando sem parar. Reiniciado (tentativa 2)."
        );
    }

    /// Every note the healers write has a text, and that text uses only the
    /// values the note carries.
    #[test]
    fn every_note_has_its_text() {
        let notes: [(&str, &[&str]); 16] = [
            ("crash_restarted", &["problem", "attempt"]),
            ("crash_failed", &["problem", "attempt", "error"]),
            ("crash_gave_up", &["problem", "attempts"]),
            ("disk_cleaned", &["before", "after", "freed"]),
            ("disk_failed", &["before", "after", "error"]),
            ("ssl_retried", &["domains"]),
            ("ssl_failed", &["domains", "error"]),
            ("ssl_gave_up", &["domains"]),
            ("sleep_done", &[]),
            ("sleep_paused", &[]),
            ("sleep_refused_port", &[]),
            ("sleep_refused_traefik", &[]),
            ("wake_done", &["seconds"]),
            ("wake_failed", &["error"]),
            ("wake_silent", &["port"]),
            ("problem_unhealthy", &[]),
        ];
        for locale in ["en", "pt-BR"] {
            for (key, names) in notes {
                let args: Vec<_> = names.iter().map(|n| (*n, "exited")).collect();
                let text = Note::new(key, &args).render(locale);
                assert!(!text.contains("healing_events."), "{locale}: {text}");
                assert!(!text.contains("%{"), "{locale}: {text}");
            }
            for problem in ["restarting", "exited", "missing", "unhealthy"] {
                let text = Note::new("crash_gave_up", &[("problem", problem)]).render(locale);
                assert!(!text.contains("problem_"), "{locale}: {text}");
            }
        }
    }
}
