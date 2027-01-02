use super::*;

pub(super) fn catalog_features(entry: Option<CatalogModel>) -> Update {
    let images = entry.as_ref().is_none_or(|entry| {
        entry.capabilities.vision || entry.capabilities.modalities.iter().any(|m| m == "image")
    });
    let service_tiers = entry
        .and_then(|entry| entry.metadata?.service_tier)
        .is_some_and(|tier| {
            tier.supported
                && ["priority", "default"]
                    .iter()
                    .all(|value| tier.options.iter().any(|option| option == value))
        });
    Update::ModelFeatures {
        images,
        service_tiers,
    }
}

const SHORTLIST_BATCH_LIMIT: usize = 8;
const CATALOG_CYCLE_PAGE_LIMIT: u32 = 128;

#[derive(Clone)]
pub(super) struct CycleCandidate {
    provider_id: String,
    provider_name: String,
    model_id: String,
    effort: Option<String>,
    images: bool,
    service_tiers: bool,
}

impl CycleCandidate {
    fn features(&self) -> Update {
        Update::ModelFeatures {
            images: self.images,
            service_tiers: self.service_tiers,
        }
    }
}

struct CycleState {
    session_id: String,
    branch_id: String,
    directions: Vec<ModelCycleDirection>,
    after_adopt: Vec<ModelCycleDirection>,
    candidates: Vec<CycleCandidate>,
    deferred_submits: std::collections::VecDeque<Command>,
}

pub(super) struct ModelCycle {
    state: CycleState,
    stage: CycleStage,
}

enum CycleStage {
    ReadLineConfig {
        request_id: u64,
        shortlist: Vec<ModelId>,
    },
    QueryShortlist {
        in_flight: Vec<(u64, usize)>,
        shortlist: Vec<ModelId>,
        resolved: Vec<Option<CycleCandidate>>,
        next_index: usize,
    },
    QueryCatalog {
        request_id: u64,
        seen: std::collections::HashSet<(String, String)>,
    },
    Adopt {
        request_id: u64,
        target: CycleCandidate,
    },
}

pub(super) struct Login {
    pub(super) tag: u64,
    pub(super) migrate_legacy: bool,
    pub(super) provider_id: String,
    pub(super) namespace: String,
    pub(super) attempt_id: String,
    pub(super) poll_at: Option<tokio::time::Instant>,
    pub(super) listener: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Login {
    fn drop(&mut self) {
        if let Some(listener) = self.listener.take() {
            listener.abort();
        }
    }
}

pub(super) struct McpAttempt {
    pub(super) server_id: String,
    pub(super) attempt_id: String,
    pub(super) deadline: tokio::time::Instant,
    pub(super) listener: Option<tokio::task::JoinHandle<()>>,
}

pub(super) struct McpCallback {
    pub(super) attempt_id: String,
    pub(super) callback: crate::Result<(String, tokio::net::TcpStream)>,
}

impl Worker {
    pub(super) async fn providers(&mut self) -> Result<Vec<ProviderEntry>, String> {
        let current = self.model.as_ref().map(|model| model.provider_id.clone());
        let entries = self
            .provider_summaries()
            .await
            .map_err(|error| error.to_string())?;
        entries
            .into_iter()
            .filter_map(|entry| {
                let plan_account = entry.account.as_ref().is_some_and(|account| {
                    matches!(
                        account.namespace.as_str(),
                        crate::commands::login::CHATGPT_NAMESPACE
                            | crate::commands::login::GOOGLE_NAMESPACE
                    )
                });
                let ready = entry
                    .account
                    .as_ref()
                    .and_then(|account| account.state.as_ref())
                    .is_some_and(|state| state.account.is_some());
                let account = entry.account.map(|account| AccountDescriptor {
                    namespace: account.namespace,
                    login_methods: account.login_methods,
                });
                let result = match entry.connection {
                    Some(connection) => {
                        let Some(enabled) = entry.enabled else {
                            return Some(Err("Static Provider enable flag is missing".into()));
                        };
                        if entry.version.is_none() {
                            return Some(Err("Static Provider record version is missing".into()));
                        }
                        let status = if !enabled {
                            "disabled"
                        } else if connection.credential_configured
                            || connection.auth["type"] == "anonymous"
                        {
                            "connected"
                        } else {
                            "disconnected"
                        };
                        (
                            status,
                            enabled,
                            connection.driver_kind,
                            Some(connection.base_url).filter(|url| !url.is_empty()),
                            connection.credential_configured.then(|| "••••••••".into()),
                            connection.glued_prefix,
                        )
                    }
                    None if plan_account => (
                        if ready { "connected" } else { "disconnected" },
                        true,
                        entry.provider_id.clone(),
                        None,
                        None,
                        None,
                    ),
                    None => return None,
                };
                let (status, enabled, driver, base_url, api_key_preview, glued_prefix) = result;
                Some(Ok(ProviderEntry {
                    is_current: current.as_deref() == Some(entry.provider_id.as_str()),
                    status: status.into(),
                    enabled,
                    custom: entry.source == "custom",
                    base_url,
                    api_key_preview,
                    glued_prefix,
                    id: entry.provider_id,
                    version: entry.version,
                    name: entry.display_name,
                    driver,
                    account,
                }))
            })
            .collect()
    }

    pub(super) async fn provider_summaries(&mut self) -> crate::Result<Vec<ManagementInfo>> {
        if !self.client.supports(&PROVIDER_METHODS) {
            return Err("This daemon cannot manage providers".into());
        }
        let mut providers = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let mut params = json!({});
            if let Some(id) = after {
                params["after"] = json!(id);
            }
            let page: ProviderManagementPage = self
                .client
                .typed("provider.management.list", params)
                .await?;
            for error in page.errors {
                self.send(Update::Notice(format!(
                    "{}: {}",
                    error.provider_id, error.message
                )));
            }
            providers.extend(page.providers);
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        for entry in &providers {
            self.remember_provider_name(&entry.provider_id, &entry.display_name);
        }
        Ok(providers)
    }

    pub(super) async fn create_provider(
        &mut self,
        provider_id: String,
        name: String,
        base_url: String,
        api_key: String,
    ) -> Result<String, String> {
        #[derive(Deserialize)]
        struct Probed {
            models: Vec<serde_json::Value>,
        }
        let result: crate::Result<String> = async {
            if let Some(existing) = self
                .provider_summaries()
                .await?
                .into_iter()
                .find(|provider| provider.provider_id == provider_id)
            {
                return Err(format!(
                    "Provider {} already exists; review the retained draft and press Apply again",
                    existing.display_name
                )
                .into());
            }
            let connection = json!({
                "driverKind": "openai-compatible",
                "auth": {"type": "bearer"},
                "baseUrl": base_url,
                "credential": {"action": "set", "value": api_key},
            });
            let probed: Probed = self
                .client
                .typed(
                    "provider.probe",
                    json!({"providerId": provider_id, "connection": connection}),
                )
                .await?;
            self.client
                .rpc(
                    "provider.create",
                    json!({
                        "providerId": provider_id,
                        "displayName": name,
                        "connection": connection,
                        "models": probed.models,
                        "enabled": true,
                    }),
                )
                .await?;
            self.remember_provider_name(&provider_id, &name);
            Ok(format!("Added {name}"))
        }
        .await;
        result.map_err(|error| error.to_string())
    }

