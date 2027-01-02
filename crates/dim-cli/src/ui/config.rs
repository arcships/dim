use std::path::Path;

use dim_agent_types::ModelId;
use serde_json::Value;

pub(crate) use crate::client::configure::config::{read, remove, write};

const TERMINAL_MODE_KEY: &str = "tuiMode";

pub fn saved_fullscreen(home: &Path) -> bool {
    read(home, TERMINAL_MODE_KEY).is_some_and(|mode| mode == "fullscreen")
}

pub fn save_fullscreen(home: &Path, fullscreen: bool) -> Option<String> {
    let mode = if fullscreen {
        "fullscreen"
    } else {
        "scrollback"
    };
    write(home, TERMINAL_MODE_KEY, mode.into())
}

const SHOW_ACP_KEY: &str = "showAcpSessions";

pub fn saved_show_acp(home: &Path) -> bool {
    read(home, SHOW_ACP_KEY).is_some_and(|value| value == true)
}

pub fn save_show_acp(home: &Path, show: bool) -> Option<String> {
    write(home, SHOW_ACP_KEY, show.into())
}

const PERMISSION_KEY: &str = "permission";

pub fn saved_permission(home: &Path) -> Option<String> {
    read(home, PERMISSION_KEY)
        .or_else(|| read(home, "permissionPreset"))
        .and_then(|value| value.as_str().map(str::to_owned))
}

const MODEL_SHORTLIST_KEY: &str = "tuiModelShortlist";

pub fn saved_model_shortlist(home: &Path) -> Vec<ModelId> {
    read(home, MODEL_SHORTLIST_KEY)
        .map(parse_model_shortlist)
        .unwrap_or_default()
}

pub fn save_model_shortlist(home: &Path, shortlist: &[ModelId]) -> Option<String> {
    let normalized = normalize_model_shortlist(shortlist.iter().cloned());
    if normalized.is_empty() {
        return remove(home, MODEL_SHORTLIST_KEY);
    }
    match serde_json::to_value(&normalized) {
        Ok(value) => write(home, MODEL_SHORTLIST_KEY, value),
        Err(error) => Some(error.to_string()),
    }
}

pub fn parse_model_shortlist(value: Value) -> Vec<ModelId> {
    let Value::Array(entries) = value else {
        return Vec::new();
    };
    normalize_model_shortlist(
        entries
            .into_iter()
            .filter_map(|entry| serde_json::from_value::<ModelId>(entry).ok()),
    )
}

pub fn contains_model_shortlist(shortlist: &[ModelId], provider_id: &str, model_id: &str) -> bool {
    shortlist
        .iter()
        .any(|entry| entry.provider_id == provider_id && entry.model_id == model_id)
}

pub fn toggle_model_shortlist(shortlist: &mut Vec<ModelId>, target: ModelId) -> bool {
    if let Some(index) = shortlist.iter().position(|entry| {
        entry.provider_id == target.provider_id && entry.model_id == target.model_id
    }) {
        shortlist.remove(index);
        false
    } else {
        shortlist.push(target);
        true
    }
}

pub fn resolve_model_shortlist<'a, T>(
    shortlist: &[ModelId],
    available: &'a [T],
    mut id_of: impl FnMut(&T) -> (&str, &str),
) -> Vec<&'a T> {
    shortlist
        .iter()
        .filter_map(|wanted| {
            available.iter().find(|item| {
                let (provider_id, model_id) = id_of(item);
                provider_id == wanted.provider_id && model_id == wanted.model_id
            })
        })
        .collect()
}

