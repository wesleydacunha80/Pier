//! What the operator chose for the proxy: ACME contact, challenge and ports.
//!
//! With nothing chosen the result is exactly what Pier always did (HTTP-01 on
//! ports 80/443), down to the bytes of the static config: a difference there
//! would recreate Traefik on the first start after an update.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension};

pub const DEFAULT_HTTP_PORT: u16 = 80;
pub const DEFAULT_HTTPS_PORT: u16 = 443;
/// Port of the Traefik dashboard, published only when that is turned on.
pub const DASHBOARD_PORT: u16 = 8080;
const MAX_DELAY_SECS: u32 = 3600;

/// Everything in `settings` that a rollback has to put back.
pub const SETTING_KEYS: &[&str] = &[
    "proxy.acme_email",
    "proxy.acme_challenge",
    "proxy.dns_provider",
    "proxy.dns_env",
    "proxy.dns_resolvers",
    "proxy.dns_delay",
    "proxy.dns_skip_checks",
    "proxy.dns_remote",
    "proxy.http_port",
    "proxy.https_port",
];

/// ACME DNS-01 through one of the providers built into Traefik (lego).
#[derive(Clone, Default, PartialEq)]
pub struct DnsChallenge {
    pub provider: String,
    /// Credentials, as the environment variables the provider documents.
    pub env: BTreeMap<String, String>,
    /// `ip:port` of the DNS servers to ask, empty for the server's own.
    pub resolvers: Vec<String>,
    /// Seconds to wait before looking for the TXT record.
    pub delay_secs: u32,
    /// Do not look for the TXT record at all, only wait.
    pub skip_checks: bool,
    /// Also use it on remote servers, which then receive the credentials.
    pub remote: bool,
}

/// By hand so that a stray `{:?}` never prints credentials.
impl std::fmt::Debug for DnsChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DnsChallenge")
            .field("provider", &self.provider)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("resolvers", &self.resolvers)
            .field("delay_secs", &self.delay_secs)
            .field("skip_checks", &self.skip_checks)
            .field("remote", &self.remote)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProxyOptions {
    pub acme_email: String,
    pub dashboard: bool,
    /// `None`: HTTP-01, which needs port 80 reachable from the internet.
    pub dns: Option<DnsChallenge>,
    /// Ports of the server. Inside the container they are always 80 and 443.
    pub http_port: u16,
    pub https_port: u16,
}

impl ProxyOptions {
    pub fn new(acme_email: impl Into<String>, dashboard: bool) -> Self {
        Self {
            acme_email: acme_email.into(),
            dashboard,
            dns: None,
            http_port: DEFAULT_HTTP_PORT,
            https_port: DEFAULT_HTTPS_PORT,
        }
    }

    /// Read fresh from the database, never cached (see `read_acme_email`).
    pub fn load(db: &Connection) -> Self {
        let mut options = Self::new(
            super::read_acme_email(db),
            get(db, "proxy.dashboard") == "true",
        );
        options.http_port = port(db, "proxy.http_port", DEFAULT_HTTP_PORT);
        options.https_port = https_port(db);
        if get(db, "proxy.acme_challenge") == "dns" {
            options.dns = Some(load_dns(db)).filter(|d| !d.provider.is_empty());
        }
        options
    }

    /// The same for a remote server: its ports are its own business, and it
    /// gets the DNS credentials only when the operator said so.
    pub fn for_remote(mut self) -> Self {
        self.dashboard = false;
        self.http_port = DEFAULT_HTTP_PORT;
        self.https_port = DEFAULT_HTTPS_PORT;
        self.dns = self.dns.filter(|d| d.remote);
        self
    }

    /// `NAME=value` for the container, `None` when there is nothing to set.
    pub fn container_env(&self) -> Option<Vec<String>> {
        let dns = self.dns.as_ref().filter(|d| !d.env.is_empty())?;
        Some(dns.env.iter().map(|(k, v)| format!("{k}={v}")).collect())
    }
}

