use std::path::Path;

use dim_agent_types::ModelId;
use serde_json::Value;

pub(crate) use crate::client::configure::config::{read, remove, update, write};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelShortlistChange {
    Add(ModelId),
    Remove(ModelId),
}

pub fn saved_model_shortlist(home: &Path) -> Vec<ModelId> {
    read(home, MODEL_SHORTLIST_KEY)
        .map(parse_model_shortlist)
        .unwrap_or_default()
}

pub fn update_model_shortlist(
    home: &Path,
    change: &ModelShortlistChange,
) -> Result<Vec<ModelId>, String> {
    update(home, MODEL_SHORTLIST_KEY, |current| {
        let mut shortlist = current.map(parse_model_shortlist).unwrap_or_default();
        apply_model_shortlist_change(&mut shortlist, change);
        let next = if shortlist.is_empty() {
            None
        } else {
            Some(
                serde_json::to_value(&shortlist)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?,
            )
        };
        Ok((next, shortlist))
    })
}

fn apply_model_shortlist_change(shortlist: &mut Vec<ModelId>, change: &ModelShortlistChange) {
    match change {
        ModelShortlistChange::Add(target) => {
            if !target.provider_id.trim().is_empty()
                && !target.model_id.trim().is_empty()
                && !contains_model_shortlist(shortlist, &target.provider_id, &target.model_id)
            {
                shortlist.push(target.clone());
            }
        }
        ModelShortlistChange::Remove(target) => {
            shortlist.retain(|entry| {
                !(entry.provider_id == target.provider_id && entry.model_id == target.model_id)
            });
        }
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
    fn model_shortlist_updates_round_trip_preserving_order_and_removing_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert_eq!(saved_model_shortlist(home), Vec::new());

        let first = pair("openrouter", "gpt-5");
        let second = pair("openai", "gpt-5");
        let third = pair("anthropic", "claude-sonnet-4");
        assert_eq!(
            update_model_shortlist(home, &ModelShortlistChange::Add(first.clone())),
            Ok(vec![first.clone()])
        );
        assert_eq!(
            update_model_shortlist(home, &ModelShortlistChange::Add(second.clone())),
            Ok(vec![first.clone(), second.clone()])
        );
        assert_eq!(
            update_model_shortlist(home, &ModelShortlistChange::Add(third.clone())),
            Ok(vec![first.clone(), second.clone(), third.clone()])
        );
        assert_eq!(
            update_model_shortlist(home, &ModelShortlistChange::Add(first.clone())),
            Ok(vec![first.clone(), second.clone(), third.clone()]),
            "adding an already shortlisted pair is idempotent and keeps its order"
        );
        assert_eq!(
            saved_model_shortlist(home),
            vec![first.clone(), second.clone(), third.clone()]
        );

        assert_eq!(
            update_model_shortlist(home, &ModelShortlistChange::Remove(second.clone())),
            Ok(vec![first.clone(), third.clone()])
        );
        assert_eq!(
            update_model_shortlist(home, &ModelShortlistChange::Remove(second)),
            Ok(vec![first.clone(), third.clone()]),
            "removing an absent pair leaves other entries intact"
        );
        assert_eq!(
            update_model_shortlist(home, &ModelShortlistChange::Remove(first)),
            Ok(vec![third.clone()])
        );
        assert_eq!(
            update_model_shortlist(home, &ModelShortlistChange::Remove(third)),
            Ok(Vec::new())
        );
        assert_eq!(saved_model_shortlist(home), Vec::new());
        assert_eq!(read(home, MODEL_SHORTLIST_KEY), None);
    }

    #[test]
    fn concurrent_shortlist_updates_preserve_distinct_additions_and_removals() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert_eq!(
            update_model_shortlist(home, &ModelShortlistChange::Add(pair("seed", "keep"))),
            Ok(vec![pair("seed", "keep")])
        );
        assert_eq!(
            update_model_shortlist(home, &ModelShortlistChange::Add(pair("seed", "drop"))),
            Ok(vec![pair("seed", "keep"), pair("seed", "drop")])
        );

        std::thread::scope(|scope| {
            scope.spawn(|| {
                update_model_shortlist(home, &ModelShortlistChange::Remove(pair("seed", "drop")))
                    .unwrap();
            });
            for idx in 0..6 {
                scope.spawn(move || {
                    update_model_shortlist(
                        home,
                        &ModelShortlistChange::Add(pair("provider", &format!("model-{idx}"))),
                    )
                    .unwrap();
                });
            }
        });

        let saved = saved_model_shortlist(home);
        assert!(
            contains_model_shortlist(&saved, "seed", "keep"),
            "{saved:?}"
        );
        assert!(
            !contains_model_shortlist(&saved, "seed", "drop"),
            "{saved:?}"
        );
        for idx in 0..6 {
            assert!(
                contains_model_shortlist(&saved, "provider", &format!("model-{idx}")),
                "{saved:?}"
            );
        }
        assert_eq!(saved.len(), 7, "{saved:?}");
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
    fn resolve_keeps_order_distinct_providers_and_unavailable_entries() {
        let shortlist = vec![
            pair("openrouter", "gpt-5"),
            pair("openai", "gpt-5"),
            pair("anthropic", "sonnet"),
        ];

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
    }
}
