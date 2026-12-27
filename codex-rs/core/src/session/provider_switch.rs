//! Between-turn migration of one live thread. Validate and persist before publication.

use super::session::Session;
use super::thread_settings;
use crate::config::Config;
use crate::context_manager::ContextManager;
use crate::context_manager::HistoryReplacement;
use crate::state::ProviderRuntime;
use codex_history::CompactedItem;
use codex_history::ResponseItemEnvelope;
use codex_history::RolloutItem;
use codex_models_manager::manager::ModelCatalogSettings;
use codex_models_manager::manager::RefreshStrategy;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadSettingsAppliedEvent;
use std::sync::Arc;

impl Session {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "serialize migration with turn admission"
    )]
    pub(crate) async fn switch_model_provider(
        &self,
        destination: Config,
        model: Option<String>,
    ) -> Result<()> {
        // Standalone settings and turn-start updates take persistence before admission.
        // Use the same order so a concurrent settings update cannot deadlock migration.
        let _persistence = thread_settings::acquire_persistence_lock(self).await;
        let active = self.active_turn.lock().await;
        if active.is_some() {
            return Err(CodexErr::InvalidRequest(
                "Wait for this chat to finish its turn before switching providers.".into(),
            ));
        }
        let mut state = self.state.lock().await;
        let mut updated = state.session_configuration.clone();
        let current = &updated.original_config_do_not_use;
        if destination.model_provider_id == current.model_provider_id && model.is_none() {
            return Ok(());
        }
        if !destination
            .model_providers
            .contains_key(&destination.model_provider_id)
        {
            return Err(CodexErr::InvalidRequest(
                "Choose a configured provider.".into(),
            ));
        }
        // Keep all thread-owned configuration, including instructions, tools and permissions.
        let mut config = current.as_ref().clone();
        config.model_provider_id = destination.model_provider_id;
        config.model_provider = destination.model_provider;
        config.model_providers = destination.model_providers;
        config.model_catalog = destination.model_catalog;
        config.model_verbosity = None;
        config.model_reasoning_effort = None;
        config.model_reasoning_summary = None;
        config.service_tier = None;
        let auth = codex_model_provider::ProviderAuthContext {
            credentials: Arc::clone(&self.services.auth_manager),
            runtime_auth: crate::runtime_auth::runtime_for_config(
                &self.services.runtime_auth,
                &config,
                Arc::clone(&self.services.auth_manager),
                &self.installation_id,
            )
            .map(|runtime| (runtime, config.runtime_auth_mode)),
        };
        let provider = auth.model_provider(config.model_provider.clone());
        let client = self
            .services
            .model_client()
            .for_provider(Arc::clone(&provider), config.http_client_factory());
        // Command/env/OAuth authentication must succeed before touching the working chat.
        client.prewarm_auth().await?;
        let mut catalog_settings = ModelCatalogSettings::default();
        catalog_settings.api_key_model_discovery_default = config
            .features
            .enabled(codex_features::Feature::ApiKeyModelDiscovery);
        let models =
            provider.models_manager_with_settings(config.model_catalog.clone(), catalog_settings);
        let available = models
            .list_models(RefreshStrategy::Online, config.http_client_factory())
            .await;
        if config.model_provider.model_catalog_url.is_some()
            && models.refreshed_model_catalog().is_none()
        {
            return Err(CodexErr::InvalidRequest("Could not load the destination provider's models. Check its sign-in and connection, then try again. This chat's provider has not changed.".into()));
        }
        let selected = match model {
            Some(model) => available.iter().find(|preset| preset.model == model),
            None => available.iter().find(|preset| preset.model == updated.step_settings.collaboration_mode.model())
                .or_else(|| available.iter().find(|preset| preset.is_default))
                .or_else(|| available.first()),
        }.ok_or_else(|| CodexErr::InvalidRequest("Choose a model available from the destination provider. Check its model catalog and sign-in settings.".into()))?;
        let info = models
            .get_model_info(&selected.model, &config.to_models_manager_config())
            .await;
        let settings = Arc::make_mut(&mut updated.step_settings);
        settings.collaboration_mode.settings.model = selected.model.clone();
        settings.collaboration_mode.settings.reasoning_effort =
            info.default_reasoning_level.clone();
        settings.effort_before_override = None;
        settings.reasoning_summary = None;
        settings.service_tier = None;
        settings.spawn_service_tier_override = None;
        config.model = Some(selected.model.clone());
        config.model_reasoning_effort = info.default_reasoning_level.clone();
        updated.model_info_overrides = config.to_models_manager_config().into();
        updated.provider = provider;
        updated.original_config_do_not_use = Arc::new(config);
        updated
            .step_settings
            .validate(&updated.step_settings_constraints(&updated.environments))
            .map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;

        let mut history = state.history.annotated_items().to_vec();
        if history.iter().any(|envelope| {
            matches!(
                envelope.item,
                ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
            )
        }) {
            // Recover the readable conversation before a provider-specific compressed checkpoint.
            // Canonical replay still honors rollback records; never resurrect deleted turns.
            let live = self.live_thread().ok_or_else(|| CodexErr::InvalidRequest("This chat has compressed history that cannot be transferred to another provider.".into()))?;
            live.flush()
                .await
                .map_err(|error| CodexErr::Fatal(error.to_string()))?;
            let mut saved = if updated.history_mode
                == codex_protocol::protocol::ThreadHistoryMode::Paginated
            {
                self.services.thread_store.read_original_history(self.thread_id(),
                    codex_thread_store::OriginalHistoryRequest::After(codex_protocol::protocol::HistoryPosition {
                        thread_id: self.thread_id(), end_ordinal_exclusive: 0, end_byte_offset: 0,
                    }))
                    .await.map_err(|_| CodexErr::InvalidRequest("Could not recover this chat's readable saved conversation. Its provider has not changed.".into()))?
                    .items.into_iter().map(|record| record.item).collect()
            } else {
                live.load_history(true)
                    .await
                    .map_err(|error| CodexErr::Fatal(error.to_string()))?
                    .items
            };
            if let Some(first_opaque) = saved.iter().position(opaque_checkpoint)
                && !saved[..first_opaque].iter().any(readable_history)
            {
                return Err(CodexErr::InvalidRequest("This chat's compressed history has no readable saved conversation to transfer. Its provider has not changed.".into()));
            }
            saved.retain(|item| !opaque_checkpoint(item));
            let mut empty = state.history.clone();
            empty.replace_annotated(Vec::new());
            history = ContextManager::reconstruct_rollout(
                &saved,
                updated.history_mode,
                |_| empty,
                info.truncation_policy.into(),
            )
            .history;
        }
        let history = portable_history(history)?;
        let retained_context = state.history.retained_context().clone();
        let snapshot = updated.thread_settings_snapshot(&updated.environments);
        if let Some(live) = self.live_thread() {
            let checkpoint = CompactedItem {
                message: String::new(),
                replacement_history: Some(history.clone()),
                guardian_history: None,
                // RetainedContext stores host-owned text and audio acceptance evidence,
                // not ResponseItems or encrypted content. Preserve its rollback boundaries.
                retained_context: Some(retained_context.clone()),
                mcp_resource_origins: None,
                window_number: None,
                first_window_id: None,
                previous_window_id: None,
                window_id: None,
                compaction_response_id: None,
                latest_token_usage_record: None,
                resume_metadata: None,
            };
            live.append_items(&[
                RolloutItem::Compacted(Box::new(checkpoint)),
                RolloutItem::EventMsg(EventMsg::ThreadSettingsApplied(
                    ThreadSettingsAppliedEvent {
                        thread_id: Some(self.thread_id()),
                        thread_settings: snapshot.clone(),
                    },
                )),
            ])
            .await
            .map_err(|error| {
                CodexErr::Fatal(format!("Could not save the provider change: {error}"))
            })?;
            live.flush().await.map_err(|error| {
                CodexErr::Fatal(format!("Could not save the provider change: {error}"))
            })?;
        }
        state.session_configuration = updated;
        state.replace_annotated_history(history, None, HistoryReplacement::Reset);
        state
            .history
            .restore_retained_context(Some(&retained_context));
        state.set_previous_turn_settings(None);
        state.last_started_turn_id = None;
        state.reasoning_effort_pin = crate::state::ReasoningEffortPin::Unset;
        state.startup_prewarm.take();
        state.async_compaction.invalidate_provider();
        *self
            .services
            .provider_runtime
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(ProviderRuntime { client, models });
        self.services.provider_changed.notify_one();
        drop(state);
        thread_settings::emit_applied(self, super::new_submission_id(), snapshot).await;
        Ok(())
    }
}

