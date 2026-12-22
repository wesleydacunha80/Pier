//! Auto-healing settings, stored as `healing.*` rows.

use rusqlite::Connection;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub(crate) fn get(db: &Connection, key: &str) -> Option<String> {
    db.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
        r.get(0)
    })
    .ok()
}

pub(crate) fn put(db: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        [key, value],
    )?;
    Ok(())
}

pub(crate) fn remove(db: &Connection, key: &str) -> rusqlite::Result<()> {
    db.execute("DELETE FROM settings WHERE key = ?1", [key])?;
    Ok(())
}

pub(crate) fn get_json<T: DeserializeOwned>(db: &Connection, key: &str) -> Option<T> {
    serde_json::from_str(&get(db, key)?).ok()
}

pub(crate) fn put_json<T: Serialize>(db: &Connection, key: &str, value: &T) -> anyhow::Result<()> {
    put(db, key, &serde_json::to_string(value)?)?;
    Ok(())
}

const CRASH: &str = "healing.crash.enabled";
const UNHEALTHY: &str = "healing.crash.unhealthy";
const DISK: &str = "healing.disk.enabled";
const DISK_THRESHOLD: &str = "healing.disk.threshold";
const DISK_ORPHANS: &str = "healing.disk.orphan_images";
const SSL: &str = "healing.ssl.enabled";
const SSL_DAYS: &str = "healing.ssl.days";

const THRESHOLD_RANGE: std::ops::RangeInclusive<u8> = 50..=98;
/// Traefik renews 30 days ahead; past 25 every certificate would look late.
const DAYS_RANGE: std::ops::RangeInclusive<u8> = 3..=25;

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Healing {
    pub crash_enabled: bool,
    /// Also restart containers whose health check fails.
    pub crash_unhealthy: bool,
    pub disk_enabled: bool,
    /// Disk usage, in percent, that starts a cleanup.
    pub disk_threshold: u8,
    /// Also remove tagged images that nothing uses.
    pub disk_orphan_images: bool,
    pub ssl_enabled: bool,
    /// Days before expiry at which Traefik is made to retry.
    pub ssl_days: u8,
}

impl Default for Healing {
    fn default() -> Self {
        Self {
            crash_enabled: true,
            crash_unhealthy: false,
            disk_enabled: true,
            disk_threshold: 85,
            disk_orphan_images: false,
            ssl_enabled: true,
            ssl_days: 14,
        }
    }
}

/// Stored settings; an absent or unusable value is the default.
pub fn load(db: &Connection) -> Healing {
    let default = Healing::default();
    let flag = |key: &str, default: bool| match get(db, key).as_deref() {
        Some("true") => true,
        Some("false") => false,
        _ => default,
    };
    let number = |key: &str, range: std::ops::RangeInclusive<u8>, default: u8| {
        get(db, key)
            .and_then(|v| v.parse::<u8>().ok())
            .map_or(default, |v| v.clamp(*range.start(), *range.end()))
    };
    Healing {
        crash_enabled: flag(CRASH, default.crash_enabled),
        crash_unhealthy: flag(UNHEALTHY, default.crash_unhealthy),
        disk_enabled: flag(DISK, default.disk_enabled),
        disk_threshold: number(DISK_THRESHOLD, THRESHOLD_RANGE, default.disk_threshold),
        disk_orphan_images: flag(DISK_ORPHANS, default.disk_orphan_images),
        ssl_enabled: flag(SSL, default.ssl_enabled),
        ssl_days: number(SSL_DAYS, DAYS_RANGE, default.ssl_days),
    }
}

/// A partial change of the settings.
#[derive(Deserialize, Default)]
pub struct Update {
    pub crash_enabled: Option<bool>,
    pub crash_unhealthy: Option<bool>,
    pub disk_enabled: Option<bool>,
    pub disk_threshold: Option<i64>,
    pub disk_orphan_images: Option<bool>,
    pub ssl_enabled: Option<bool>,
    pub ssl_days: Option<i64>,
}

impl Update {
    /// The name of the first value out of its range, if any.
    pub fn invalid_field(&self) -> Option<&'static str> {
        let outside = |value: Option<i64>, range: std::ops::RangeInclusive<u8>| {
            value.is_some_and(|v| !u8::try_from(v).is_ok_and(|v| range.contains(&v)))
        };
        if outside(self.disk_threshold, THRESHOLD_RANGE) {
            Some("disk_threshold")
        } else if outside(self.ssl_days, DAYS_RANGE) {
            Some("ssl_days")
        } else {
            None
        }
    }
}

/// Store a change already checked with [`Update::invalid_field`].
pub fn save(db: &Connection, update: &Update) -> rusqlite::Result<()> {
    for (key, value) in [
        (CRASH, update.crash_enabled.map(|v| v.to_string())),
        (UNHEALTHY, update.crash_unhealthy.map(|v| v.to_string())),
        (DISK, update.disk_enabled.map(|v| v.to_string())),
        (DISK_THRESHOLD, update.disk_threshold.map(|v| v.to_string())),
        (
            DISK_ORPHANS,
            update.disk_orphan_images.map(|v| v.to_string()),
        ),
        (SSL, update.ssl_enabled.map(|v| v.to_string())),
        (SSL_DAYS, update.ssl_days.map(|v| v.to_string())),
    ] {
        if let Some(value) = value {
            put(db, key, &value)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_stored_means_the_defaults() {
        let db = crate::healing::tests::db();
        assert_eq!(load(&db), Healing::default());
    }

    #[test]
    fn unusable_values_fall_back_or_are_clamped() {
        let db = crate::healing::tests::db();
        put(&db, DISK_THRESHOLD, "5").unwrap();
        put(&db, SSL_DAYS, "soon").unwrap();
        put(&db, CRASH, "maybe").unwrap();
        let s = load(&db);
        assert_eq!(s.disk_threshold, 50);
        assert_eq!(s.ssl_days, 14);
        assert!(s.crash_enabled);
    }

    #[test]
    fn a_partial_update_changes_only_its_fields() {
        let db = crate::healing::tests::db();
        let update = Update {
            crash_enabled: Some(false),
            disk_threshold: Some(90),
            ..Default::default()
        };
        assert_eq!(update.invalid_field(), None);
        save(&db, &update).unwrap();
        assert_eq!(
            load(&db),
            Healing {
                crash_enabled: false,
                disk_threshold: 90,
                ..Default::default()
            }
        );
    }

    #[test]
    fn values_out_of_range_are_named() {
        let field = |disk_threshold, ssl_days| {
            Update {
                disk_threshold,
                ssl_days,
                ..Default::default()
            }
            .invalid_field()
        };
        assert_eq!(field(Some(99), None), Some("disk_threshold"));
        assert_eq!(field(Some(300), None), Some("disk_threshold"));
        assert_eq!(field(Some(80), Some(30)), Some("ssl_days"));
        assert_eq!(field(Some(80), Some(25)), None);
    }
}