/// The saved DNS settings, also while HTTP-01 is the one in use.
pub fn load_dns(db: &Connection) -> DnsChallenge {
    DnsChallenge {
        provider: get(db, "proxy.dns_provider"),
        // Unreadable credentials (another PIER_SECRET) must not keep Traefik
        // from starting: the sites run on the certificates already issued.
        env: load_env(db).unwrap_or_else(|e| {
            tracing::error!("DNS challenge credentials: {e}");
            BTreeMap::new()
        }),
        resolvers: get(db, "proxy.dns_resolvers")
            .split(',')
            .filter(|r| !r.is_empty())
            .map(str::to_string)
            .collect(),
        delay_secs: get(db, "proxy.dns_delay").parse().unwrap_or(0),
        skip_checks: get(db, "proxy.dns_skip_checks") == "true",
        remote: get(db, "proxy.dns_remote") == "true",
    }
}

/// Saved credentials, decrypted.
pub fn load_env(db: &Connection) -> Result<BTreeMap<String, String>, String> {
    let stored = get(db, "proxy.dns_env");
    if stored.is_empty() {
        return Ok(BTreeMap::new());
    }
    crate::crypto::decrypt(&stored, &crate::crypto::get_secret_key())
        .ok()
        .and_then(|plain| serde_json::from_str(&plain).ok())
        .ok_or_else(|| {
            "the saved values cannot be decrypted with this server's key, enter them again"
                .to_string()
        })
}

/// Save the DNS settings. The credentials are encrypted or not saved at all.
pub fn save_dns(db: &Connection, dns: &DnsChallenge) -> anyhow::Result<()> {
    let env = if dns.env.is_empty() {
        String::new()
    } else {
        let plain = serde_json::to_string(&dns.env)?;
        crate::crypto::encrypt(&plain, &crate::crypto::get_secret_key())
            .map_err(|e| anyhow::anyhow!("Encrypt DNS credentials: {e}"))?
    };
    set(db, "proxy.dns_provider", &dns.provider)?;
    set(db, "proxy.dns_env", &env)?;
    set(db, "proxy.dns_resolvers", &dns.resolvers.join(","))?;
    set(db, "proxy.dns_delay", &dns.delay_secs.to_string())?;
    set(db, "proxy.dns_skip_checks", bool_str(dns.skip_checks))?;
    set(db, "proxy.dns_remote", bool_str(dns.remote))?;
    Ok(())
}

pub fn set(db: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        [key, value],
    )
    .map(|_| ())
}

/// Current values of [`SETTING_KEYS`], `None` for the ones not set.
pub fn snapshot(db: &Connection) -> rusqlite::Result<Vec<(&'static str, Option<String>)>> {
    SETTING_KEYS
        .iter()
        .map(|key| {
            let value = db
                .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                    row.get(0)
                })
                .optional()?;
            Ok((*key, value))
        })
        .collect()
}

pub fn restore(
    db: &Connection,
    snapshot: &[(&'static str, Option<String>)],
) -> rusqlite::Result<()> {
    for (key, value) in snapshot {
        match value {
            Some(value) => set(db, key, value)?,
            None => {
                db.execute("DELETE FROM settings WHERE key = ?1", [key])?;
            }
        }
    }
    Ok(())
}

pub fn bool_str(value: bool) -> &'static str {
    if value {
        "true"
    } else {
        "false"
    }
}

fn get(db: &Connection, key: &str) -> String {
    db.query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
        row.get(0)
    })
    .unwrap_or_default()
}

/// Just this one, for the pages that link to the sites.
pub fn https_port(db: &Connection) -> u16 {
    port(db, "proxy.https_port", DEFAULT_HTTPS_PORT)
}

fn port(db: &Connection, key: &str, default: u16) -> u16 {
    get(db, key)
        .parse()
        .ok()
        .filter(|p| *p != 0)
        .unwrap_or(default)
}

