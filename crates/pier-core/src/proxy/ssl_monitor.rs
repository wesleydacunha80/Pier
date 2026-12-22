use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use crate::state::AppState;

/// Background task: monitor SSL certificates via Traefik's acme.json.
///
/// Checks periodically, and also when woken via `state.ssl_notify` (e.g.
/// right after a domain is added — so the status transitions from
/// `provisioning` → `active` within seconds instead of minutes):
/// - Parses acme.json for provisioned certificates
/// - Updates domain ssl_status: pending/provisioning → active (when cert found)
/// - Updates ssl_expires_at from certificate data
/// - Marks domains as 'expired' when certificate has expired
pub fn start_ssl_monitor(state: Arc<AppState>) {
    let data_dir = state.config.data_dir.clone();

    crate::supervise::spawn("ssl_monitor", move || {
        let state = state.clone();
        let data_dir = data_dir.clone();
        async move {
            // Initial delay: wait 30s for Traefik to start and provision first certs
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;

            loop {
                if let Err(e) = check_certificates(&state, &data_dir).await {
                    tracing::debug!("SSL monitor: {e}");
                }
                // Poll every 60s, or sooner if woken by a domain add/remove.
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
                    _ = state.ssl_notify.notified() => {}
                }
            }
        }
    });
}

/// Certificates in Traefik's store: host (main name and SANs) → expiry as
/// RFC 3339, empty when it could not be read. No store yet is an empty map.
pub(crate) async fn load_certificates(data_dir: &Path) -> anyhow::Result<HashMap<String, String>> {
    let acme_path = data_dir.join("traefik").join("acme.json");
    if !acme_path.exists() {
        return Ok(HashMap::new());
    }
    let content = tokio::fs::read_to_string(&acme_path).await?;
    if content.trim().is_empty() {
        return Ok(HashMap::new());
    }
    Ok(read_certificates(&serde_json::from_str(&content)?))
}

/// Structure: { "<resolver>": { "Certificates": [ { "domain": { "main": "...",
/// "sans": [...] }, "certificate": "...", "key": "..." } ] } }
fn read_certificates(acme: &serde_json::Value) -> HashMap<String, String> {
    let mut found = HashMap::new();
    let certs = acme
        .as_object()
        .into_iter()
        .flat_map(|resolvers| resolvers.values())
        .filter_map(|r| r.get("Certificates").and_then(|c| c.as_array()))
        .flatten();
    for cert in certs {
        let expiry = cert
            .get("certificate")
            .and_then(|c| c.as_str())
            .and_then(parse_cert_expiry)
            .unwrap_or_default();
        let domain = cert.get("domain");
        let main = domain.and_then(|d| d.get("main")).and_then(|m| m.as_str());
        let sans = domain
            .and_then(|d| d.get("sans"))
            .and_then(|s| s.as_array())
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str());
        for host in main.into_iter().chain(sans).filter(|h| !h.is_empty()) {
            // Two resolvers can hold one host; the later expiry is the live one.
            let slot: &mut String = found.entry(host.to_string()).or_default();
            if *slot < expiry {
                slot.clone_from(&expiry);
            }
        }
    }
    found
}

/// `ssl_status` of a domain whose certificate ends at `expiry`.
fn status_for(
    expiry: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> &'static str {
    if expiry < now {
        "expired"
    } else if expiry < now + chrono::Duration::days(7) {
        "expiring"
    } else {
        "active"
    }
}

async fn check_certificates(state: &Arc<AppState>, data_dir: &Path) -> anyhow::Result<()> {
    let certs = load_certificates(data_dir).await?;
    if certs.is_empty() {
        return Ok(());
    }
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    update_domains(&db, &certs, chrono::Utc::now())
}

