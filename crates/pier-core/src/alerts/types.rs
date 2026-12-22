use serde::{Deserialize, Serialize};

use super::text::label;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub metric: String,
    pub scope: String,
    pub scope_id: Option<String>,
    pub threshold: Option<f64>,
    pub comparison: String,
    pub duration_secs: i64,
    pub severity: String,
    pub channel: String,
    pub channel_config_enc: String,
    pub cooldown_mins: i64,
    pub last_triggered_at: Option<String>,
    pub last_value: Option<f64>,
    pub last_state: String,
    pub first_breach_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Fire,
    Resolve,
    NoChange,
}

#[derive(Debug, Clone)]
pub struct AlertMessage {
    pub rule_name: String,
    pub severity: String,
    pub state: String,
    pub metric: String,
    pub scope_label: String,
    /// Human-readable host where the event happened, e.g. "X1 (178.18.249.144)".
    pub server_label: Option<String>,
    pub value: Option<f64>,
    pub threshold: Option<f64>,
    pub comparison: String,
    pub context: Option<String>,
    /// Pre-formatted timestamp in the configured system timezone, e.g. "2026-04-19 18:42 MSK".
    /// Populated in `build_message` so channel modules don't need state access.
    pub time_str: String,
    /// Language the message is written in.
    pub locale: String,
}

pub fn severity_prefix(sev: &str) -> &'static str {
    match sev {
        "info" => "ℹ️",
        "critical" => "🚨",
        _ => "⚠️",
    }
}

impl AlertMessage {
    /// The `alert_messages` text `key` in the language of this message.
    pub fn text(&self, key: &str) -> String {
        label(&self.locale, key, key)
    }

    /// "RESOLVED", or the severity of a firing alert, in capitals.
    pub fn state_label(&self) -> String {
        if self.state == "resolved" {
            self.text("resolved").to_uppercase()
        } else {
            label(
                &self.locale,
                &format!("severity_{}", self.severity),
                &self.severity,
            )
            .to_uppercase()
        }
    }

    pub fn metric_label(&self) -> String {
        label(
            &self.locale,
            &format!("metric_{}", self.metric),
            &self.text("metric_other"),
        )
    }

    /// "91.20% (threshold: > 85.00%)", or the value alone for a rule without a
    /// threshold; `None` for alerts about an event.
    pub fn value_text(&self) -> Option<String> {
        let value = self.value?;
        let unit = match self.metric.as_str() {
            "cpu" | "ram" | "disk" | "container_cpu" | "container_ram" => "%".to_string(),
            "ssl_expiry" => format!(" {}", self.text("days")),
            _ => String::new(),
        };
        let Some(threshold) = self.threshold else {
            return Some(format!("{value:.2}{unit}"));
        };
        let comparison = match self.comparison.as_str() {
            "gt" => ">",
            "lt" => "<",
            "eq" => "=",
            other => other,
        };
        Some(format!(
            "{value:.2}{unit} ({}: {comparison} {threshold:.2}{unit})",
            self.text("threshold")
        ))
    }
}

#[cfg(test)]
pub fn sample(locale: &str, state: &str) -> AlertMessage {
    AlertMessage {
        rule_name: "CPU alta no servidor".into(),
        severity: "warning".into(),
        state: state.into(),
        metric: "cpu".into(),
        scope_label: "global".into(),
        server_label: Some("vm1 (10.0.0.1)".into()),
        value: Some(91.2),
        threshold: Some(85.0),
        comparison: "gt".into(),
        context: Some("contexto".into()),
        time_str: "2026-12-22 10:00".into(),
        locale: locale.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_follow_the_message_language() {
        let msg = sample("pt-BR", "firing");
        assert_eq!(msg.state_label(), "AVISO");
        assert_eq!(
            msg.value_text().as_deref(),
            Some("91.20% (limite: > 85.00%)")
        );
        assert_eq!(sample("pt-BR", "resolved").state_label(), "RESOLVIDO");
        let msg = sample("en", "firing");
        assert_eq!(msg.state_label(), "WARNING");
        assert_eq!(
            msg.value_text().as_deref(),
            Some("91.20% (threshold: > 85.00%)")
        );
    }

    #[test]
    fn certificate_days_and_unknown_metrics() {
        let mut msg = sample("pt-BR", "firing");
        msg.metric = "ssl_expiry".into();
        msg.comparison = "lt".into();
        msg.value = Some(3.0);
        msg.threshold = Some(14.0);
        assert_eq!(msg.metric_label(), "Vencimento do SSL");
        assert_eq!(
            msg.value_text().as_deref(),
            Some("3.00 dias (limite: < 14.00 dias)")
        );
        msg.metric = "something_new".into();
        assert_eq!(msg.metric_label(), "Métrica");
        msg.value = None;
        assert_eq!(msg.value_text(), None);
    }
}