/// Check and tidy up what came from the panel. These values end up in YAML and
/// in the environment of a container, so only the expected shapes pass.
pub fn validate_dns(dns: &mut DnsChallenge) -> Result<(), String> {
    dns.provider = dns.provider.trim().to_ascii_lowercase();
    if dns.provider.is_empty() {
        return Err("Choose the DNS provider".into());
    }
    if dns.provider.len() > 40
        || !dns
            .provider
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(format!("'{}' is not a DNS provider code", dns.provider));
    }
    // `manual` waits for someone at a terminal, `exec` runs a program that the
    // Traefik image does not have. Neither can work here.
    if ["manual", "exec"].contains(&dns.provider.as_str()) {
        return Err(format!(
            "The '{}' provider does not work in a container",
            dns.provider
        ));
    }

    if dns.env.len() > 30 {
        return Err("Too many DNS provider variables".into());
    }
    for (name, value) in &dns.env {
        let valid = name.len() <= 100
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && !name.is_empty();
        if !valid {
            return Err(format!("'{name}' is not a valid variable name"));
        }
        let upper = name.to_ascii_uppercase();
        if upper == "PATH" || upper.starts_with("LD_") || upper.starts_with("TRAEFIK_") {
            return Err(format!("The variable {name} cannot be set here"));
        }
        if value.is_empty() {
            return Err(format!("{name} has no value"));
        }
        if value.len() > 8192 || value.chars().any(char::is_control) {
            return Err(format!(
                "The value of {name} is too long or has line breaks; \
                 for a key file use the variable that takes its path"
            ));
        }
    }

    let mut resolvers = Vec::new();
    for entry in &dns.resolvers {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let address = if let Ok(address) = entry.parse::<std::net::SocketAddr>() {
            address
        } else if let Ok(ip) = entry.parse::<std::net::IpAddr>() {
            std::net::SocketAddr::new(ip, 53)
        } else {
            return Err(format!(
                "'{entry}' is not a DNS server address (IP or IP:port)"
            ));
        };
        if address.port() == 0 {
            return Err(format!("'{entry}' has no valid port"));
        }
        resolvers.push(address.to_string());
    }
    if resolvers.len() > 5 {
        return Err("Use at most 5 DNS servers".into());
    }
    dns.resolvers = resolvers;

    if dns.delay_secs > MAX_DELAY_SECS {
        return Err(format!("The wait can be at most {MAX_DELAY_SECS} seconds"));
    }
    if dns.skip_checks && dns.delay_secs == 0 {
        return Err("Without checking the record, set how long to wait for it".into());
    }
    Ok(())
}

/// Problems with the chosen ports that need no look at the server.
pub fn validate_ports(options: &ProxyOptions, panel_port: u16) -> Result<(), String> {
    let (http, https) = (options.http_port, options.https_port);
    if http == 0 || https == 0 {
        return Err("Ports go from 1 to 65535".into());
    }
    if http == https {
        return Err("HTTP and HTTPS need different ports".into());
    }
    for port in [http, https] {
        if port == panel_port {
            return Err(format!("Port {port} is the one of this panel"));
        }
    }
    validate_dashboard(options)
}