    pub(super) async fn provider_action(
        &mut self,
        action: ProviderAction,
    ) -> Result<String, String> {
        if let ProviderAction::Create {
            provider_id,
            name,
            base_url,
            api_key,
        } = action
        {
            return self
                .create_provider(provider_id, name, base_url, api_key)
                .await;
        }
        let (provider_id, expected_version, patch, probe, notice) = match action {
            ProviderAction::Configure {
                provider_id,
                expected_version,
                api_key,
                base_url,
                enabled,
                glued_prefix,
            } => {
                let probe = api_key.is_some() || base_url.is_some();
                let mut patch = json!({});
                if let Some(key) = api_key {
                    patch["credential"] = json!({"action":"set","value":key});
                }
                if let Some(url) = base_url {
                    patch["baseUrl"] = json!(url);
                }
                if let Some(enabled) = enabled {
                    patch["enabled"] = json!(enabled);
                }
                if let Some(prefix) = glued_prefix {
                    patch["gluedPrefix"] = match prefix {
                        Some(prefix) => json!(prefix),
                        None => json!(null),
                    };
                }
                let notice = if probe {
                    "Connected"
                } else if enabled == Some(false) {
                    "Disabled"
                } else {
                    "Enabled"
                };
                (provider_id, expected_version, patch, probe, notice)
            }
            ProviderAction::Disconnect {
                provider_id,
                expected_version,
            } => (
                provider_id,
                expected_version,
                json!({"credential":{"action":"clear"},"enabled":false}),
                false,
                "Disconnected",
            ),
            ProviderAction::Create { .. } => unreachable!("handled above"),
        };
        let result: crate::Result<String> = async {
            let mut listing_unsupported = false;
            if probe && let Err(error) = self.client.rpc("provider.probe", json!({"providerId":provider_id,"connection":patch})).await {
                if client::app_error(&error) != Some("provider_unsupported") {
                    return Err(error);
                }
                listing_unsupported = true;
            }
            let updated: ManagementUpdateSummary = self.client.typed("provider.update", json!({"providerId":provider_id,"expectedVersion":expected_version,"patch":patch,"reply":"summary"})).await?;
            self.remember_provider_name(&updated.info.provider_id, &updated.info.display_name);
            let mut message = format!("{notice} {}", updated.info.display_name);
            match updated.models_listed {
                Some(ModelsListed::Listed) => message.push_str("; listed its models"),
                Some(ModelsListed::Unsupported) => listing_unsupported = true,
                Some(ModelsListed::Bundled | ModelsListed::Disabled) | None => {}
            }
            if listing_unsupported {
                message.push_str("; saved without testing the key because model listing is unsupported");
            }
            Ok(message)
        }.await;
        result.map_err(|error| error.to_string())
    }

    pub(super) async fn send_models(
        &mut self,
        query: String,
        after: Option<dim_agent_types::ModelId>,
        batches: usize,
    ) {
        let result = async {
            let mut pages = Vec::new();
            let mut cursor = after.clone();
            for _ in 0..batches {
                let page = self.models(query.clone(), cursor).await?;
                cursor = page.next.clone();
                pages.push(page);
                if cursor.is_none() {
                    break;
                }
            }
            Ok::<_, crate::Error>(pages)
        }
        .await
        .map_err(|error| error.to_string());
        self.send(Update::Models {
            query,
            after,
            result,
        });
    }

    pub(super) async fn models(
        &mut self,
        query: String,
        after: Option<dim_agent_types::ModelId>,
    ) -> crate::Result<ModelList> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Row {
            provider_id: String,
            provider_name: String,
            model: crate::wire::CatalogModel,
            version: u32,
            disabled: bool,
            preferences: serde_json::Value,
        }
        #[derive(Deserialize)]
        struct Page {
            models: Vec<Row>,
            next: Option<dim_agent_types::ModelId>,
            empty: Vec<EmptyProvider>,
        }
        let page: Page = self
            .client
            .typed(
                "provider.models.query",
                json!({"query":query,"after":after}),
            )
            .await?;
        for row in &page.models {
            self.remember_provider_name(&row.provider_id, &row.provider_name);
        }
        for entry in &page.empty {
            self.remember_provider_name(&entry.provider_id, &entry.provider_name);
        }
        let mut empty = page.empty;
        let mut limits = std::collections::BTreeMap::<String, NeedsLimitsProvider>::new();
        let mut unavailable = std::collections::BTreeMap::<String, (String, usize, usize)>::new();
        let models = page
            .models
            .into_iter()
            .filter_map(|row| {
                if row.disabled || row.model.unavailable_reason.is_some() {
                    if crate::limits_undeclared(
                        &row.model.missing_limits,
                        row.model.unavailable_reason.as_deref(),
                        row.disabled,
                    ) {
                        let candidates =
                            match model_outcome(row.model.metadata.as_ref(), &row.provider_id) {
                                ModelOutcome::Ambiguous { candidates } => candidates,
                                _ => Vec::new(),
                            };
                        let provider =
                            limits
                                .entry(row.provider_id.clone())
                                .or_insert(NeedsLimitsProvider {
                                    provider_id: row.provider_id,
                                    provider_name: row.provider_name,
                                    count: 0,
                                    candidates: Vec::new(),
                                });
                        provider.count += 1;
                        for candidate in candidates {
                            if !provider.candidates.contains(&candidate) {
                                provider.candidates.push(candidate);
                            }
                        }
                    } else {
                        let counts = unavailable.entry(row.provider_id.clone()).or_insert((
                            row.provider_name.clone(),
                            0,
                            0,
                        ));
                        if row.model.unavailable_reason.is_some() {
                            counts.1 += 1;
                        } else {
                            counts.2 += 1;
                        }
                    }
                    return None;
                }
                let model = row.model;
                let (efforts, default_effort) = effort_choices(
                    &model.capabilities,
                    model.metadata.as_ref().and_then(|m| m.reasoning.as_ref()),
                );
                let saved_effort = row
                    .preferences
                    .get("reasoningEffort")
                    .and_then(Value::as_str)
                    .filter(|effort| efforts.iter().any(|option| option == *effort))
                    .map(str::to_owned);
                let outcome = model_outcome(model.metadata.as_ref(), &row.provider_id);
                Some(ModelItem {
                    provider_id: row.provider_id,
                    provider_name: row.provider_name,
                    provider_version: row.version,
                    model_id: model.id,
                    display_name: model.name,
                    zdr: model.zdr,
                    efforts,
                    default_effort,
                    saved_effort,
                    outcome,
                })
            })
            .collect();
        for (provider_id, (provider_name, unavailable, disabled)) in unavailable {
            if unavailable + disabled == 0 {
                continue;
            }
            let reason = match (unavailable, disabled) {
                (0, count) => EmptyReason::Disabled { count },
                (count, 0) => EmptyReason::Unavailable { count },
                _ => EmptyReason::Mixed {
                    unavailable,
                    disabled,
                },
            };
            empty.push(EmptyProvider {
                provider_id,
                provider_name,
                reason,
            });
        }
        Ok(ModelList {
            query,
            models,
            next: page.next,
            manage: self.client.supports(&["provider.management"]),
            current: self
                .model
                .as_ref()
                .map(|m| (m.provider_id.clone(), m.model_id.clone())),
            empty,
            limits: limits.into_values().collect(),
        })
    }

