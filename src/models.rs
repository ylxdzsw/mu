use anyhow::{Result, bail};
use serde::Serialize;

use crate::config::Config;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModelRef {
    pub canonical: String,
    pub provider_id: String,
    pub model_id: String,
    pub effort: Option<String>,
    pub processing: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModelChoice {
    candidates: Vec<ResolvedModelRef>,
    active: usize,
    floating: bool,
}

impl ResolvedModelChoice {
    pub fn active_model(&self) -> &ResolvedModelRef {
        &self.candidates[self.active]
    }

    pub fn is_floating(&self) -> bool {
        self.floating
    }

    pub fn resume_provider(&mut self, provider_id: Option<&str>) {
        self.active = provider_id
            .and_then(|id| self.candidates.iter().position(|c| c.provider_id == id))
            .unwrap_or(0);
    }

    pub fn advance(&mut self) -> bool {
        if !self.floating || self.active + 1 >= self.candidates.len() {
            return false;
        }
        self.active += 1;
        true
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AvailableModelsPayload {
    pub providers: Vec<AvailableProvider>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AvailableProvider {
    pub id: String,
    pub models: Vec<AvailableModel>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AvailableModel {
    pub id: String,
    pub model_id: String,
    pub supported_efforts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    pub replay_key: String,
}

pub fn first_model_choice(config: &Config) -> Result<ResolvedModelChoice> {
    for provider_id in config.provider_ids() {
        if let Some((model_id, _)) = config.models_for(provider_id).next() {
            return resolve_model_choice(config, &format!("{provider_id}/{model_id}"));
        }
    }
    bail!("no models configured in config.jsonc")
}

#[cfg(test)]
pub fn resolve_model_ref(config: &Config, raw: &str) -> Result<ResolvedModelRef> {
    resolve_model_choice(config, raw).map(|choice| choice.active_model().clone())
}

pub fn resolve_model_choice(config: &Config, raw: &str) -> Result<ResolvedModelChoice> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("empty model reference");
    }

    if raw.contains(['(', ')']) {
        bail!("parentheses are not allowed in model references; use provider/model or model");
    }

    let (fixed, model) = raw
        .split_once('/')
        .map_or((None, raw), |(id, model)| (Some(id), model));
    let (model, processing) = split_processing(model)?;
    let (model_id, effort) = split_model_effort(model);
    if model_id.trim().is_empty() {
        bail!("model reference `{raw}` is missing a model id");
    }

    let candidates: Vec<_> = config
        .provider_ids()
        .filter(|&id| {
            fixed.is_none_or(|provider| provider == id)
                && config.model_config(id, model_id).is_some()
        })
        .map(|provider_id| ResolvedModelRef {
            canonical: raw.to_owned(),
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            effort: effort.clone(),
            processing: processing.map(str::to_owned),
        })
        .collect();
    if candidates.is_empty() {
        bail!("model not configured: {raw}");
    }
    Ok(ResolvedModelChoice {
        candidates,
        active: 0,
        floating: fixed.is_none(),
    })
}

pub fn available_models(config: &Config) -> AvailableModelsPayload {
    let providers = config
        .provider_ids()
        .map(|provider_id| {
            let models = config
                .models_for(provider_id)
                .map(|(model_id, model)| AvailableModel {
                    id: format!("{provider_id}/{model_id}"),
                    model_id: model_id.clone(),
                    supported_efforts: model.supported_efforts.clone().unwrap_or_default(),
                    context_window: model.context_window,
                    replay_key: config.replay_key(provider_id, model_id),
                })
                .collect::<Vec<_>>();
            AvailableProvider {
                id: provider_id.to_owned(),
                models,
            }
        })
        .collect::<Vec<_>>();
    AvailableModelsPayload { providers }
}

fn split_model_effort(raw: &str) -> (&str, Option<String>) {
    raw.split_once(':')
        .filter(|(model_id, effort)| !model_id.is_empty() && !effort.is_empty())
        .map_or((raw, None), |(model_id, effort)| {
            (model_id, Some(effort.to_string()))
        })
}

pub(crate) fn split_processing(raw: &str) -> Result<(&str, Option<&str>)> {
    let Some((base, suffix)) = raw.split_once('@') else {
        return Ok((raw, None));
    };
    if suffix.is_empty() || suffix.contains(['@', ':']) {
        bail!("expected model[:effort]@service_tier");
    }
    if base.is_empty() {
        bail!("processing suffix requires a model id");
    }
    Ok((base, Some(suffix)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{OrderedMap, ProviderConfig};

    fn test_config() -> Config {
        crate::config::config_from_value(serde_json::json!({"providers": {
            "alpha": {"endpoint":"https://alpha.test/v1/chat/completions", "models":{
                "common-model":{"context_window":100, "supported_efforts":["low", "medium", "high"]},
                "nested/model":{"context_window":200}
            }},
            "beta": {"endpoint":"https://beta.test/v1/responses", "models":{
                "common-model":{"context_window":300, "supported_efforts":["max"]}
            }}
        }})).unwrap()
    }

    #[test]
    fn processing_suffix_is_canonical_and_follows_floating_selection() {
        for suffix in ["fast", "default", "priority", "provider-custom"] {
            let fixed =
                resolve_model_ref(&test_config(), &format!("alpha/common-model:high@{suffix}"))
                    .unwrap();
            assert_eq!(fixed.model_id, "common-model");
            assert_eq!(fixed.effort.as_deref(), Some("high"));
            assert_eq!(fixed.processing.as_deref(), Some(suffix));
            assert_eq!(fixed.canonical, format!("alpha/common-model:high@{suffix}"));
            let mut choice =
                resolve_model_choice(&test_config(), &format!("common-model@{suffix}")).unwrap();
            let canonical = format!("common-model@{suffix}");
            assert_eq!(choice.active_model().canonical, canonical);
            assert!(choice.advance());
            assert_eq!(choice.active_model().canonical, canonical);
            let restored =
                resolve_model_choice(&test_config(), &choice.active_model().canonical).unwrap();
            assert!(restored.is_floating());
            assert_eq!(restored.active_model().provider_id, "alpha");
        }
    }

    #[test]
    fn rejects_invalid_processing_suffixes() {
        for reference in [
            "common-model@",
            "common-model@fast:high",
            "common-model@fast@standard",
            "alpha/@fast",
        ] {
            assert!(
                resolve_model_choice(&test_config(), reference).is_err(),
                "{reference}"
            );
        }
    }

    #[test]
    fn bare_model_floats_in_provider_order_without_effort_filtering() {
        let mut choice =
            resolve_model_choice(&test_config(), "common-model:provider-custom").unwrap();

        assert!(choice.is_floating());
        assert_eq!(choice.active_model().provider_id, "alpha");
        assert_eq!(
            choice.active_model().canonical,
            "common-model:provider-custom"
        );
        assert!(choice.advance());
        assert_eq!(choice.active_model().provider_id, "beta");
        assert_eq!(
            choice.active_model().canonical,
            "common-model:provider-custom"
        );
        assert!(!choice.advance());
    }

    #[test]
    fn parentheses_are_not_selectors() {
        for raw in [
            "(beta)/common-model:high",
            "common-model:low(",
            "alpha/common-model@fast)",
        ] {
            assert!(resolve_model_choice(&test_config(), raw).is_err());
        }
    }

    #[test]
    fn first_model_skips_empty_providers_and_uses_configured_order() {
        let mut config = test_config();
        let providers = std::iter::once((
            "empty".into(),
            ProviderConfig {
                endpoint: "https://empty.test/chat/completions".into(),
                api_key_env: "EMPTY_KEY".into(),
                models: OrderedMap::default(),
            },
        ))
        .chain(
            config
                .providers
                .iter()
                .map(|(id, provider)| (id.clone(), provider.clone())),
        )
        .collect();
        config.providers = providers;

        let choice = first_model_choice(&config).unwrap();
        let resolved = choice.active_model();
        assert_eq!(resolved.canonical, "alpha/common-model");
    }

    #[test]
    fn available_models_uses_configured_order() {
        let payload = available_models(&test_config());
        assert_eq!(payload.providers[0].id, "alpha");
        assert_eq!(payload.providers[1].id, "beta");
        assert_eq!(payload.providers[0].models[0].id, "alpha/common-model");
        assert_eq!(payload.providers[0].models[1].id, "alpha/nested/model");
    }
}