/// The dashboard has a fixed port, which the sites may already be using.
pub fn validate_dashboard(options: &ProxyOptions) -> Result<(), String> {
    if options.dashboard && [options.http_port, options.https_port].contains(&DASHBOARD_PORT) {
        return Err(format!(
            "Port {DASHBOARD_PORT} is the one of the Traefik dashboard"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE users (email TEXT, role TEXT);",
        )
        .unwrap();
        db
    }

    fn dns() -> DnsChallenge {
        DnsChallenge {
            provider: "cloudflare".into(),
            env: BTreeMap::from([("CF_DNS_API_TOKEN".into(), "s3cret".into())]),
            ..Default::default()
        }
    }

    #[test]
    fn nothing_saved_means_the_defaults() {
        let options = ProxyOptions::load(&db());
        assert_eq!(options, ProxyOptions::new("admin@pier.local", false));
        assert_eq!(options.container_env(), None);
    }

    #[test]
    fn dns_settings_survive_a_round_trip_encrypted() {
        let db = db();
        let mut wanted = dns();
        wanted.resolvers = vec!["1.1.1.1:53".into(), "[2606:4700::1]:53".into()];
        wanted.delay_secs = 30;
        wanted.remote = true;
        save_dns(&db, &wanted).unwrap();

        let stored = get(&db, "proxy.dns_env");
        assert!(stored.starts_with("ENC:"));
        assert!(!stored.contains("s3cret"));
        // Saved, but HTTP-01 is still the one in use.
        assert_eq!(ProxyOptions::load(&db).dns, None);
        set(&db, "proxy.acme_challenge", "dns").unwrap();
        assert_eq!(ProxyOptions::load(&db).dns, Some(wanted));
    }

    #[test]
    fn unreadable_credentials_do_not_stop_the_proxy() {
        let db = db();
        save_dns(&db, &dns()).unwrap();
        set(&db, "proxy.acme_challenge", "dns").unwrap();
        set(&db, "proxy.dns_env", "ENC:AAAA:AAAA").unwrap();
        assert!(load_env(&db).is_err());
        let loaded = ProxyOptions::load(&db).dns.unwrap();
        assert_eq!(loaded.provider, "cloudflare");
        assert!(loaded.env.is_empty());
    }

    #[test]
    fn snapshot_restores_values_and_absences() {
        let db = db();
        set(&db, "proxy.https_port", "8444").unwrap();
        let before = snapshot(&db).unwrap();
        set(&db, "proxy.https_port", "9443").unwrap();
        set(&db, "proxy.acme_challenge", "dns").unwrap();
        restore(&db, &before).unwrap();
        assert_eq!(snapshot(&db).unwrap(), before);
        assert_eq!(get(&db, "proxy.https_port"), "8444");
        assert_eq!(get(&db, "proxy.acme_challenge"), "");
    }

    #[test]
    fn remote_servers_get_credentials_only_when_asked() {
        let mut options = ProxyOptions::new("a@example.com", true);
        options.https_port = 8444;
        options.dns = Some(dns());
        let remote = options.clone().for_remote();
        assert_eq!(remote, ProxyOptions::new("a@example.com", false));
        options.dns.as_mut().unwrap().remote = true;
        assert!(options.for_remote().container_env().is_some());
    }

    #[test]
    fn debug_output_hides_credentials() {
        let text = format!("{:?}", dns());
        assert!(text.contains("CF_DNS_API_TOKEN"));
        assert!(!text.contains("s3cret"));
    }

    #[test]
    fn dns_input_is_normalized() {
        let mut d = dns();
        d.provider = " Cloudflare ".into();
        d.resolvers = vec![" 1.1.1.1 ".into(), "".into(), "2606:4700::1".into()];
        validate_dns(&mut d).unwrap();
        assert_eq!(d.provider, "cloudflare");
        assert_eq!(d.resolvers, ["1.1.1.1:53", "[2606:4700::1]:53"]);
    }

    #[test]
    fn bad_dns_input_is_refused() {
        let refused = |change: &dyn Fn(&mut DnsChallenge)| {
            let mut d = dns();
            change(&mut d);
            validate_dns(&mut d).is_err()
        };
        for provider in ["", "manual", "exec", "a\"b", "x\ny", "../x"] {
            assert!(refused(&|d| d.provider = provider.into()), "{provider}");
        }
        for name in ["", "A B", "1A", "A=B", "PATH", "LD_PRELOAD", "TRAEFIK_LOG"] {
            assert!(
                refused(&|d| {
                    d.env.insert(name.into(), "x".into());
                }),
                "{name}"
            );
        }
        for value in ["", "a\nb", "a\0b"] {
            assert!(refused(&|d| {
                d.env.insert("A".into(), value.into());
            }));
        }
        for resolver in ["dns.example.com", "1.1.1.1:0", "1.1.1.1\"", "x"] {
            assert!(refused(&|d| d.resolvers = vec![resolver.into()]));
        }
        assert!(refused(&|d| d.delay_secs = 3601));
        assert!(refused(&|d| d.skip_checks = true));
        assert!(!refused(&|d| {
            d.skip_checks = true;
            d.delay_secs = 60;
        }));
    }

    #[test]
    fn port_conflicts_are_refused() {
        let check = |http, https, dashboard| {
            let mut o = ProxyOptions::new("a@example.com", dashboard);
            (o.http_port, o.https_port) = (http, https);
            validate_ports(&o, 8443).is_ok()
        };
        assert!(check(80, 443, true));
        assert!(check(8081, 8444, true));
        assert!(!check(0, 443, false));
        assert!(!check(443, 443, false));
        assert!(!check(80, 8443, false));
        assert!(!check(8080, 443, true));
        assert!(check(8080, 443, false));
    }

    #[test]
    fn dashboard_is_refused_while_the_sites_use_its_port() {
        let mut o = ProxyOptions::new("a@example.com", true);
        assert!(validate_dashboard(&o).is_ok());
        o.https_port = DASHBOARD_PORT;
        assert!(validate_dashboard(&o).is_err());
        o.dashboard = false;
        assert!(validate_dashboard(&o).is_ok());
    }
}