    pub(super) async fn write_prompt(
        &mut self,
        field: PromptField,
        value: Option<&str>,
        revision: &str,
    ) -> Result<PromptSetting, String> {
        if !self.client.supports(&["settings.read", "settings.update"]) {
            return Err("This daemon does not provide prompt overrides".into());
        }
        let snapshot: PromptSetting = self
            .client
            .typed(
                "settings.read",
                json!({"source": "prompts", "scope": "user"}),
            )
            .await
            .map_err(|error| error.to_string())?;
        let mut document = snapshot.document.as_object().cloned().unwrap_or_default();
        match value {
            Some(text) => {
                document.insert(
                    field.key().into(),
                    serde_json::Value::String(text.to_owned()),
                );
            }
            None => {
                document.remove(field.key());
            }
        }
        self.client
            .typed(
                "settings.update",
                json!({
                    "source": "prompts",
                    "scope": "user",
                    "expectedRevision": revision,
                    "document": document,
                }),
            )
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) async fn read_model_policy(&mut self, saved: bool) {
        #[derive(Deserialize)]
        struct Read {
            revision: String,
            policy: SubagentModelPolicy,
        }
        if !self.client.supports(&MODEL_POLICY_METHODS) {
            return;
        }
        let update = match self
            .client
            .typed::<Read>("collaboration.model_policy", json!({}))
            .await
        {
            Ok(read) => ModelPolicyUpdate::Read {
                revision: read.revision,
                policy: read.policy,
                saved,
            },
            Err(error) => ModelPolicyUpdate::Failed(error.to_string()),
        };
        self.send(Update::ModelPolicy(update));
    }

    pub(super) async fn save_reasoning_effort(
        &mut self,
        provider_id: &str,
        model_id: &str,
        effort: &str,
    ) -> crate::Result<()> {
        if !self.client.offers("provider.management") {
            return Ok(());
        }
        let snapshot: ProviderManagement = self
            .client
            .typed(
                "provider.management",
                json!({"providerId": provider_id, "modelId": model_id}),
            )
            .await?;
        let provider = snapshot
            .providers
            .into_iter()
            .next()
            .ok_or("Provider management entry is missing")?;
        let saved = provider
            .preferences
            .get(model_id)
            .and_then(|value| value.get("reasoningEffort"))
            .and_then(|value| value.as_str());
        if saved == Some(effort) {
            return Ok(());
        }
        let version = provider
            .info
            .version
            .ok_or("Provider catalog must be refreshed before editing preferences")?;
        self.client
            .rpc(
                "provider.preferences.update",
                json!({
                    "providerId": provider_id,
                    "modelId": model_id,
                    "expectedVersion": version,
                    "patch": {"reasoningEffort": {"action": "set", "value": effort}}
                }),
            )
            .await?;
        Ok(())
    }

    pub(super) async fn configure_home(&mut self, text: &str) {
        let command = text.split_whitespace().next().unwrap_or_default();
        let bare_effort = matches!(text, "/effort" | "/reasoning");
        if command == "/agent" {
            match configure::run(&mut self.client, "", ROOT_BRANCH_ID, None, text).await {
                Ok(report) => self.report(report.lines.join("\n"), false),
                Err(error) => self.report(error.to_string(), true),
            }
            return;
        }
        let shown = self.model.clone().or_else(|| self.preview.clone());
        let Some(shown) = shown else {
            if bare_effort {
                self.send(Update::EffortChoices(Err(configure::NO_MODEL.into())));
            } else {
                self.report(configure::NO_MODEL.to_owned(), true);
            }
            return;
        };
        let result = configure::preference(&mut self.client, &shown, text).await;
        if bare_effort {
            self.send(Update::EffortChoices(
                result
                    .map(|preference| match preference {
                        configure::Preference::List {
                            effort: Some(effort),
                            ..
                        } => effort,
                        configure::Preference::List { effort: None, .. }
                        | configure::Preference::Apply { .. } => {
                            unreachable!("bare /effort lists choices")
                        }
                    })
                    .map_err(|error| error.to_string()),
            ));
            return;
        }
        let preferences = match result {
            Ok(configure::Preference::List { line, .. }) => return self.report(line, false),
            Ok(configure::Preference::Apply { preferences, value }) => {
                if self.model_session.is_some()
                    && self.client.offers("session.create.modelFromSession")
                {
                    self.report(
                        "The next Session inherits its model; run the command there.".into(),
                        true,
                    );
                    return;
                }
                self.report(
                    format!(
                        "{} for the first Session: {value}",
                        if command == "/fast" {
                            "Service tier"
                        } else {
                            "Reasoning effort"
                        }
                    ),
                    false,
                );
                preferences
            }
            Err(error) => return self.report(error.to_string(), true),
        };
        let held = self
            .pending
            .as_ref()
            .filter(|(pending, _)| {
                pending.provider_id == shown.provider_id && pending.model_id == shown.model_id
            })
            .map(|(_, held)| held);
        let saved = shown.model_preferences.as_ref();
        let preferences = ModelPreferences {
            reasoning_effort: preferences.reasoning_effort.or_else(|| {
                held.and_then(|held| held.reasoning_effort.clone())
                    .or_else(|| saved.and_then(|saved| saved.reasoning_effort.clone()))
            }),
            service_tier: preferences.service_tier.or_else(|| {
                held.and_then(|held| held.service_tier.clone())
                    .or_else(|| saved.and_then(|saved| saved.service_tier.clone()))
            }),
        };
        self.pending = Some((
            ModelId {
                provider_id: shown.provider_id.clone(),
                model_id: shown.model_id.clone(),
            },
            preferences.clone(),
        ));
        let configuration = Configuration {
            model_preferences: Some(preferences),
            auto_compact_window: None,
            auto_compact_window_explicit: false,
            ..shown
        };
        self.preview = Some(configuration.clone());
        if self.model.is_some() {
            self.model = Some(configuration.clone());
        }
        self.send_ready(configuration);
        self.poll_provider_name().await;
    }

    fn branch_configuration(&self, branch_id: &str) -> Option<&Configuration> {
        if self.session_id.is_empty() {
            return self.model.as_ref().or(self.preview.as_ref());
        }
        if branch_id == self.default_branch {
            self.model.as_ref().or_else(|| {
                self.line_configurations
                    .get(branch_id)
                    .map(|known| &known.configuration)
            })
        } else {
            self.line_configurations
                .get(branch_id)
                .map(|known| &known.configuration)
        }
    }

    fn provider_name_for(&self, provider_id: &str) -> Option<String> {
        self.provider_names
            .get(provider_id)
            .and_then(|name| name.clone())
    }

    fn apply_adopted_configuration(
        &mut self,
        branch_id: &str,
        configuration: Configuration,
        features: Option<Update>,
    ) {
        if self.session_id.is_empty() {
            self.model_session = None;
            self.pending = None;
            self.model = Some(configuration.clone());
            self.preview = Some(configuration.clone());
            self.send_ready(configuration);
            if let Some(features) = features {
                self.send(features);
            }
            return;
        }
        let sequence = self
            .line_configurations
            .get(branch_id)
            .map_or(0, |known| known.sequence);
        self.line_configurations.insert(
            branch_id.to_owned(),
            LineConfiguration {
                sequence,
                configuration: configuration.clone(),
            },
        );
        if branch_id == self.default_branch {
            self.model = Some(configuration.clone());
            self.send_ready(configuration);
            if let Some(features) = features {
                self.send(features);
            }
            self.context_stale = true;
        }
    }

