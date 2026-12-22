use std::time::Duration;

use super::TelegramConfig;
use crate::alerts::types::{severity_prefix, AlertMessage};

pub async fn send(cfg: &TelegramConfig, msg: &AlertMessage) -> anyhow::Result<()> {
    let text = format_markdown(msg);
    let url = format!("https://api.telegram.org/bot{}/sendMessage", cfg.bot_token);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let body = serde_json::json!({
        "chat_id": cfg.chat_id,
        "text": text,
        "parse_mode": "Markdown",
        "disable_web_page_preview": true,
    });

    let resp = client.post(&url).json(&body).send().await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow::anyhow!("Telegram API {status}: {body}"));
    }
    Ok(())
}

fn format_markdown(msg: &AlertMessage) -> String {
    let icon = if msg.state == "resolved" {
        "✅"
    } else {
        severity_prefix(&msg.severity)
    };
    let state_label = format!("{icon} *{}*", msg.state_label());

    let mut lines = vec![format!("{} — {}", state_label, escape_md(&msg.rule_name))];
    if let Some(srv) = &msg.server_label {
        lines.push(format!("{}: {}", msg.text("server"), escape_md(srv)));
    }
    lines.push(format!(
        "{}: {}",
        msg.text("scope"),
        escape_md(&msg.scope_label)
    ));

    if let Some(value) = msg.value_text() {
        lines.push(format!("{}: {value}", msg.metric_label()));
    }

    if let Some(ctx) = &msg.context {
        if !ctx.is_empty() {
            lines.push(escape_md(ctx));
        }
    }

    lines.push(format!("{}: {}", msg.text("time"), msg.time_str));

    lines.join("\n")
}

fn escape_md(s: &str) -> String {
    s.replace('_', "\\_")
        .replace('*', "\\*")
        .replace('`', "\\`")
        .replace('[', "\\[")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::types::sample;

    #[test]
    fn message_is_written_in_its_language() {
        assert_eq!(
            format_markdown(&sample("pt-BR", "firing")),
            "⚠️ *AVISO* — CPU alta no servidor\n\
             Servidor: vm1 (10.0.0.1)\n\
             Escopo: global\n\
             CPU: 91.20% (limite: > 85.00%)\n\
             contexto\n\
             Horário: 2026-12-22 10:00"
        );
        assert!(format_markdown(&sample("pt-BR", "resolved")).starts_with("✅ *RESOLVIDO*"));
    }
}