fn opaque_checkpoint(item: &RolloutItem) -> bool {
    let opaque = |envelope: &ResponseItemEnvelope| {
        matches!(
            envelope.item,
            ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
        )
    };
    match item {
        RolloutItem::ResponseItem(envelope) => opaque(envelope),
        RolloutItem::Compacted(checkpoint) => checkpoint
            .replacement_history
            .as_ref()
            .is_some_and(|history| history.iter().any(opaque)),
        _ => false,
    }
}

fn readable_history(item: &RolloutItem) -> bool {
    let readable = |envelope: &ResponseItemEnvelope| {
        matches!(&envelope.item,
        ResponseItem::Message { content, .. } if !content.is_empty())
    };
    match item {
        RolloutItem::ResponseItem(envelope) => readable(envelope),
        RolloutItem::Compacted(checkpoint) if !opaque_checkpoint(item) => {
            !checkpoint.message.is_empty()
                || checkpoint
                    .replacement_history
                    .as_ref()
                    .is_some_and(|history| history.iter().any(readable))
        }
        _ => false,
    }
}

fn portable_history(history: Vec<ResponseItemEnvelope>) -> Result<Vec<ResponseItemEnvelope>> {
    history.into_iter().filter_map(|mut envelope| {
        match &envelope.item {
            ResponseItem::Reasoning { .. } | ResponseItem::ConfigurationUpdate { .. } => return None,
            ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. } => return Some(Err(CodexErr::InvalidRequest("This chat has provider-only compressed history without a readable saved conversation. Its provider has not changed.".into()))),
            ResponseItem::Message { content, encrypted_content: Some(_), .. } if content.is_empty() => return Some(Err(CodexErr::InvalidRequest("This chat contains encrypted messages without readable content. Its provider has not changed.".into()))),
            _ => {}
        }
        let tool_call_id = match &envelope.item {
            ResponseItem::FunctionCallOutput { call_id, .. } => call_id.clone(),
            ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id.clone()),
            _ => None,
        };
        match &mut envelope.item {
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                if let Some(parts) = output.content_items_mut() {
                    let had_private = parts.iter().any(|part| matches!(part,
                        FunctionCallOutputContentItem::EncryptedContent { .. }));
                    parts.retain(|part| !matches!(part,
                        FunctionCallOutputContentItem::EncryptedContent { .. }));
                    if had_private && !parts.iter().any(|part| match part {
                        FunctionCallOutputContentItem::InputText { text } => !text.trim().is_empty(),
                        FunctionCallOutputContentItem::InputImage { .. }
                        | FunctionCallOutputContentItem::InputAudio { .. } => true,
                        FunctionCallOutputContentItem::EncryptedContent { .. } => false,
                    }) {
                        let call_id = tool_call_id.as_deref().unwrap_or("unknown call");
                        return Some(Err(CodexErr::InvalidRequest(format!(
                            "Tool reply '{call_id}' contains only provider-private encrypted content and cannot be transferred. This chat's provider has not changed."
                        ))));
                    }
                }
            }
            ResponseItem::AgentMessage { content, .. } => {
                let had_private = content.iter().any(|part| matches!(part,
                    AgentMessageInputContent::EncryptedContent { .. }));
                content.retain(|part| !matches!(part,
                    AgentMessageInputContent::EncryptedContent { .. }));
                if had_private && !content.iter().any(|part| matches!(part,
                    AgentMessageInputContent::InputText { text } if !text.trim().is_empty())) {
                    return Some(Err(CodexErr::InvalidRequest(
                        "This chat contains encrypted agent messages without portable content. Its provider has not changed.".into()
                    )));
                }
            }
            _ => {}
        }
        envelope.item.clear_encrypted_content();
        envelope.item.clear_internal_chat_message_metadata_passthrough();
        if let ResponseItem::Message { content, .. } = &mut envelope.item {
            for part in content {
                if let codex_protocol::models::ContentItem::OutputText { annotations, logprobs, .. } = part {
                    *annotations = None;
                    *logprobs = None;
                }
            }
        }
        Some(Ok(envelope))
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::models::ContentItem;

    #[test]
    fn migration_keeps_readable_messages_and_removes_reasoning_ciphertext() {
        let reasoning: ResponseItem = serde_json::from_value(serde_json::json!({
            "type": "reasoning", "summary": [], "encrypted_content": "old-provider-ciphertext",
        }))
        .unwrap();
        let message: ResponseItem = serde_json::from_value(serde_json::json!({
            "type": "message", "role": "assistant", "encrypted_content": "old-provider-ciphertext",
            "content": [{"type": "output_text", "text": "Readable answer"}],
        }))
        .unwrap();
        let history = portable_history(vec![
            ResponseItemEnvelope::new(reasoning),
            ResponseItemEnvelope::new(message),
        ])
        .unwrap();
        assert_eq!(history.len(), 1);
        assert!(
            matches!(&history[0].item, ResponseItem::Message { encrypted_content: None, content, .. }
            if matches!(&content[0], ContentItem::OutputText { text, .. } if text == "Readable answer"))
        );
        assert!(
            !serde_json::to_string(&history[0].item)
                .unwrap()
                .contains("old-provider-ciphertext")
        );
    }

    #[test]
    fn opaque_checkpoints_and_agent_messages_require_readable_recovery() {
        for item in [
            serde_json::json!({"type": "compaction", "encrypted_content": "ciphertext"}),
            serde_json::json!({"type": "agent_message", "author": "old", "recipient": "new", "content": [{"type": "encrypted_content", "encrypted_content": "ciphertext"}]}),
        ] {
            let item: ResponseItem = serde_json::from_value(item).unwrap();
            assert!(portable_history(vec![ResponseItemEnvelope::new(item)]).is_err());
        }
    }

    fn envelope(value: serde_json::Value) -> ResponseItemEnvelope {
        ResponseItemEnvelope::new(serde_json::from_value(value).unwrap())
    }

    #[test]
    fn mixed_tool_replies_preserve_pairing_readable_media_and_success_metadata() {
        for (call_type, output_type) in [
            ("function_call", "function_call_output"),
            ("custom_tool_call", "custom_tool_call_output"),
        ] {
            let call = envelope(serde_json::json!({
                "type": call_type, "name": "lookup", "call_id": "paired-call",
                "arguments": "{}", "input": "query", "encrypted_content": "old-ciphertext"
            }));
            let output = envelope(serde_json::json!({
                "type": output_type, "call_id": "paired-call", "output": [
                    {"type": "input_text", "text": "Actual reply"},
                    {"type": "encrypted_content", "encrypted_content": "old-ciphertext"},
                    {"type": "input_image", "image_url": "data:image/png;base64,aGVsbG8="},
                    {"type": "input_audio", "audio_url": "data:audio/wav;base64,aGVsbG8="}
                ]
            }));
            let mut expected_call = call.clone();
            expected_call.item.clear_encrypted_content();
            let mut expected_output = output.clone();
            match &mut expected_output.item {
                ResponseItem::FunctionCallOutput { output, .. }
                | ResponseItem::CustomToolCallOutput { output, .. } => {
                    output.content_items_mut().unwrap().remove(1);
                    output.success = Some(false);
                }
                _ => panic!("tool output"),
            }
            let mut output = output;
            match &mut output.item {
                ResponseItem::FunctionCallOutput { output, .. }
                | ResponseItem::CustomToolCallOutput { output, .. } => output.success = Some(false),
                _ => panic!("tool output"),
            }
            let history = portable_history(vec![call, output]).unwrap();
            assert_eq!(history, vec![expected_call, expected_output]);
            assert!(
                !serde_json::to_string(
                    &history
                        .iter()
                        .map(|envelope| &envelope.item)
                        .collect::<Vec<_>>()
                )
                .unwrap()
                .contains("old-ciphertext")
            );
        }
    }

    #[test]
    fn encrypted_only_tool_replies_fail_without_altering_original_pairs() {
        for output_type in ["function_call_output", "custom_tool_call_output"] {
            for prefix in [
                vec![],
                vec![serde_json::json!({"type": "input_text", "text": " "})],
            ] {
                let mut parts = prefix;
                parts.push(serde_json::json!({"type": "encrypted_content", "encrypted_content": "old-ciphertext"}));
                let original = vec![
                    envelope(
                        serde_json::json!({"type": "function_call", "name": "lookup", "call_id": "private-call", "arguments": "{}"}),
                    ),
                    envelope(
                        serde_json::json!({"type": output_type, "call_id": "private-call", "output": parts}),
                    ),
                ];
                let saved = original.clone();
                let error = portable_history(original.clone()).unwrap_err().to_string();
                assert!(error.contains("private-call"));
                assert!(error.contains("provider has not changed"));
                assert_eq!(original, saved);
            }
        }
    }

    #[test]
    fn mixed_agent_messages_keep_all_plaintext() {
        let original = envelope(serde_json::json!({
            "type": "agent_message", "author": "old", "recipient": "new", "content": [
                {"type": "input_text", "text": "First message"},
                {"type": "encrypted_content", "encrypted_content": "old-ciphertext"},
                {"type": "input_text", "text": "Second message"}
            ]
        }));
        let history = portable_history(vec![original]).unwrap();
        assert!(
            matches!(&history[0].item, ResponseItem::AgentMessage { content, .. }
            if content == &vec![
                AgentMessageInputContent::InputText { text: "First message".into() },
                AgentMessageInputContent::InputText { text: "Second message".into() },
            ])
        );
        assert!(
            !serde_json::to_string(
                &history
                    .iter()
                    .map(|envelope| &envelope.item)
                    .collect::<Vec<_>>()
            )
            .unwrap()
            .contains("old-ciphertext")
        );
    }

    #[tokio::test]
    async fn migration_waits_for_persistence_without_blocking_settings_admission() {
        let (session, _) = super::super::tests::make_session_and_context().await;
        let session = Arc::new(session);
        let destination = session.get_config().await.as_ref().clone();
        let permit = thread_settings::acquire_persistence_lock(&session).await;
        let switching = Arc::clone(&session);
        let task =
            tokio::spawn(async move { switching.switch_model_provider(destination, None).await });
        // An outstanding settings write must still be able to acquire admission.
        // The previous migration order held admission while waiting on this permit.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let active = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            session.active_turn.lock(),
        )
        .await
        .expect("migration must not hold admission while waiting for persistence");
        drop(active);
        drop(permit);
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[test]
    fn portable_checkpoint_preserves_retained_context_through_live_reset_and_replay() {
        let mut context = ContextManager::default();
        let event = codex_history::RetainedContextEvent::VerifiedAnswer {
            answer: codex_history::VerifiedAnswer {
                turn_id: "turn".into(),
                call_id: "ask".into(),
                questions: vec![codex_history::VerifiedQuestionAnswer {
                    question: "Publish?".into(),
                    answer: "Do not publish".into(),
                }],
            },
            acceptance_order: Some(context.reserve_input_order()),
        };
        assert!(context.record_retained_context(&event));
        let retained = context.retained_context().clone();
        let history = portable_history(vec![envelope(serde_json::json!({
            "type": "agent_message", "author": "old", "recipient": "new", "content": [
                {"type": "input_text", "text": "Readable context"},
                {"type": "encrypted_content", "encrypted_content": "old-ciphertext"}
            ]
        }))])
        .unwrap();
        context.replace_annotated(history.clone());
        context.restore_retained_context(Some(&retained));
        assert_eq!(context.retained_context(), &retained);
        // Exercise checkpoint serialization rather than copying an unfiltered original item.
        let mut checkpoint: CompactedItem =
            serde_json::from_value(serde_json::json!({"message": ""})).unwrap();
        checkpoint.replacement_history = Some(history);
        checkpoint.retained_context = Some(retained);
        let persisted = serde_json::to_vec(&checkpoint).unwrap();
        assert!(!String::from_utf8_lossy(&persisted).contains("old-ciphertext"));
        let checkpoint: CompactedItem = serde_json::from_slice(&persisted).unwrap();
        let mut replay = ContextManager::default();
        replay.replace_annotated(checkpoint.replacement_history.unwrap());
        replay.restore_retained_context(checkpoint.retained_context.as_ref());
        assert_eq!(replay.retained_context(), context.retained_context());
    }
}