    pub(super) async fn adopt_model(
        &mut self,
        branch_id: String,
        provider_id: String,
        model_id: String,
        effort_hint: Option<String>,
    ) -> crate::Result<ModelId> {
        #[derive(Deserialize)]
        struct Updated {
            model: ModelId,
        }
        if self.session_id.is_empty() {
            let model = ModelId {
                provider_id,
                model_id,
            };
            let features = self.model_features(&model).await;
            let configuration = build_adopted_configuration(None, &model, effort_hint);
            self.apply_adopted_configuration(&branch_id, configuration, Some(features));
            self.poll_provider_name().await;
            return Ok(model);
        }
        let target = (provider_id.clone(), model_id.clone());
        let params = json!({"sessionId":self.session_id,"branchId":branch_id,"providerId":provider_id,"modelId":model_id});
        let updated: Updated = match self.client.typed("session.model.update", params).await {
            Ok(updated) => updated,
            Err(error) => {
                return Err(crate::model_adoption_error(
                    &mut self.client,
                    Some((target.0.as_str(), target.1.as_str())),
                    error,
                )
                .await);
            }
        };
        let features = if branch_id == self.default_branch {
            Some(self.model_features(&updated.model).await)
        } else {
            None
        };
        let existing = self.branch_configuration(&branch_id).cloned();
        let configuration =
            build_adopted_configuration(existing.as_ref(), &updated.model, effort_hint);
        self.apply_adopted_configuration(&branch_id, configuration, features);
        if branch_id == self.default_branch {
            self.poll_provider_name().await;
        }
        Ok(updated.model)
    }

    pub(super) async fn select_model(
        &mut self,
        provider_id: String,
        model_id: String,
        reasoning_effort: Option<String>,
        label: String,
    ) -> crate::Result<()> {
        if let Some(effort) = &reasoning_effort {
            self.save_reasoning_effort(&provider_id, &model_id, effort)
                .await?;
        }
        let branch_id = self.focus.clone();
        let model = self
            .adopt_model(branch_id, provider_id, model_id, reasoning_effort)
            .await?;
        if let Err(error) = self.make_default(&model, &label).await {
            self.send(Update::Notice(format!(
                "The model was not saved as the default: {error}"
            )));
        }
        Ok(())
    }

    pub(super) fn defer_submit_during_model_cycle(&mut self, command: Command) -> Option<Command> {
        if matches!(
            command,
            Command::Submit { .. } | Command::SubmitDraft { .. } | Command::SubmitNow { .. }
        ) && let Some(cycle) = &mut self.model_cycle
        {
            cycle.state.deferred_submits.push_back(command);
            return None;
        }
        Some(command)
    }

    pub(super) fn owns_model_cycle(&self, id: u64) -> bool {
        self.model_cycle
            .as_ref()
            .is_some_and(|cycle| match &cycle.stage {
                CycleStage::ReadLineConfig { request_id, .. }
                | CycleStage::QueryCatalog { request_id, .. }
                | CycleStage::Adopt { request_id, .. } => *request_id == id,
                CycleStage::QueryShortlist { in_flight, .. } => {
                    in_flight.iter().any(|(request_id, _)| *request_id == id)
                }
            })
    }

    pub(super) fn cancel_model_cycle(&mut self) {
        if let Some(cycle) = self.model_cycle.take() {
            self.ready_submits.extend(cycle.state.deferred_submits);
        }
    }

    pub(super) fn cancel_model_cycle_for_reconnect(&mut self) {
        if let Some(cycle) = self.model_cycle.take() {
            for command in cycle.state.deferred_submits {
                self.reject_reconnecting_command(command);
            }
        }
        while let Some(command) = self.ready_submits.pop_front() {
            self.reject_reconnecting_command(command);
        }
    }

    fn finish_model_cycle(&mut self) {
        if let Some(cycle) = self.model_cycle.take() {
            self.ready_submits.extend(cycle.state.deferred_submits);
        }
    }

    fn fail_model_cycle(&mut self, error: crate::Error) -> crate::Result<()> {
        if client::is_reconnectable_error(&error) {
            return Err(error);
        }
        self.finish_model_cycle();
        self.send(Update::Notice(format!("Model switch failed: {error}")));
        Ok(())
    }

    pub(super) async fn start_or_append_cycle_model(
        &mut self,
        direction: ModelCycleDirection,
    ) -> crate::Result<()> {
        if let Some(cycle) = &mut self.model_cycle {
            if cycle.state.session_id == self.session_id && cycle.state.branch_id == self.focus {
                match &cycle.stage {
                    CycleStage::ReadLineConfig { .. }
                    | CycleStage::QueryShortlist { .. }
                    | CycleStage::QueryCatalog { .. } => cycle.state.directions.push(direction),
                    CycleStage::Adopt { .. } => cycle.state.after_adopt.push(direction),
                }
                return Ok(());
            }
            self.cancel_model_cycle();
        }
        let session_id = self.session_id.clone();
        let branch_id = self.focus.clone();
        let shortlist = crate::client::configure::config::saved_model_shortlist(&self.options.home);
        let state = CycleState {
            session_id: session_id.clone(),
            branch_id: branch_id.clone(),
            directions: vec![direction],
            after_adopt: Vec::new(),
            candidates: Vec::new(),
            deferred_submits: std::collections::VecDeque::new(),
        };
        if !session_id.is_empty()
            && branch_id != self.default_branch
            && !self.line_configurations.contains_key(&branch_id)
            && self.client.offers("session.model.get")
        {
            let through = self
                .task_history
                .get(&branch_id)
                .and_then(|history| history.window.through)
                .into_iter()
                .chain(self.cursors.get(&branch_id).copied())
                .max();
            let mut params = json!({"sessionId": session_id, "branchId": branch_id});
            if let Some(through) = through {
                params["through"] = json!(through);
            }
            let request_id = match self.client.send("session.model.get", params).await {
                Ok(id) => id,
                Err(error) => return self.fail_model_cycle(error),
            };
            self.model_cycle = Some(ModelCycle {
                state,
                stage: CycleStage::ReadLineConfig {
                    request_id,
                    shortlist,
                },
            });
            return Ok(());
        }
        let stage = match self.begin_cycle_lookup(shortlist).await {
            Ok(stage) => stage,
            Err(error) => return self.fail_model_cycle(error),
        };
        self.model_cycle = Some(ModelCycle { state, stage });
        Ok(())
    }

    async fn begin_cycle_lookup(&mut self, shortlist: Vec<ModelId>) -> crate::Result<CycleStage> {
        if !shortlist.is_empty() {
            let initial = shortlist.len().min(SHORTLIST_BATCH_LIMIT);
            let mut in_flight = Vec::with_capacity(initial);
            for (slot, wanted) in shortlist.iter().enumerate().take(initial) {
                let request_id = self.send_shortlist_model_query(wanted).await?;
                in_flight.push((request_id, slot));
            }
            let resolved = vec![None; shortlist.len()];
            return Ok(CycleStage::QueryShortlist {
                in_flight,
                shortlist,
                resolved,
                next_index: initial,
            });
        }
        let request_id = self.send_catalog_cycle_query(None).await?;
        Ok(CycleStage::QueryCatalog {
            request_id,
            seen: std::collections::HashSet::new(),
        })
    }

    async fn send_shortlist_model_query(&mut self, model: &ModelId) -> crate::Result<u64> {
        self.client
            .send(
                "provider.models.query",
                json!({
                    "providerId": model.provider_id,
                    "modelId": model.model_id,
                    "selectableOnly": true,
                    "limit": 1,
                }),
            )
            .await
    }