/// Bring `ssl_status` and `ssl_expires_at` in line with the certificates.
///
/// Whatever the current status: a domain already marked `expiring` or
/// `expired` has to turn `active` again once its certificate was renewed.
fn update_domains(
    db: &rusqlite::Connection,
    certs: &HashMap<String, String>,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<()> {
    let mut stmt = db.prepare("SELECT id, domain, ssl_status, ssl_expires_at FROM domains")?;
    let domains: Vec<(String, String, String, Option<String>)> = stmt
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .filter_map(|r| r.ok())
        .collect();

    for (id, domain, current_status, current_expiry) in &domains {
        // Strip path prefix for matching (acme.json only has hostnames)
        let hostname = domain.split('/').next().unwrap_or(domain);
        let Some(expiry_str) = certs.get(hostname) else {
            continue;
        };
        let Ok(expiry) = chrono::DateTime::parse_from_rfc3339(expiry_str) else {
            // Cert found but couldn't parse expiry — mark active anyway
            if current_status == "pending" || current_status == "provisioning" {
                let _ = db.execute(
                    "UPDATE domains SET ssl_status = 'active', updated_at = datetime('now') WHERE id = ?1",
                    [id],
                );
                tracing::info!("SSL active for {domain}");
            }
            continue;
        };
        let new_status = status_for(expiry.with_timezone(&chrono::Utc), now);
        if current_status == new_status && current_expiry.as_ref() == Some(expiry_str) {
            continue;
        }
        let _ = db.execute(
            "UPDATE domains SET ssl_status = ?2, ssl_expires_at = ?3, updated_at = datetime('now') WHERE id = ?1",
            rusqlite::params![id, new_status, expiry_str],
        );
        if new_status == "active" {
            tracing::info!("SSL active for {domain}");
        } else {
            tracing::warn!("SSL {new_status} for {domain} (expires: {expiry_str})");
        }
    }

    Ok(())
}

/// Parse a base64-encoded PEM chain and extract the NotAfter date of its first
/// certificate, the site's own; the ones after it are the issuer's.
fn parse_cert_expiry(b64_cert: &str) -> Option<String> {
    use base64::Engine;
    let pem_bytes = base64::engine::general_purpose::STANDARD
        .decode(b64_cert)
        .ok()?;
    let pem_str = String::from_utf8_lossy(&pem_bytes);

    let cert_b64: String = pem_str
        .lines()
        .map(str::trim)
        .skip_while(|l| !l.starts_with("-----BEGIN"))
        .skip(1)
        .take_while(|l| !l.starts_with("-----"))
        .collect();

    let der = base64::engine::general_purpose::STANDARD
        .decode(cert_b64)
        .ok()?;

    // Parse X.509 NotAfter from DER — look for the second UTCTime or GeneralizedTime
    // This is a simplified parser that works for Let's Encrypt certs
    parse_not_after_from_der(&der)
}

/// Minimal DER parser to extract NotAfter from X.509 certificate.
fn parse_not_after_from_der(der: &[u8]) -> Option<String> {
    // Find UTCTime (tag 0x17) or GeneralizedTime (tag 0x18) entries
    // In X.509, NotBefore is the first time, NotAfter is the second
    let mut times = Vec::new();
    let mut i = 0;
    while i < der.len().saturating_sub(2) {
        if der[i] == 0x17 {
            // UTCTime
            let len = der[i + 1] as usize;
            if i + 2 + len <= der.len() {
                if let Ok(s) = std::str::from_utf8(&der[i + 2..i + 2 + len]) {
                    if let Some(dt) = parse_utc_time(s) {
                        times.push(dt);
                    }
                }
            }
        } else if der[i] == 0x18 {
            // GeneralizedTime
            let len = der[i + 1] as usize;
            if i + 2 + len <= der.len() {
                if let Ok(s) = std::str::from_utf8(&der[i + 2..i + 2 + len]) {
                    if let Some(dt) = parse_generalized_time(s) {
                        times.push(dt);
                    }
                }
            }
        }
        i += 1;
    }

    // NotAfter is the second time field in the Validity sequence
    times.get(1).map(|dt| dt.to_rfc3339())
}

fn parse_utc_time(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    // Format: YYMMDDHHMMSSZ
    let s = s.trim_end_matches('Z');
    if s.len() < 12 {
        return None;
    }
    let year: i32 = s[0..2].parse().ok()?;
    let year = if year >= 50 { 1900 + year } else { 2000 + year };
    let month: u32 = s[2..4].parse().ok()?;
    let day: u32 = s[4..6].parse().ok()?;
    let hour: u32 = s[6..8].parse().ok()?;
    let min: u32 = s[8..10].parse().ok()?;
    let sec: u32 = s[10..12].parse().ok()?;

    chrono::NaiveDate::from_ymd_opt(year, month, day)?
        .and_hms_opt(hour, min, sec)
        .map(|ndt| ndt.and_utc())
}

fn parse_generalized_time(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    // Format: YYYYMMDDHHMMSSZ
    let s = s.trim_end_matches('Z');
    if s.len() < 14 {
        return None;
    }
    let year: i32 = s[0..4].parse().ok()?;
    let month: u32 = s[4..6].parse().ok()?;
    let day: u32 = s[6..8].parse().ok()?;
    let hour: u32 = s[8..10].parse().ok()?;
    let min: u32 = s[10..12].parse().ok()?;
    let sec: u32 = s[12..14].parse().ok()?;

    chrono::NaiveDate::from_ymd_opt(year, month, day)?
        .and_hms_opt(hour, min, sec)
        .map(|ndt| ndt.and_utc())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    /// A certificate as PEM, ending on the first of January of `year`.
    fn pem(year: i32) -> String {
        let mut params = rcgen::CertificateParams::new(vec!["a.example".to_string()]).unwrap();
        params.not_before = rcgen::date_time_ymd(2020, 1, 1);
        params.not_after = rcgen::date_time_ymd(year, 1, 1);
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().pem()
    }

    fn b64(text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    /// Let's Encrypt delivers the site's certificate followed by its issuer's.
    #[test]
    fn expiry_of_a_chain_is_that_of_the_first_certificate() {
        for _ in 0..5 {
            // Certificate sizes vary, and with them the padding between blocks.
            let chain = format!("{}\n{}", pem(2031), pem(2040));
            let expiry = parse_cert_expiry(&b64(&chain)).expect("readable");
            assert!(expiry.starts_with("2031-01-01"), "{expiry}");
        }
    }

    #[test]
    fn certificates_of_every_resolver_are_read() {
        let acme = serde_json::json!({
            "letsencrypt": { "Certificates": [
                { "domain": { "main": "a.example", "sans": ["b.example"] }, "certificate": b64(&pem(2031)) },
            ]},
            "other": { "Certificates": [
                { "domain": { "main": "a.example" }, "certificate": b64(&pem(2033)) },
                { "domain": { "main": "c.example" }, "certificate": "broken" },
            ]},
            "empty": { "Certificates": null },
        });
        let certs = read_certificates(&acme);
        assert_eq!(certs.len(), 3);
        assert!(certs["a.example"].starts_with("2033"));
        assert!(certs["b.example"].starts_with("2031"));
        assert_eq!(certs["c.example"], "");
    }

    #[test]
    fn a_renewed_certificate_clears_expiring_and_expired() {
        let db = crate::healing::tests::db();
        crate::healing::tests::add_service(&db, "web", "running");
        let now = chrono::Utc::now();
        for (id, status) in [
            ("a", "expiring"),
            ("b", "expired"),
            ("c", "provisioning"),
            ("d", "active"),
            ("e", "pending"),
        ] {
            db.execute(
                "INSERT INTO domains (id, domain, service_id, ssl_status) VALUES (?1, ?1 || '.example/x', 'web', ?2)",
                [id, status],
            )
            .unwrap();
        }
        let end = |days| (now + chrono::Duration::days(days)).to_rfc3339();
        let certs = HashMap::from([
            ("a.example".to_string(), end(80)),
            ("b.example".to_string(), end(80)),
            ("c.example".to_string(), end(80)),
            ("d.example".to_string(), end(3)),
        ]);
        update_domains(&db, &certs, now).unwrap();
        let status = |id: &str| -> String {
            db.query_row("SELECT ssl_status FROM domains WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
        };
        assert_eq!(status("a"), "active");
        assert_eq!(status("b"), "active");
        assert_eq!(status("c"), "active");
        assert_eq!(status("d"), "expiring");
        assert_eq!(status("e"), "pending", "no certificate yet");
        update_domains(&db, &certs, now + chrono::Duration::days(4)).unwrap();
        assert_eq!(status("d"), "expired");
    }
}
