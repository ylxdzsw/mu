use anyhow::{Result, bail};
use serde::Serialize;
use std::process::Command;

use crate::compaction::soft_compaction_threshold;
use crate::config::Config;
use crate::models::{
    AvailableModelsPayload, ResolvedModelChoice, ResolvedModelRef, available_models,
    first_model_choice, resolve_model_choice,
};
use crate::mount::Mounts;
use crate::skills::{CommandMeta, SkillMeta};
use crate::store::{Session, Store, UnsupportedSessionVersion};

#[derive(clap::Args, Debug, Clone, Default)]
pub struct InvocationOverrides {
    #[arg(short = 's', long, conflicts_with = "continue_current")]
    pub session: Option<String>,

    /// Continue the last selected session in this scope
    #[arg(short = 'c', long = "continue", conflicts_with = "session")]
    pub continue_current: bool,

    /// Model reference: [provider/]model[:effort][@service_tier]
    #[arg(short = 'm', long)]
    pub model: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ResolvedInvocation {
    pub attached_session: Option<Session>,
    pub model: ResolvedModelChoice,
    pub model_fallback: Option<ModelFallback>,
    pub ignored_current_session: Option<UnsupportedSessionVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFallback {
    pub remembered: String,
    pub selected: String,
}

#[derive(Debug, Clone)]
pub struct ResolvedModelSelection {
    pub model: ResolvedModelChoice,
    pub fallback: Option<ModelFallback>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusModel {
    pub provider_id: String,
    pub model_id: String,
    pub effort: Option<String>,
    pub processing: Option<String>,
    pub canonical: String,
    pub display: String,
    pub replay_key: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub model: StatusModel,
    pub output: crate::OutputFormat,
    pub session_id: Option<String>,
    pub mounts: Mounts,
    pub context_tokens: Option<u64>,
    pub context_usage_source: Option<ContextUsageSource>,
    pub project_root: Option<String>,
    pub context_window: Option<u64>,
    pub compaction_soft_threshold_tokens: Option<u64>,
    pub supported_effort_levels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git: Option<GitStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<crate::store::SessionSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_provider_tier: Option<crate::store::ProviderTier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<StatusActiveTurn>,
    /// False while a submitted prompt is queued or a turn is unfinished.
    pub clean: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_models: Option<AvailableModelsPayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<CommandMeta>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<SkillMeta>>,
    #[serde(skip)]
    pub ignored_current_session: Option<UnsupportedSessionVersion>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContextUsageSource {
    Reported,
    Estimated,
}

#[derive(Debug, Clone, Serialize)]
pub struct GitStatus {
    pub branch: Option<String>,
    pub dirty: Option<bool>,
    pub git_dir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct StatusActiveTurn {
    pub busy: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompactionStatus {
    pub latest_summary_seq: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StatusIncludes {
    pub git: bool,
    pub session_details: bool,
    pub models: bool,
}

pub fn resolve_invocation(
    store: &Store,
    config: &Config,
    overrides: &InvocationOverrides,
) -> Result<ResolvedInvocation> {
    if overrides.session.is_some() && overrides.continue_current {
        bail!("use either -s/--session or -c/--continue, not both");
    }

    let mut ignored_current_session = None;
    let mut remembered = None;
    let attached_session = if let Some(id) = &overrides.session {
        Some(
            store
                .get_session(id)?
                .ok_or_else(|| crate::session_not_found(id))?,
        )
    } else if overrides.continue_current || overrides.model.is_none() {
        match store.current_session() {
            Ok(session) if overrides.continue_current => session,
            Ok(session) => {
                remembered = session.and_then(|s| s.last_model);
                None
            }
            Err(error) => {
                ignored_current_session = Some(error.downcast::<UnsupportedSessionVersion>()?);
                None
            }
        }
    } else {
        None
    };
    let selection = if let Some(session) = &attached_session {
        resolve_session_model_selection(store, config, session, overrides.model.as_deref())?
    } else {
        let (model, unavailable) = if let Some(explicit) = &overrides.model {
            (resolve_model_choice(config, explicit)?, None)
        } else {
            resolve_scope_selection(config, remembered)?
        };
        finish_selection(model, unavailable)
    };

    Ok(ResolvedInvocation {
        attached_session,
        model: selection.model,
        model_fallback: selection.fallback,
        ignored_current_session,
    })
}

fn resolve_scope_selection(
    config: &Config,
    remembered: Option<String>,
) -> Result<(ResolvedModelChoice, Option<String>)> {
    if let Some(reference) = &remembered
        && let Ok(model) = resolve_model_choice(config, reference)
    {
        return Ok((model, None));
    }
    Ok((first_model_choice(config)?, remembered))
}

pub fn resolve_session_model(
    store: &Store,
    config: &Config,
    session: &Session,
) -> Result<ResolvedModelChoice> {
    Ok(resolve_session_model_selection(store, config, session, None)?.model)
}

pub fn resolve_session_model_selection(
    store: &Store,
    config: &Config,
    session: &Session,
    override_ref: Option<&str>,
) -> Result<ResolvedModelSelection> {
    let selected = override_ref.or(session.last_model.as_deref());
    let (mut model, unavailable) = match selected.map(|s| resolve_model_choice(config, s)) {
        Some(Ok(model)) => (model, None),
        // A submission awaiting its first request is an instruction, not a
        // historical preference. Never reroute it if configuration changes.
        Some(Err(error)) if override_ref.is_some() || session.model_from_queue => {
            return Err(error);
        }
        _ => {
            let remembered = match store.current_session() {
                Ok(current) => current.and_then(|s| s.last_model),
                Err(error) if error.is::<UnsupportedSessionVersion>() => None,
                Err(error) => return Err(error),
            };
            let (model, unavailable) = resolve_scope_selection(config, remembered)?;
            (model, session.last_model.clone().or(unavailable))
        }
    };
    if model.is_floating() {
        let id = &model.active_model().model_id;
        let provider = store
            .latest_floating_provider(&session.id, id, |p| config.model_config(p, id).is_some())?;
        model.resume_provider(provider.as_deref());
    }
    Ok(finish_selection(model, unavailable))
}

fn finish_selection(
    model: ResolvedModelChoice,
    unavailable: Option<String>,
) -> ResolvedModelSelection {
    let fallback = unavailable.map(|remembered| ModelFallback {
        remembered,
        selected: model.active_model().canonical.clone(),
    });
    ResolvedModelSelection { model, fallback }
}

pub fn build_status_report(
    store: &Store,
    config: &Config,
    overrides: &InvocationOverrides,
    project: Option<&crate::paths::Project>,
    includes: StatusIncludes,
    commands: Option<Vec<CommandMeta>>,
    skills: Option<Vec<SkillMeta>>,
) -> Result<StatusReport> {
    let resolved = resolve_invocation(store, config, overrides)?;
    let active_model = resolved.model.active_model();
    let model_config = config.model_config(&active_model.provider_id, &active_model.model_id);
    let context_window = model_config.and_then(|model| model.context_window);
    let id = resolved
        .attached_session
        .as_ref()
        .map(|session| session.id.as_str());
    let detailed = id.filter(|_| includes.session_details);
    let active = if includes.session_details {
        Some(StatusActiveTurn {
            busy: id
                .map(|id| store.is_session_busy(id))
                .transpose()?
                .unwrap_or(false),
        })
    } else {
        None
    };
    let compaction = detailed
        .map(|id| store.latest_summary_sequence(id))
        .transpose()?
        .map(|latest_summary_seq| CompactionStatus { latest_summary_seq });
    let clean = id
        .map(|id| store.is_session_clean(id))
        .transpose()?
        .unwrap_or(true);
    let mounts = id
        .map(|id| store.mounts(id))
        .transpose()?
        .unwrap_or_default();
    let model = status_model(config, &resolved.model);
    let context_usage = context_usage(
        store,
        config,
        active_model,
        resolved.attached_session.as_ref(),
    )?;

    Ok(StatusReport {
        model,
        output: config.output,
        session_id: id.map(str::to_owned),
        mounts,
        context_tokens: context_usage.map(|(tokens, _)| tokens),
        context_usage_source: context_usage.map(|(_, source)| source),
        project_root: project.map(|project| project.root.display().to_string()),
        context_window,
        compaction_soft_threshold_tokens: if config.compaction.enabled {
            context_window
                .map(|window| soft_compaction_threshold(window, config.compaction.soft_fraction))
        } else {
            None
        },
        supported_effort_levels: model_config
            .and_then(|model| model.supported_efforts.clone())
            .unwrap_or_default(),
        git: includes.git.then(|| project.map(git_status)).flatten(),
        session: detailed
            .map(|id| store.session_summary(id))
            .transpose()?
            .flatten(),
        last_provider_tier: detailed
            .map(|id| store.last_provider_tier(id))
            .transpose()?
            .flatten(),
        active,
        clean,
        compaction,
        available_models: includes.models.then(|| available_models(config)),
        commands,
        skills,
        ignored_current_session: resolved.ignored_current_session,
    })
}

fn status_model(config: &Config, choice: &ResolvedModelChoice) -> StatusModel {
    let model = choice.active_model();
    StatusModel {
        provider_id: model.provider_id.clone(),
        model_id: model.model_id.clone(),
        effort: model.effort.clone(),
        processing: model.processing.clone(),
        canonical: model.canonical.clone(),
        display: if choice.is_floating() {
            format!("({})/{}", model.provider_id, model.canonical)
        } else {
            model.canonical.clone()
        },
        replay_key: config.replay_key(&model.provider_id, &model.model_id),
    }
}

fn context_usage(
    store: &Store,
    config: &Config,
    model: &ResolvedModelRef,
    session: Option<&Session>,
) -> Result<Option<(u64, ContextUsageSource)>> {
    let Some(session) = session else {
        return Ok(None);
    };
    let provider = config.route(model)?;
    let api = crate::provider::classify_endpoint(&provider.endpoint)?;
    let estimate = store.context_tokens(&session.id, config, model, api)?;
    Ok(Some((
        estimate.tokens,
        if estimate.reported {
            ContextUsageSource::Reported
        } else {
            ContextUsageSource::Estimated
        },
    )))
}

fn git_status(project: &crate::paths::Project) -> GitStatus {
    let checkout_root = git_checkout_root(project);
    let (branch, dirty) = git_branch_and_dirty(checkout_root).unwrap_or((None, None));
    GitStatus {
        branch,
        dirty,
        git_dir: project
            .worktree
            .as_ref()
            .map(|info| info.git_dir.display().to_string()),
    }
}

fn git_checkout_root(project: &crate::paths::Project) -> &std::path::Path {
    project
        .worktree
        .as_ref()
        .map(|worktree| worktree.root.as_path())
        .unwrap_or(&project.root)
}

fn git_branch_and_dirty(project_root: &std::path::Path) -> Option<(Option<String>, Option<bool>)> {
    let output = Command::new("git")
        .arg("status")
        .arg("--porcelain=v2")
        .arg("-b")
        .current_dir(project_root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(parse_git_status_output(&output.stdout))
}

fn parse_git_status_output(output: &[u8]) -> (Option<String>, Option<bool>) {
    let mut branch = None;
    let mut dirty = false;

    for line in String::from_utf8_lossy(output).lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            if !head.is_empty() && head != "(detached)" && head != "(unknown)" {
                branch = Some(head.to_string());
            }
            continue;
        }
        if !line.is_empty() && !line.starts_with('#') {
            dirty = true;
        }
    }

    (branch, Some(dirty))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, OrderedMap};

    fn test_config() -> Config {
        let chat = serde_json::json!({
            "endpoint": "http://localhost/chat/completions",
            "models": {"default-model": {}, "other-model": {}}
        });
        crate::config::config_from_value(serde_json::json!({"providers": {
            "alpha": chat,
            "beta": {
                "endpoint": "http://localhost/responses",
                "models": {"default-model": {"context_window": 200}, "other-model": {}}
            },
            "gamma": chat
        }}))
        .unwrap()
    }

    fn finish_attempt(
        store: &Store,
        session_id: &str,
        model: &str,
        provider: Option<&str>,
        outcome: &str,
    ) {
        store
            .append_test_agent_exchange(session_id, model, provider, outcome, 1)
            .unwrap();
    }

    #[test]
    fn new_scope_uses_first_configured_model_unless_overridden() {
        let store = Store::open_memory().unwrap();
        let config = test_config();

        let resolved =
            resolve_invocation(&store, &config, &InvocationOverrides::default()).unwrap();

        assert_eq!(
            resolved.model.active_model().canonical,
            "alpha/default-model"
        );

        let resolved = resolve_invocation(
            &store,
            &config,
            &InvocationOverrides {
                session: None,
                continue_current: false,
                model: Some("alpha/default-model:low".into()),
            },
        )
        .unwrap();

        assert_eq!(
            resolved.model.active_model().canonical,
            "alpha/default-model:low"
        );
        assert!(
            resolve_invocation(
                &store,
                &config,
                &InvocationOverrides {
                    model: Some("alpha/removed-model".into()),
                    ..Default::default()
                },
            )
            .is_err()
        );
    }

    #[test]
    fn pending_submission_keeps_its_selection_before_provider_contact() {
        let config = test_config();
        let without_beta = crate::config::config_from_value(serde_json::json!({"providers":{
            "alpha":{"endpoint":"http://localhost/responses", "models":{"other-model":{}}}
        }}))
        .unwrap();
        let store = Store::open_memory().unwrap();
        let id = store.create_session_seeded("system").unwrap().id;
        finish_attempt(&store, &id, "alpha/default-model", None, "completed");
        let selected = "beta/other-model:high@fast";
        store
            .queue_prompt(
                &id,
                "/tmp",
                None,
                &"work".into(),
                selected,
                crate::bash::TrapLevel::All,
            )
            .unwrap();
        let selection = InvocationOverrides {
            session: Some(id.clone()),
            ..Default::default()
        };
        for materialized in [false, true] {
            if materialized {
                store.materialize_queued_prompt(&id).unwrap();
            }
            let report = build_status_report(
                &store,
                &config,
                &selection,
                None,
                StatusIncludes::default(),
                None,
                None,
            )
            .unwrap();
            assert!(!report.clean);
            assert_eq!(report.model.canonical, selected);
            let session = store.get_session(&id).unwrap().unwrap();
            assert!(resolve_session_model(&store, &without_beta, &session).is_err());
            let retry = resolve_session_model_selection(
                &store,
                &without_beta,
                &session,
                Some("alpha/other-model"),
            )
            .unwrap();
            assert_eq!(retry.model.active_model().canonical, "alpha/other-model");
        }
    }

    #[test]
    fn processing_selection_is_remembered_but_not_a_separate_floating_position() {
        let store = Store::open_memory().unwrap();
        let session = store.create_session_seeded("system").unwrap();
        finish_attempt(
            &store,
            &session.id,
            "default-model:high@fast",
            Some("beta"),
            "completed",
        );
        store.select_session(&session.id).unwrap();
        let session = store.get_session(&session.id).unwrap().unwrap();
        let config = test_config();
        for (selected, provider) in [
            (
                resolve_invocation(&store, &config, &InvocationOverrides::default())
                    .unwrap()
                    .model,
                "alpha",
            ),
            (
                resolve_session_model_selection(&store, &config, &session, None)
                    .unwrap()
                    .model,
                "beta",
            ),
        ] {
            assert_eq!(selected.active_model().provider_id, provider);
            assert_eq!(selected.active_model().canonical, "default-model:high@fast");
        }
        let changed = resolve_session_model_selection(
            &store,
            &config,
            &session,
            Some("default-model:high@standard"),
        )
        .unwrap();
        assert_eq!(changed.model.active_model().provider_id, "beta");
        assert_eq!(
            changed.model.active_model().canonical,
            "default-model:high@standard"
        );
        let cleared =
            resolve_session_model_selection(&store, &config, &session, Some("default-model:high"))
                .unwrap();
        assert_eq!(cleared.model.active_model().provider_id, "beta");
        assert_eq!(cleared.model.active_model().canonical, "default-model:high");
        let report = build_status_report(
            &store,
            &config,
            &InvocationOverrides {
                session: Some(session.id),
                ..Default::default()
            },
            None,
            StatusIncludes {
                session_details: true,
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        assert_eq!(report.model.processing.as_deref(), Some("fast"));
        assert!(report.last_provider_tier.unwrap().actual.is_none());
    }

    #[test]
    fn unsupported_current_session_is_ignored_only_for_implicit_new_session() {
        let store = Store::open_memory().unwrap();
        let config = test_config();
        let session = store.create_session_seeded("system").unwrap();
        store.select_session(&session.id).unwrap();
        store.set_session_version_for_test(&session.id, 1);

        let resolved =
            resolve_invocation(&store, &config, &InvocationOverrides::default()).unwrap();
        assert!(resolved.attached_session.is_none());
        let ignored = resolved.ignored_current_session.unwrap();
        assert_eq!(ignored.session_id.as_deref(), Some(session.id.as_str()));
        assert_eq!(ignored.found, 1);

        let continued = resolve_invocation(
            &store,
            &config,
            &InvocationOverrides {
                continue_current: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(continued.attached_session.is_none());
        assert!(continued.ignored_current_session.is_some());

        let explicit = InvocationOverrides {
            session: Some(session.id),
            ..Default::default()
        };
        assert!(
            resolve_invocation(&store, &config, &explicit)
                .unwrap_err()
                .downcast_ref::<UnsupportedSessionVersion>()
                .is_some()
        );
    }

    #[test]
    fn removed_scope_model_falls_back_for_status() {
        let store = Store::open_memory().unwrap();
        let session = store.create_session_seeded("system").unwrap();
        finish_attempt(
            &store,
            &session.id,
            "removed-model:high",
            Some("removed"),
            "completed",
        );
        store.select_session(&session.id).unwrap();

        let resolved =
            resolve_invocation(&store, &test_config(), &InvocationOverrides::default()).unwrap();
        let report = build_status_report(
            &store,
            &test_config(),
            &InvocationOverrides::default(),
            None,
            StatusIncludes::default(),
            None,
            None,
        )
        .unwrap();

        assert_eq!(
            resolved.model.active_model().canonical,
            "alpha/default-model"
        );
        assert_eq!(
            resolved.model_fallback,
            Some(ModelFallback {
                remembered: "removed-model:high".into(),
                selected: "alpha/default-model".into(),
            })
        );
        assert_eq!(report.model.canonical, "alpha/default-model");
    }

    #[test]
    fn removed_attached_and_retry_models_continue_resolution_precedence() {
        let store = Store::open_memory().unwrap();
        let attached = store.create_session_seeded("system").unwrap();
        finish_attempt(
            &store,
            &attached.id,
            "removed/removed-model",
            None,
            "completed",
        );
        let current = store.create_session_seeded("system").unwrap();
        finish_attempt(
            &store,
            &current.id,
            "alpha/other-model:high",
            None,
            "completed",
        );
        store.select_session(&current.id).unwrap();
        let attached = store.get_session(&attached.id).unwrap().unwrap();

        let resolved = resolve_invocation(
            &store,
            &test_config(),
            &InvocationOverrides {
                session: Some(attached.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let retry =
            resolve_session_model_selection(&store, &test_config(), &attached, None).unwrap();

        assert_eq!(
            resolved.model.active_model().canonical,
            "alpha/other-model:high"
        );
        assert_eq!(
            resolved.model_fallback.as_ref().unwrap().remembered,
            "removed/removed-model"
        );
        assert_eq!(
            retry.model.active_model().canonical,
            "alpha/other-model:high"
        );
        assert_eq!(
            retry.fallback,
            Some(ModelFallback {
                remembered: "removed/removed-model".into(),
                selected: "alpha/other-model:high".into(),
            })
        );
    }

    #[test]
    fn session_attempts_do_not_leak_models_across_sessions() {
        let store = Store::open_memory().unwrap();
        let completed = store.create_session_seeded("system").unwrap();
        finish_attempt(
            &store,
            &completed.id,
            "alpha/default-model:high",
            None,
            "completed",
        );
        let empty = store.create_session_seeded("system").unwrap();
        let newer = store.create_session_seeded("system").unwrap();
        finish_attempt(
            &store,
            &newer.id,
            "alpha/default-model:low",
            None,
            "completed",
        );

        let attached = resolve_invocation(
            &store,
            &test_config(),
            &InvocationOverrides {
                session: Some(completed.id),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            attached.model.active_model().canonical,
            "alpha/default-model:high"
        );

        let empty = resolve_invocation(
            &store,
            &test_config(),
            &InvocationOverrides {
                session: Some(empty.id),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(empty.model.active_model().canonical, "alpha/default-model");
    }

    #[test]
    fn floating_provider_position_is_session_local_and_effort_independent() {
        let store = Store::open_memory().unwrap();
        let session = store.create_session_seeded("system").unwrap();
        finish_attempt(
            &store,
            &session.id,
            "default-model:low",
            Some("beta"),
            "completed",
        );
        let session = store.get_session(&session.id).unwrap().unwrap();

        let attached = resolve_session_model(&store, &test_config(), &session).unwrap();
        assert_eq!(attached.active_model().provider_id, "beta");
        assert_eq!(attached.active_model().canonical, "default-model:low");

        let changed_effort = resolve_invocation(
            &store,
            &test_config(),
            &InvocationOverrides {
                session: Some(session.id.clone()),
                model: Some("default-model:high".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(changed_effort.model.active_model().provider_id, "beta");
        assert_eq!(
            changed_effort.model.active_model().canonical,
            "default-model:high"
        );

        let new_session = store.create_session_seeded("system").unwrap();
        store.select_session(&session.id).unwrap();
        let inherited = resolve_invocation(
            &store,
            &test_config(),
            &InvocationOverrides {
                session: Some(new_session.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(inherited.model.active_model().provider_id, "alpha");
        assert_eq!(
            inherited.model.active_model().canonical,
            "default-model:low"
        );
        assert_eq!(inherited.attached_session.unwrap().id, new_session.id);

        assert!(
            resolve_invocation(
                &store,
                &test_config(),
                &InvocationOverrides {
                    model: Some("(beta)/default-model:high".into()),
                    ..Default::default()
                }
            )
            .is_err()
        );
    }

    #[test]
    fn exhausted_floating_choice_sticks_to_last_provider_and_remains_retryable() {
        let store = Store::open_memory().unwrap();
        let session = store.create_session_seeded("system").unwrap();
        finish_attempt(
            &store,
            &session.id,
            "default-model:max",
            Some("alpha"),
            "error",
        );
        finish_attempt(
            &store,
            &session.id,
            "default-model:max",
            Some("beta"),
            "error",
        );
        let session = store.get_session(&session.id).unwrap().unwrap();

        let report = build_status_report(
            &store,
            &test_config(),
            &InvocationOverrides {
                session: Some(session.id.clone()),
                model: Some("default-model:max".into()),
                ..Default::default()
            },
            None,
            StatusIncludes::default(),
            None,
            None,
        )
        .unwrap();
        let retry = resolve_session_model(&store, &test_config(), &session).unwrap();

        assert_eq!(report.model.provider_id, "beta");
        assert_eq!(report.model.canonical, "default-model:max");
        assert_eq!(report.model.display, "(beta)/default-model:max");
        assert!(!report.clean);
        assert_eq!(retry.active_model().provider_id, "beta");
        assert_eq!(retry.active_model().canonical, "default-model:max");
    }

    #[test]
    fn floating_cursor_is_model_specific() {
        let store = Store::open_memory().unwrap();
        let config = test_config();
        let session = store.create_session_seeded("system").unwrap();
        finish_attempt(
            &store,
            &session.id,
            "default-model:low",
            Some("beta"),
            "completed",
        );
        finish_attempt(
            &store,
            &session.id,
            "other-model",
            Some("alpha"),
            "completed",
        );
        finish_attempt(
            &store,
            &session.id,
            "alpha/default-model:high",
            None,
            "completed",
        );

        let session = store.get_session(&session.id).unwrap().unwrap();
        let resumed =
            resolve_session_model_selection(&store, &config, &session, Some("default-model:high"))
                .unwrap();
        assert_eq!(resumed.model.active_model().provider_id, "beta");
        assert_eq!(resumed.model.active_model().canonical, "default-model:high");
    }

    #[test]
    fn missing_floating_provider_is_skipped_before_defaulting_or_erroring() {
        let store = Store::open_memory().unwrap();
        let session = store.create_session_seeded("system").unwrap();
        finish_attempt(
            &store,
            &session.id,
            "default-model:low",
            Some("gamma"),
            "completed",
        );
        finish_attempt(
            &store,
            &session.id,
            "default-model:low",
            Some("beta"),
            "completed",
        );
        let session = store.get_session(&session.id).unwrap().unwrap();

        let mut config = test_config();
        config
            .providers
            .iter_mut()
            .find(|(id, _)| id.as_str() == "beta")
            .unwrap()
            .1
            .models = OrderedMap::default();
        let resumed = resolve_session_model(&store, &config, &session).unwrap();
        assert_eq!(resumed.active_model().provider_id, "gamma");
        assert_eq!(resumed.active_model().canonical, "default-model:low");

        for (_, provider) in config.providers.iter_mut() {
            provider.models = OrderedMap::default();
        }
        assert!(resolve_session_model(&store, &config, &session).is_err());
    }

    #[test]
    fn status_report_only_builds_requested_session_details() {
        let store = Store::open_memory().unwrap();
        let session = store.create_session_seeded("system").unwrap();
        let mounts = Mounts::from([(
            "deck".into(),
            crate::mount::Mount {
                program: "/usr/bin/connector-exec".into(),
                args: vec!["steamdeck".into()],
                cwd: "/work".into(),
            },
        )]);
        store.register_mounts(&session.id, &mounts).unwrap();
        let overrides = InvocationOverrides {
            session: Some(session.id.clone()),
            continue_current: false,
            model: None,
        };

        let config = test_config();
        let report = |session_details| {
            build_status_report(
                &store,
                &config,
                &overrides,
                None,
                StatusIncludes {
                    session_details,
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap()
        };
        let lean = report(false);
        let lean_json = serde_json::to_value(&lean).unwrap();
        assert!(lean_json.get("session").is_none());
        assert!(lean_json.get("active").is_none());
        assert!(lean_json.get("compaction").is_none());
        assert_eq!(lean.mounts, mounts);
        assert_eq!(
            lean_json["mounts"]["deck"]["program"],
            "/usr/bin/connector-exec"
        );

        let detailed = report(true);
        assert!(detailed.session.is_some());
        assert!(detailed.active.is_some());
        assert!(detailed.compaction.is_some());
    }

    #[test]
    fn parses_git_status_output() {
        for (input, expected_branch, expected_dirty) in [
            (
                b"# branch.oid abc123\n# branch.head master\n".as_slice(),
                Some("master"),
                Some(false),
            ),
            (
                b"# branch.oid abc123\n# branch.head (detached)\n1 M. N... 100644 100644 100644 abc def file.txt\n".as_slice(),
                None,
                Some(true),
            ),
        ] {
            let (branch, dirty) = parse_git_status_output(input);
            assert_eq!(branch.as_deref(), expected_branch);
            assert_eq!(dirty, expected_dirty);
        }
    }
}