    async fn send_catalog_cycle_query(&mut self, after: Option<&ModelId>) -> crate::Result<u64> {
        self.client
            .send(
                "provider.models.query",
                json!({
                    "query": "",
                    "after": after,
                    "selectableOnly": true,
                    "limit": CATALOG_CYCLE_PAGE_LIMIT,
                }),
            )
            .await
    }

    pub(super) async fn model_cycle_reply(
        &mut self,
        id: u64,
        result: crate::Result<serde_json::Value>,
    ) -> crate::Result<()> {
        let Some(ModelCycle { mut state, stage }) = self.model_cycle.take() else {
            return Ok(());
        };
        if state.session_id != self.session_id || state.branch_id != self.focus {
            self.ready_submits.extend(state.deferred_submits);
            return Ok(());
        }
        match stage {
            CycleStage::ReadLineConfig {
                request_id,
                shortlist,
            } => {
                debug_assert_eq!(request_id, id);
                let value = match result {
                    Ok(value) => value,
                    Err(error) => {
                        self.model_cycle = Some(ModelCycle {
                            state,
                            stage: CycleStage::ReadLineConfig {
                                request_id,
                                shortlist,
                            },
                        });
                        return self.fail_model_cycle(error);
                    }
                };
                if let Ok(reply) =
                    serde_json::from_value::<dim_client::wire::AdoptedConfiguration>(value)
                    && reply.branch_id == state.branch_id
                    && let Some(configuration) = reply.configuration.map(Configuration::from)
                    && self
                        .line_configurations
                        .get(&state.branch_id)
                        .is_none_or(|known| known.sequence < reply.through)
                {
                    self.line_configurations.insert(
                        state.branch_id.clone(),
                        LineConfiguration {
                            sequence: reply.through,
                            configuration,
                        },
                    );
                }
                let stage = match self.begin_cycle_lookup(shortlist).await {
                    Ok(stage) => stage,
                    Err(error) => {
                        self.model_cycle = Some(ModelCycle {
                            state,
                            stage: CycleStage::QueryCatalog {
                                request_id: 0,
                                seen: std::collections::HashSet::new(),
                            },
                        });
                        return self.fail_model_cycle(error);
                    }
                };
                self.model_cycle = Some(ModelCycle { state, stage });
                Ok(())
            }
            CycleStage::QueryShortlist {
                mut in_flight,
                shortlist,
                mut resolved,
                mut next_index,
            } => {
                let Some(pos) = in_flight.iter().position(|(req, _)| *req == id) else {
                    self.model_cycle = Some(ModelCycle {
                        state,
                        stage: CycleStage::QueryShortlist {
                            in_flight,
                            shortlist,
                            resolved,
                            next_index,
                        },
                    });
                    return Ok(());
                };
                let (_, slot) = in_flight.remove(pos);
                let value = match result {
                    Ok(value) => value,
                    Err(error) => {
                        self.model_cycle = Some(ModelCycle {
                            state,
                            stage: CycleStage::QueryShortlist {
                                in_flight,
                                shortlist,
                                resolved,
                                next_index,
                            },
                        });
                        return self.fail_model_cycle(error);
                    }
                };
                let page = match parse_cycle_page(value) {
                    Ok(page) => page,
                    Err(error) => {
                        self.model_cycle = Some(ModelCycle {
                            state,
                            stage: CycleStage::QueryShortlist {
                                in_flight,
                                shortlist,
                                resolved,
                                next_index,
                            },
                        });
                        return self.fail_model_cycle(error);
                    }
                };
                for candidate in &page.candidates {
                    self.remember_provider_name(&candidate.provider_id, &candidate.provider_name);
                }
                if let Some(wanted) = shortlist.get(slot) {
                    resolved[slot] = page.candidates.into_iter().find(|candidate| {
                        candidate.provider_id == wanted.provider_id
                            && candidate.model_id == wanted.model_id
                    });
                }
                while in_flight.len() < SHORTLIST_BATCH_LIMIT && next_index < shortlist.len() {
                    let wanted = &shortlist[next_index];
                    match self.send_shortlist_model_query(wanted).await {
                        Ok(request_id) => {
                            in_flight.push((request_id, next_index));
                            next_index += 1;
                        }
                        Err(error) => {
                            self.model_cycle = Some(ModelCycle {
                                state,
                                stage: CycleStage::QueryShortlist {
                                    in_flight,
                                    shortlist,
                                    resolved,
                                    next_index,
                                },
                            });
                            return self.fail_model_cycle(error);
                        }
                    }
                }
                if !in_flight.is_empty() {
                    self.model_cycle = Some(ModelCycle {
                        state,
                        stage: CycleStage::QueryShortlist {
                            in_flight,
                            shortlist,
                            resolved,
                            next_index,
                        },
                    });
                    return Ok(());
                }
                let candidates: Vec<CycleCandidate> = resolved.into_iter().flatten().collect();
                if candidates.is_empty() {
                    let request_id = match self.send_catalog_cycle_query(None).await {
                        Ok(request_id) => request_id,
                        Err(error) => {
                            self.model_cycle = Some(ModelCycle {
                                state,
                                stage: CycleStage::QueryCatalog {
                                    request_id: 0,
                                    seen: std::collections::HashSet::new(),
                                },
                            });
                            return self.fail_model_cycle(error);
                        }
                    };
                    self.model_cycle = Some(ModelCycle {
                        state,
                        stage: CycleStage::QueryCatalog {
                            request_id,
                            seen: std::collections::HashSet::new(),
                        },
                    });
                    return Ok(());
                }
                state.candidates = candidates;
                self.dispatch_cycle_target(state).await
            }
            CycleStage::QueryCatalog {
                request_id,
                mut seen,
            } => {
                debug_assert_eq!(request_id, id);
                let value = match result {
                    Ok(value) => value,
                    Err(error) => {
                        self.model_cycle = Some(ModelCycle {
                            state,
                            stage: CycleStage::QueryCatalog { request_id, seen },
                        });
                        return self.fail_model_cycle(error);
                    }
                };
                let page = match parse_cycle_page(value) {
                    Ok(page) => page,
                    Err(error) => {
                        self.model_cycle = Some(ModelCycle {
                            state,
                            stage: CycleStage::QueryCatalog { request_id, seen },
                        });
                        return self.fail_model_cycle(error);
                    }
                };
                for candidate in &page.candidates {
                    self.remember_provider_name(&candidate.provider_id, &candidate.provider_name);
                }
                state.candidates.extend(page.candidates);
                if let Some(next) = page.next
                    && seen.insert((next.provider_id.clone(), next.model_id.clone()))
                {
                    let request_id = match self.send_catalog_cycle_query(Some(&next)).await {
                        Ok(request_id) => request_id,
                        Err(error) => {
                            self.model_cycle = Some(ModelCycle {
                                state,
                                stage: CycleStage::QueryCatalog { request_id, seen },
                            });
                            return self.fail_model_cycle(error);
                        }
                    };
                    self.model_cycle = Some(ModelCycle {
                        state,
                        stage: CycleStage::QueryCatalog { request_id, seen },
                    });
                    return Ok(());
                }
                self.dispatch_cycle_target(state).await
            }
            CycleStage::Adopt { request_id, target } => {
                debug_assert_eq!(request_id, id);
                #[derive(Deserialize)]
                struct Updated {
                    model: ModelId,
                }
                let value = match result {
                    Ok(value) => value,
                    Err(error) => {
                        if client::is_reconnectable_error(&error) {
                            self.model_cycle = Some(ModelCycle {
                                state,
                                stage: CycleStage::Adopt { request_id, target },
                            });
                            return Err(error);
                        }
                        let error = crate::model_adoption_error(
                            &mut self.client,
                            Some((target.provider_id.as_str(), target.model_id.as_str())),
                            error,
                        )
                        .await;
                        self.model_cycle = Some(ModelCycle {
                            state,
                            stage: CycleStage::Adopt { request_id, target },
                        });
                        return self.fail_model_cycle(error);
                    }
                };
                let updated: Updated = match serde_json::from_value(value) {
                    Ok(updated) => updated,
                    Err(error) => {
                        self.model_cycle = Some(ModelCycle {
                            state,
                            stage: CycleStage::Adopt { request_id, target },
                        });
                        return self.fail_model_cycle(error.into());
                    }
                };
                let existing = self.branch_configuration(&state.branch_id).cloned();
                let configuration = build_adopted_configuration(
                    existing.as_ref(),
                    &updated.model,
                    target.effort.clone(),
                );
                let features = (state.branch_id == self.default_branch).then(|| target.features());
                let provider_name = self.provider_name_for(&configuration.provider_id);
                self.apply_adopted_configuration(&state.branch_id, configuration.clone(), features);
                if state.branch_id == self.default_branch {
                    self.poll_provider_name().await;
                }
                self.send(Update::ModelCycled(ModelCycleNotice::Switched {
                    configuration: Box::new(configuration),
                    provider_name,
                }));
                if !state.after_adopt.is_empty() {
                    state.directions = std::mem::take(&mut state.after_adopt);
                    return self.dispatch_cycle_target(state).await;
                }
                self.ready_submits.extend(state.deferred_submits);
                Ok(())
            }
        }
    }