fn normalize_model_shortlist(entries: impl IntoIterator<Item = ModelId>) -> Vec<ModelId> {
    let mut normalized = Vec::new();
    for entry in entries {
        if entry.provider_id.trim().is_empty() || entry.model_id.trim().is_empty() {
            continue;
        }
        if !contains_model_shortlist(&normalized, &entry.provider_id, &entry.model_id) {
            normalized.push(entry);
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pair(provider_id: &str, model_id: &str) -> ModelId {
        ModelId {
            provider_id: provider_id.into(),
            model_id: model_id.into(),
        }
    }

    #[test]
    fn model_shortlist_round_trips_preserving_order_and_removing_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert_eq!(saved_model_shortlist(home), Vec::new());

        let expected = vec![
            pair("openrouter", "gpt-5"),
            pair("openai", "gpt-5"),
            pair("anthropic", "claude-sonnet-4"),
        ];
        assert_eq!(save_model_shortlist(home, &expected), None);
        assert_eq!(saved_model_shortlist(home), expected);

        assert_eq!(save_model_shortlist(home, &[]), None);
        assert_eq!(saved_model_shortlist(home), Vec::new());
        assert_eq!(read(home, MODEL_SHORTLIST_KEY), None);
    }

    #[test]
    fn model_shortlist_deduplicates_and_ignores_malformed_entries() {
        let parsed = parse_model_shortlist(json!([
            {"providerId": "openai", "modelId": "gpt-5"},
            {"providerId": "", "modelId": "gpt-5"},
            {"providerId": "openai", "modelId": "   "},
            "not-an-object",
            {"providerId": "anthropic"},
            42,
            null,
            {"providerId": "openrouter", "modelId": "gpt-5"},
            {"providerId": "openai", "modelId": "gpt-5"}
        ]));
        assert_eq!(
            parsed,
            vec![pair("openai", "gpt-5"), pair("openrouter", "gpt-5")]
        );
        assert_eq!(
            parse_model_shortlist(json!({"providerId": "a"})),
            Vec::new()
        );
        assert_eq!(parse_model_shortlist(json!("invalid")), Vec::new());
    }

    #[test]
    fn toggle_and_resolve_keep_order_distinct_providers_and_unavailable_entries() {
        let mut shortlist = Vec::new();
        assert!(toggle_model_shortlist(
            &mut shortlist,
            pair("openrouter", "gpt-5")
        ));
        assert!(toggle_model_shortlist(
            &mut shortlist,
            pair("openai", "gpt-5")
        ));
        assert!(toggle_model_shortlist(
            &mut shortlist,
            pair("anthropic", "sonnet")
        ));
        assert_eq!(
            shortlist,
            vec![
                pair("openrouter", "gpt-5"),
                pair("openai", "gpt-5"),
                pair("anthropic", "sonnet"),
            ]
        );

        let partial_catalog = vec![
            ("anthropic", "sonnet", "Anthropic Sonnet"),
            ("openrouter", "gpt-5", "OpenRouter GPT-5"),
            ("openai", "other", "OpenAI Other"),
        ];
        let resolved =
            resolve_model_shortlist(&shortlist, &partial_catalog, |item| (item.0, item.1));
        assert_eq!(
            resolved.iter().map(|item| item.2).collect::<Vec<_>>(),
            vec!["OpenRouter GPT-5", "Anthropic Sonnet"]
        );
        assert_eq!(
            shortlist.len(),
            3,
            "unavailable entries stay in the shortlist"
        );

        let restored_catalog = vec![
            ("openai", "gpt-5", "OpenAI GPT-5"),
            ("anthropic", "sonnet", "Anthropic Sonnet"),
            ("openrouter", "gpt-5", "OpenRouter GPT-5"),
        ];
        let resolved =
            resolve_model_shortlist(&shortlist, &restored_catalog, |item| (item.0, item.1));
        assert_eq!(
            resolved.iter().map(|item| item.2).collect::<Vec<_>>(),
            vec!["OpenRouter GPT-5", "OpenAI GPT-5", "Anthropic Sonnet"]
        );

        assert!(!toggle_model_shortlist(
            &mut shortlist,
            pair("openai", "gpt-5")
        ));
        assert_eq!(
            shortlist,
            vec![pair("openrouter", "gpt-5"), pair("anthropic", "sonnet")]
        );
    }
}
