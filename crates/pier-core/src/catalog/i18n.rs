//! Translations of the texts of the catalog templates.
//!
//! The templates under `templates/` are written in English. Short texts are
//! looked up by the English text itself and long descriptions by template id,
//! so one without a translation is shown in English.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::Deserialize;

use super::CatalogMeta;
use crate::i18n::current_locale;

#[derive(Deserialize)]
struct Translations {
    texts: HashMap<String, String>,
    long: HashMap<String, String>,
}

static PT_BR: LazyLock<Translations> = LazyLock::new(|| {
    serde_json::from_str(include_str!("pt-BR.json")).expect("catalog translations are valid JSON")
});

fn translations() -> Option<&'static Translations> {
    (current_locale() == "pt-BR").then(|| &*PT_BR)
}

/// A description, label or placeholder in the language of the request.
pub fn text(english: &str) -> String {
    translations()
        .and_then(|t| t.texts.get(english))
        .map_or(english, String::as_str)
        .to_string()
}

pub fn long_description(meta: &CatalogMeta) -> Option<String> {
    let english = meta.long_description.as_ref()?;
    Some(
        translations()
            .and_then(|t| t.long.get(&meta.id))
            .unwrap_or(english)
            .clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::CURRENT_LOCALE;

    #[tokio::test]
    async fn catalog_follows_the_request_language() {
        let catalog = crate::catalog::load_catalog();
        let item = catalog.iter().find(|i| i.meta.id == "postgresql").unwrap();
        assert_eq!(text(&item.meta.description), item.meta.description);
        assert_eq!(long_description(&item.meta), item.meta.long_description);

        CURRENT_LOCALE
            .scope("pt-BR".to_string(), async {
                assert_eq!(
                    text(&item.meta.description),
                    "Banco de dados relacional avançado de código aberto"
                );
                assert_ne!(long_description(&item.meta), item.meta.long_description);
                assert_eq!(text("my-app"), "my-app");
            })
            .await;
    }
}