    async fn dispatch_cycle_target(&mut self, mut state: CycleState) -> crate::Result<()> {
        if state.candidates.is_empty() {
            self.send(Update::ModelCycled(ModelCycleNotice::NoneAvailable));
            self.ready_submits.extend(state.deferred_submits);
            return Ok(());
        }
        let current_config = self.branch_configuration(&state.branch_id).cloned();
        let current = current_config
            .as_ref()
            .map(|model| (model.provider_id.as_str(), model.model_id.as_str()));
        let directions = std::mem::take(&mut state.directions);
        let Some(target) = cycle_target(&state.candidates, current, &directions).cloned() else {
            self.send(Update::ModelCycled(ModelCycleNotice::NoneAvailable));
            self.ready_submits.extend(state.deferred_submits);
            return Ok(());
        };
        if current == Some((target.provider_id.as_str(), target.model_id.as_str())) {
            let notice = if state.candidates.len() == 1 {
                ModelCycleNotice::OnlyOne
            } else {
                let model = ModelId {
                    provider_id: target.provider_id.clone(),
                    model_id: target.model_id.clone(),
                };
                let configuration = current_config.unwrap_or_else(|| {
                    build_adopted_configuration(None, &model, target.effort.clone())
                });
                let provider_name = self.provider_name_for(&configuration.provider_id);
                ModelCycleNotice::Switched {
                    configuration: Box::new(configuration),
                    provider_name,
                }
            };
            self.send(Update::ModelCycled(notice));
            self.ready_submits.extend(state.deferred_submits);
            return Ok(());
        }
        if state.session_id.is_empty() {
            let model = ModelId {
                provider_id: target.provider_id.clone(),
                model_id: target.model_id.clone(),
            };
            let configuration = build_adopted_configuration(None, &model, target.effort.clone());
            let provider_name = self.provider_name_for(&configuration.provider_id);
            self.apply_adopted_configuration(
                &state.branch_id,
                configuration.clone(),
                Some(target.features()),
            );
            self.poll_provider_name().await;
            self.send(Update::ModelCycled(ModelCycleNotice::Switched {
                configuration: Box::new(configuration),
                provider_name,
            }));
            self.ready_submits.extend(state.deferred_submits);
            return Ok(());
        }
        let params = json!({
            "sessionId": state.session_id,
            "branchId": state.branch_id,
            "providerId": target.provider_id,
            "modelId": target.model_id,
        });
        let request_id = match self.client.send("session.model.update", params).await {
            Ok(request_id) => request_id,
            Err(error) => {
                self.model_cycle = Some(ModelCycle {
                    state,
                    stage: CycleStage::Adopt {
                        request_id: 0,
                        target,
                    },
                });
                return self.fail_model_cycle(error);
            }
        };
        self.model_cycle = Some(ModelCycle {
            state,
            stage: CycleStage::Adopt { request_id, target },
        });
        Ok(())
    }

    pub(super) async fn make_default(&mut self, model: &ModelId, label: &str) -> crate::Result<()> {
        let workspace = self.options.workspace().as_str().to_owned();
        let folder_request = self
            .client
            .send("provider.selection", json!({"cwd": workspace}))
            .await?;
        let global_request = self.client.send("provider.selection", json!({})).await?;
        let folder = self.client.response(folder_request).await;
        let global = self.client.response(global_request).await;
        let folder = selection_version(folder?)?;
        let global = selection_version(global?)?;
        let (scope, expected) = match folder {
            Some(version) => (Some(workspace), Some(version)),
            None => (None, global),
        };
        let mut params = json!({"providerId": model.provider_id, "modelId": model.model_id});
        if let Some(cwd) = &scope {
            params["cwd"] = json!(cwd);
        }
        if let Some(expected) = expected {
            params["expectedVersion"] = json!(expected);
        }
        self.client.rpc("provider.select", params).await?;
        self.send(Update::ModelDefault {
            folder: scope,
            model: label.to_owned(),
        });
        Ok(())
    }

    pub(super) async fn read_account(&mut self, provider_id: String) {
        self.account_read = None;
        match self.client.send("account.providers", json!({})).await {
            Ok(id) => self.account_read = Some((id, AccountRead::Providers(provider_id))),
            Err(error) => self.send(Update::Login(Err(error.to_string()))),
        }
    }

    pub(super) async fn account_reply(
        &mut self,
        read: AccountRead,
        result: Result<Value, client::RpcError>,
    ) {
        let account = match read {
            AccountRead::Providers(provider_id) => {
                let request = async {
                    #[derive(Deserialize)]
                    #[serde(rename_all = "camelCase")]
                    struct Provider {
                        provider_id: String,
                    }
                    let value = result.map_err(|error| {
                        if app_error(&error) == Some("unknown_method") {
                            PLUGIN_MISSING.to_owned()
                        } else {
                            error.to_string()
                        }
                    })?;
                    let providers: Vec<Provider> = serde_json::from_value(value)
                        .map_err(|_| "Invalid account.providers response".to_owned())?;
                    if !providers
                        .iter()
                        .any(|entry| entry.provider_id == provider_id)
                    {
                        return Err(PLUGIN_MISSING.to_owned());
                    }
                    let id = self
                        .client
                        .send(
                            "account.status",
                            crate::commands::login::target(ACCOUNT_NAMESPACE, &provider_id),
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(id)
                }
                .await;
                match request {
                    Ok(id) => self.account_read = Some((id, AccountRead::Status(provider_id))),
                    Err(message) => self.send(Update::Login(Err(message))),
                }
                return;
            }
            AccountRead::Status(provider_id) => {
                result.map_err(|error| error.to_string()).and_then(|value| {
                    let snapshot = serde_json::from_value(value)
                        .map_err(|_| "Invalid account.status response".to_owned())?;
                    Ok(self.adopt_account(&provider_id, snapshot))
                })
            }
        };
        self.send(Update::Login(account));
    }

    pub(super) fn adopt_account(
        &mut self,
        provider_id: &str,
        snapshot: AccountStatus,
    ) -> Option<Account> {
        if provider_id == DIM_OAUTH_ID
            && (snapshot.account.is_none()
                || self
                    .expired_account
                    .as_ref()
                    .is_some_and(|expired| *expired != snapshot.generation))
        {
            self.clear_account_expiration();
        }
        snapshot.account.map(|account| Account {
            issuer: account.issuer,
            subject: crate::sanitize::safe(&account.subject),
            email: account.email.as_deref().map(crate::sanitize::safe),
            name: account.name.as_deref().map(crate::sanitize::safe),
        })
    }

    pub(super) async fn account_status(
        &mut self,
        provider_id: &str,
    ) -> crate::Result<AccountStatus> {
        self.client
            .typed(
                "account.status",
                crate::commands::login::target(ACCOUNT_NAMESPACE, provider_id),
            )
            .await
    }

    pub(super) fn clear_account_expiration(&mut self) {
        self.account_expiration_request = None;
        if self.expired_account.take().is_some() {
            self.send(Update::DimSubscriptionExpired(None));
        }
    }

    pub(super) async fn chatgpt_profiles(&mut self) {
        let profiles = self
            .client
            .typed("account.chatgpt.profiles", json!({}))
            .await
            .map_err(|error| error.to_string());
        self.send(Update::ChatGptProfiles(profiles));
    }

    pub(super) fn login_event(&self, tag: u64, event: OauthEvent) {
        self.send(Update::Oauth {
            attempt: tag,
            event,
        });
    }

    pub(super) async fn login_start(&mut self, start: OauthStart) {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Browser {
            attempt_id: String,
            authorization_url: String,
            expires_at: u64,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum BrowserStep {
            Browser(Browser),
            Migrated { migrated: bool },
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Device {
            attempt_id: String,
            verification_uri: String,
            verification_uri_complete: Option<String>,
            user_code: String,
        }
        self.login_cancel().await;
        let method = if start.device {
            crate::commands::login::device_begin(&start.namespace)
        } else {
            crate::commands::login::browser_begin(&start.namespace)
        };
        if !self.client.supports(&[&method]) {
            self.login_event(
                start.attempt,
                OauthEvent::Done(Err(Some(format!("This daemon does not offer {method}")))),
            );
            return;
        }
        let managed = start.namespace == ACCOUNT_NAMESPACE;
        let mut params = crate::commands::login::target(&start.namespace, &start.provider_id);
        if managed {
            params["directory"] = json!(crate::commands::login::account_directory());
            if let Some(email) = &start.email {
                params["email"] = json!(email);
            }
        }
        let mut listener = None;
        let attempt_id = if start.device {
            match self.client.typed::<Device>(&method, params).await {
                Ok(device) => {
                    self.login_event(
                        start.attempt,
                        OauthEvent::Device {
                            verification_uri: crate::sanitize::safe(&device.verification_uri),
                            verification_uri_complete: device
                                .verification_uri_complete
                                .map(|uri| crate::sanitize::safe(&uri)),
                            user_code: crate::sanitize::safe(&device.user_code),
                        },
                    );
                    Ok(device.attempt_id)
                }
                Err(error) => Err(error),
            }
        } else {
            let chatgpt = start.namespace == crate::commands::login::CHATGPT_NAMESPACE;
            let local = std::env::var_os("SSH_CONNECTION").is_none()
                && std::env::var_os("SSH_TTY").is_none();
            let loopback = chatgpt || start.namespace == crate::commands::login::GOOGLE_NAMESPACE;
            let capture = if loopback && local {
                crate::client::mcp::Capture::bind_ipv4("/auth/callback")
                    .await
                    .ok()
            } else {
                None
            };
            if loopback {
                let Some(capture) = &capture else {
                    self.login_event(
                        start.attempt,
                        OauthEvent::Done(Err(Some(
                            "Sign in from a terminal on this computer.".into(),
                        ))),
                    );
                    return;
                };
                params["redirectUri"] = json!(capture.redirect_uri());
                if start.migrate_legacy {
                    params["migrateLegacy"] = json!(true);
                }
                if let Some(profile) = &start.profile_id {
                    params["profileId"] = json!(profile);
                }
            } else if managed {
                params["redirectUri"] = json!(self.options.redirect_uri);
            }
            match self.client.typed::<BrowserStep>(&method, params).await {
                Ok(BrowserStep::Migrated { migrated: true }) if start.migrate_legacy => {
                    self.login_event(start.attempt, OauthEvent::Exchanging);
                    let providers = self.providers().await;
                    self.send(Update::Providers(providers));
                    self.refresh_account_models(&start.provider_id, start.attempt, true)
                        .await;
                    return;
                }
                Ok(BrowserStep::Migrated { .. }) => {
                    self.login_event(
                        start.attempt,
                        OauthEvent::Done(Err(Some("Unexpected ChatGPT switch reply".into()))),
                    );
                    return;
                }
                Ok(BrowserStep::Browser(browser)) => {
                    let capture = if local && managed {
                        mcp::Capture::bind(&self.options.redirect_uri).await
                    } else {
                        capture
                    };
                    listener = capture.map(|capture| {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map_or(0, |elapsed| elapsed.as_millis() as u64);
                        let deadline = tokio::time::Instant::now()
                            + Duration::from_millis(browser.expires_at.saturating_sub(now));
                        let callbacks = self.login_callbacks.0.clone();
                        let attempt_id = browser.attempt_id.clone();
                        tokio::spawn(async move {
                            let callback = tokio::select! {
                                callback = capture.receive() => callback,
                                _ = tokio::time::sleep_until(deadline) => Err("Sign-in expired".into()),
                            };
                            let _ = callbacks.send(McpCallback {
                                attempt_id,
                                callback,
                            });
                        })
                    });
                    let opened =
                        local && crate::commands::browser::open(&browser.authorization_url);
                    self.login_event(
                        start.attempt,
                        OauthEvent::Url {
                            url: crate::sanitize::safe(&browser.authorization_url),
                            opened,
                        },
                    );
                    Ok(browser.attempt_id)
                }
                Err(error) => Err(error),
            }
        };
        match attempt_id {
            Ok(attempt_id) => {
                self.login = Some(Login {
                    tag: start.attempt,
                    migrate_legacy: start.migrate_legacy,
                    provider_id: start.provider_id,
                    namespace: start.namespace,
                    attempt_id,
                    poll_at: start
                        .device
                        .then(|| tokio::time::Instant::now() + LOGIN_POLL),
                    listener,
                });
            }
            Err(error) => self.login_event(
                start.attempt,
                OauthEvent::Done(Err(Some(error.to_string()))),
            ),
        }
    }

    pub(super) async fn login_cancel(&mut self) {
        if let Some(login) = self.login.take() {
            let _ = self
                .client
                .rpc(
                    &format!("{}.login.cancel", login.namespace),
                    crate::commands::login::attempt(
                        &login.namespace,
                        &login.provider_id,
                        &login.attempt_id,
                    ),
                )
                .await;
        }
    }

    pub(super) async fn login_callback(&mut self, callback: McpCallback) {
        let Some(login) = self.login.as_mut() else {
            return;
        };
        if login.attempt_id != callback.attempt_id {
            return;
        }
        match callback.callback {
            Ok((url, stream)) => self.login_complete(url, Some(stream)).await,
            Err(_) => login.listener = None,
        }
    }

    pub(super) async fn login_complete(
        &mut self,
        callback: String,
        browser: Option<tokio::net::TcpStream>,
    ) {
        let Some(login) = self.login.take() else {
            return;
        };
        self.login_event(login.tag, OauthEvent::Exchanging);
        let mut params = crate::commands::login::attempt(
            &login.namespace,
            &login.provider_id,
            &login.attempt_id,
        );
        params["callbackUrl"] = json!(callback);
        let result = self
            .client
            .rpc(
                &format!("{}.login.browser.complete", login.namespace),
                params,
            )
            .await;
        if let Some(stream) = browser {
            crate::commands::browser::answer_browser(stream, result.is_ok()).await;
        }
        match result {
            Ok(_) => self.login_done(login).await,
            Err(error) => {
                self.login_event(login.tag, OauthEvent::Done(Err(Some(error.to_string()))))
            }
        }
    }

    pub(super) async fn poll_login(&mut self) {
        #[derive(Deserialize)]
        #[serde(tag = "status", rename_all = "lowercase")]
        enum State {
            Pending,
            Completed,
            Failed { error: String },
            Cancelled,
            Expired,
        }
        let Some(login) = self.login.take() else {
            return;
        };
        let status = self
            .client
            .typed::<State>(
                &format!("{}.login.status", login.namespace),
                crate::commands::login::attempt(
                    &login.namespace,
                    &login.provider_id,
                    &login.attempt_id,
                ),
            )
            .await;
        let failed = |error: String| OauthEvent::Done(Err(Some(error)));
        match status {
            Ok(State::Pending) => {
                let mut login = login;
                login.poll_at = Some(tokio::time::Instant::now() + LOGIN_POLL);
                self.login = Some(login);
            }
            Ok(State::Completed) => self.login_done(login).await,
            Ok(State::Failed { error }) => self.login_event(
                login.tag,
                failed(format!("Login failed: {}", crate::sanitize::safe(&error))),
            ),
            Ok(State::Cancelled) => self.login_event(login.tag, OauthEvent::Done(Err(None))),
            Ok(State::Expired) => {
                self.login_event(login.tag, failed("Login expired; start login again".into()))
            }
            Err(error) => self.login_event(login.tag, failed(error.to_string())),
        }
    }

    pub(super) async fn login_done(&mut self, login: Login) {
        if login.provider_id == DIM_OAUTH_ID && login.namespace == ACCOUNT_NAMESPACE {
            self.clear_account_expiration();
        }
        if login.migrate_legacy {
            let providers = self.providers().await;
            self.send(Update::Providers(providers));
        }
        if matches!(
            login.namespace.as_str(),
            ACCOUNT_NAMESPACE
                | crate::commands::login::CHATGPT_NAMESPACE
                | crate::commands::login::GOOGLE_NAMESPACE
        ) {
            if login.poll_at.is_some() {
                self.login_event(login.tag, OauthEvent::Exchanging);
            }
            self.refresh_account_models(&login.provider_id, login.tag, true)
                .await;
        } else {
            self.login_event(login.tag, OauthEvent::Done(Ok(())));
        }
    }

    pub(super) async fn refresh_account_models(
        &mut self,
        provider_id: &str,
        attempt: u64,
        after_login: bool,
    ) {
        let result = crate::commands::login::refresh_models(&mut self.client, provider_id).await;
        self.login_event(
            attempt,
            OauthEvent::ModelsRefreshed {
                after_login,
                result,
            },
        );
    }
}

struct CyclePage {
    candidates: Vec<CycleCandidate>,
    next: Option<ModelId>,
}

fn parse_cycle_page(value: serde_json::Value) -> crate::Result<CyclePage> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row {
        provider_id: String,
        #[serde(default)]
        provider_name: String,
        model: crate::wire::CatalogModel,
        disabled: bool,
        preferences: serde_json::Value,
    }
    #[derive(Deserialize)]
    struct Page {
        models: Vec<Row>,
        next: Option<ModelId>,
    }
    let page: Page = serde_json::from_value(value)?;
    let candidates = page
        .models
        .into_iter()
        .filter_map(|row| {
            if row.disabled || row.model.unavailable_reason.is_some() {
                return None;
            }
            let (efforts, default_effort) = effort_choices(
                &row.model.capabilities,
                row.model
                    .metadata
                    .as_ref()
                    .and_then(|meta| meta.reasoning.as_ref()),
            );
            let saved_effort = row
                .preferences
                .get("reasoningEffort")
                .and_then(Value::as_str)
                .filter(|effort| efforts.iter().any(|option| option == *effort))
                .map(str::to_owned);
            let model_id = row.model.id.clone();
            let (images, service_tiers) = match catalog_features(Some(row.model)) {
                Update::ModelFeatures {
                    images,
                    service_tiers,
                } => (images, service_tiers),
                _ => (true, false),
            };
            Some(CycleCandidate {
                provider_id: row.provider_id,
                provider_name: row.provider_name,
                model_id,
                effort: saved_effort.or(default_effort),
                images,
                service_tiers,
            })
        })
        .collect();
    Ok(CyclePage {
        candidates,
        next: page.next,
    })
}

fn build_adopted_configuration(
    existing: Option<&Configuration>,
    model: &ModelId,
    effort_hint: Option<String>,
) -> Configuration {
    let same_model = existing
        .filter(|shown| shown.provider_id == model.provider_id && shown.model_id == model.model_id);
    let model_preferences = match (
        same_model.and_then(|shown| shown.model_preferences.clone()),
        effort_hint,
    ) {
        (Some(mut prefs), Some(effort)) => {
            prefs.reasoning_effort = Some(effort);
            Some(prefs)
        }
        (Some(prefs), None) => Some(prefs),
        (None, Some(effort)) => Some(ModelPreferences {
            reasoning_effort: Some(effort),
            service_tier: None,
        }),
        (None, None) => None,
    };
    let inherited = existing.map(|shown| {
        (
            shown.auto_compact_window,
            shown.auto_compact_window_explicit,
        )
    });
    Configuration {
        catalog_provider_id: None,
        provider_id: model.provider_id.clone(),
        model_id: model.model_id.clone(),
        capability_snapshot: same_model.and_then(|shown| shown.capability_snapshot.clone()),
        model_preferences,
        auto_compact_window: inherited.and_then(|(window, _)| window),
        auto_compact_window_explicit: inherited.is_some_and(|(_, explicit)| explicit),
    }
}

pub(super) fn cycle_target<'a>(
    candidates: &'a [CycleCandidate],
    current: Option<(&str, &str)>,
    directions: &[ModelCycleDirection],
) -> Option<&'a CycleCandidate> {
    let len = candidates.len();
    if len == 0 {
        return None;
    }
    let mut position = current.and_then(|(provider_id, model_id)| {
        candidates
            .iter()
            .position(|item| item.provider_id == provider_id && item.model_id == model_id)
    });
    for &direction in directions {
        position = Some(match (position, direction) {
            (Some(index), ModelCycleDirection::Next) => (index + 1) % len,
            (Some(index), ModelCycleDirection::Previous) => (index + len - 1) % len,
            (None, ModelCycleDirection::Next) => 0,
            (None, ModelCycleDirection::Previous) => len - 1,
        });
    }
    position.and_then(|index| candidates.get(index))
}
