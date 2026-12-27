use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadProviderUpdateParams;
use codex_app_server_protocol::ThreadProviderUpdateResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::UserInput;
use core_test_support::responses;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

async fn catalog(server: &MockServer, slug: &str) -> Result<()> {
    let mut model = codex_models_manager::bundled_models_response()?
        .models
        .into_iter()
        .find(|model| model.slug == "gpt-5.5")
        .expect("bundled model");
    model.slug = slug.into();
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [model]})))
        .mount(server)
        .await;
    Ok(())
}

fn configure(home: &TempDir, alpha: &str, beta: &str) -> Result<()> {
    MockResponsesConfig::new(alpha)
        .with_model_provider("alpha")
        .with_provider_name("OpenAI")
        .with_model("alpha-model")
        .with_root_config("thread_unload_delay_secs = 0")
        .enable_feature(codex_features::Feature::ApiKeyModelDiscovery)
        .with_provider_config(&format!(
            "env_key = 'PROVIDER_TEST_KEY'\nmodel_catalog_url = '{alpha}/v1/models'"
        ))
        .with_extra_config(&format!(
            r#"
[model_providers.beta]
name = "OpenAI"
base_url = "{beta}/v1"
model_catalog_url = "{beta}/v1/models"
env_key = "PROVIDER_TEST_KEY"
[model_providers.unauthenticated]
name = "OpenAI"
base_url = "{beta}/v1"
env_key = "PROVIDER_TEST_MISSING_KEY"
[model_providers.rejected-auth]
name = "OpenAI"
base_url = "{beta}/v1"
model_catalog_url = "{beta}/v1/rejected-models"
env_key = "PROVIDER_TEST_KEY"
"#
        ))
        .write(home.path())?;
    Ok(())
}

fn turn(thread_id: &str, text: &str) -> TurnStartParams {
    TurnStartParams {
        thread_id: thread_id.into(),
        input: vec![UserInput::Text {
            text: text.into(),
            text_elements: Vec::new(),
        }],
        ..Default::default()
    }
}

async fn switch(
    client: &mut TestAppServer,
    thread_id: &str,
    provider: &str,
    model: Option<&str>,
) -> Result<()> {
    let _: ThreadProviderUpdateResponse = client
        .request(|request_id| ClientRequest::ThreadProviderUpdate {
            request_id,
            params: ThreadProviderUpdateParams {
                thread_id: thread_id.into(),
                model_provider: provider.into(),
                model: model.map(str::to_owned),
            },
        })
        .await?;
    Ok(())
}

async fn rejected(
    client: &mut TestAppServer,
    thread_id: &str,
    provider: &str,
    model: Option<&str>,
) -> Result<String> {
    let id = client
        .send_raw_request(
            "thread/provider/update",
            Some(json!({
                "threadId": thread_id, "modelProvider": provider, "model": model,
            })),
        )
        .await?;
    let error = client
        .read_stream_until_error_message(RequestId::Integer(id))
        .await?
        .error;
    assert_eq!(error.code, -32600);
    Ok(error.message)
}

#[test_case::test_case(false; "ordinary_history")]
#[test_case::test_case(true; "opaque_checkpoint")]
#[tokio::test]
async fn live_migration_preserves_conversation_identity_and_survives_restart_without_old_provider(
    opaque_checkpoint: bool,
) -> Result<()> {
    let alpha = MockServer::start().await;
    let beta = MockServer::start().await;
    catalog(&alpha, "alpha-model").await?;
    catalog(&beta, "beta-model").await?;
    Mock::given(method("GET"))
        .and(path("/v1/rejected-models"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&beta)
        .await;
    let alpha_requests = responses::mount_sse_sequence(
        &alpha,
        vec![
            responses::sse(vec![
                responses::ev_function_call("saved-tool", "unknown_test_tool", "{}"),
                responses::ev_completed("tool-response"),
            ]),
            responses::sse(vec![
                responses::ev_reasoning_item("old-reasoning", &["Old private reasoning"], &[]),
                responses::ev_assistant_message("alpha-answer", "Earlier assistant answer"),
                responses::ev_completed("alpha-answer"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("still-alpha", "Working after rejection"),
                responses::ev_completed("still-alpha"),
            ]),
        ],
    )
    .await;
    let beta_requests = responses::mount_sse_sequence(
        &beta,
        ["beta-answer", "restart-answer"]
            .map(|id| {
                responses::sse(vec![
                    responses::ev_assistant_message(id, "Destination answer"),
                    responses::ev_completed(id),
                ])
            })
            .to_vec(),
    )
    .await;
    let home = TempDir::new()?;
    configure(&home, &alpha.uri(), &beta.uri())?;
    let mut client = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_env_overrides(&[
            ("PROVIDER_TEST_KEY", Some("test-key")),
            ("PROVIDER_TEST_MISSING_KEY", None),
        ])
        .build_initialized()
        .await?;
    let started = client.start_thread(ThreadStartParams::default()).await?;
    let id = started.thread.id.clone();
    let _: codex_app_server_protocol::ThreadSettingsUpdateResponse = client
        .request(|request_id| ClientRequest::ThreadSettingsUpdate {
            request_id,
            params: codex_app_server_protocol::ThreadSettingsUpdateParams {
                thread_id: id.clone(),
                disabled_plugin_ids: Some(vec!["retained-plugin".into()]),
                approval_policy: Some(codex_app_server_protocol::AskForApproval::Never),
                ..Default::default()
            },
        })
        .await?;
    client
        .start_turn_and_wait_for_completion(turn(&id, "Earlier user question"))
        .await?;
    assert!(
        rejected(&mut client, &id, "missing-provider", None)
            .await?
            .contains("provider")
    );
    assert!(
        rejected(&mut client, &id, "beta", Some("unavailable-model"))
            .await?
            .contains("model")
    );
    assert!(
        rejected(&mut client, &id, "unauthenticated", None)
            .await?
            .contains("PROVIDER_TEST_MISSING_KEY")
    );
    assert!(
        rejected(&mut client, &id, "rejected-auth", None)
            .await?
            .contains("sign-in")
    );
    client
        .start_turn_and_wait_for_completion(turn(&id, "Continue on the working provider"))
        .await?;
    assert_eq!(alpha_requests.requests().len(), 3);
    assert!(beta_requests.requests().is_empty());
    if opaque_checkpoint {
        let _: codex_app_server_protocol::ThreadInjectItemsResponse = client.request(|request_id| ClientRequest::ThreadInjectItems {
            request_id,
            params: codex_app_server_protocol::ThreadInjectItemsParams {
                thread_id: id.clone(),
                items: vec![json!({"type": "compaction", "encrypted_content": "old-provider-only-checkpoint"})],
            },
        }).await?;
    }
    switch(
        &mut client,
        &id,
        "beta",
        opaque_checkpoint.then_some("beta-model"),
    )
    .await?;
    let attached: ThreadResumeResponse = client
        .request(|request_id| ClientRequest::ThreadResume {
            request_id,
            params: ThreadResumeParams {
                thread_id: id.clone(),
                ..Default::default()
            },
        })
        .await?;
    assert_eq!(attached.thread.id, id);
    assert_eq!(attached.model_provider, "beta");
    assert_eq!(
        attached.approval_policy,
        codex_app_server_protocol::AskForApproval::Never
    );
    assert_eq!(attached.disabled_plugin_ids, vec!["retained-plugin"]);
    client
        .start_turn_and_wait_for_completion(turn(&id, "Continue on the second provider"))
        .await?;
    let request = beta_requests.single_request();
    assert_eq!(request.body_json()["model"], "beta-model");
    let input = request.input();
    let serialized = serde_json::to_string(&input)?;
    for text in [
        "Earlier user question",
        "Earlier assistant answer",
        "saved-tool",
        "Working after rejection",
    ] {
        assert!(serialized.contains(text), "missing {text}: {serialized}");
    }
    assert!(input.iter().any(|item| item["type"] == "function_call"));
    assert!(
        input
            .iter()
            .any(|item| item["type"] == "function_call_output")
    );
    assert!(!input.iter().any(|item| item["type"] == "reasoning"));
    assert!(!serialized.contains("encrypted_content"));
    assert_eq!(alpha_requests.requests().len(), 3);
    let _: codex_app_server_protocol::ThreadUnsubscribeResponse = client
        .request(|request_id| ClientRequest::ThreadUnsubscribe {
            request_id,
            params: codex_app_server_protocol::ThreadUnsubscribeParams {
                thread_id: id.clone(),
            },
        })
        .await?;
    let closed: codex_app_server_protocol::ThreadClosedNotification =
        client.read_notification("thread/closed").await?;
    assert_eq!(closed.thread_id, id);
    let reloaded: ThreadResumeResponse = client
        .request(|request_id| ClientRequest::ThreadResume {
            request_id,
            params: ThreadResumeParams {
                thread_id: id.clone(),
                ..Default::default()
            },
        })
        .await?;
    assert_eq!(reloaded.thread.id, id);
    assert_eq!(reloaded.model_provider, "beta");
    // The per-chat operation did not change the configured default.
    assert_eq!(
        client
            .start_thread(ThreadStartParams::default())
            .await?
            .model_provider,
        "alpha"
    );
    client.shutdown_gracefully().await?;
    drop(client);
    // Remove the initial provider entirely. Resume must use the effective saved route.
    std::fs::write(
        home.path().join("config.toml"),
        format!(
            r#"
model_provider = "beta"
model = "beta-model"
[features]
api_key_model_discovery = true
[model_providers.beta]
name = "OpenAI"
base_url = "{}/v1"
model_catalog_url = "{}/v1/models"
env_key = "PROVIDER_TEST_KEY"
"#,
            beta.uri(),
            beta.uri()
        ),
    )?;
    let mut restarted = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_env_overrides(&[("PROVIDER_TEST_KEY", Some("test-key"))])
        .build_initialized()
        .await?;
    let resumed: ThreadResumeResponse = restarted
        .request(|request_id| ClientRequest::ThreadResume {
            request_id,
            params: ThreadResumeParams {
                thread_id: id.clone(),
                ..Default::default()
            },
        })
        .await?;
    assert_eq!(resumed.thread.id, id);
    assert_eq!(resumed.model_provider, "beta");
    restarted
        .start_turn_and_wait_for_completion(turn(&id, "Continue after restart"))
        .await?;
    let requests = beta_requests.requests();
    assert_eq!(requests.len(), 2);
    assert!(serde_json::to_string(&requests[1].input())?.contains("Earlier assistant answer"));
    assert!(!serde_json::to_string(&requests[1].input())?.contains("encrypted_content"));
    restarted.shutdown_gracefully().await?;
    Ok(())
}

#[tokio::test]
async fn busy_migration_is_rejected_without_rerouting_the_live_thread() -> Result<()> {
    let (release, gate) = tokio::sync::oneshot::channel();
    let (alpha, _) = start_streaming_sse_server(vec![vec![
        StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![responses::ev_response_created("busy")]),
        },
        StreamingSseChunk {
            gate: Some(gate),
            body: responses::sse(vec![
                responses::ev_assistant_message("busy", "Original provider finished"),
                responses::ev_completed("busy"),
            ]),
        },
    ]])
    .await;
    let beta = MockServer::start().await;
    catalog(&beta, "beta-model").await?;
    let home = TempDir::new()?;
    configure(&home, &alpha.uri(), &beta.uri())?;
    let mut client = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_env_overrides(&[("PROVIDER_TEST_KEY", Some("test-key"))])
        .build_initialized()
        .await?;
    let started = client.start_thread(ThreadStartParams::default()).await?;
    let id = started.thread.id;
    let request_id = client
        .send_turn_start_request(turn(&id, "Wait until released"))
        .await?;
    let _: codex_app_server_protocol::TurnStartResponse = client.read_response(request_id).await?;
    alpha.wait_for_request_count(1).await;
    assert!(
        rejected(&mut client, &id, "beta", None)
            .await?
            .contains("finish its turn")
    );
    assert!(beta.received_requests().await.unwrap().is_empty());
    release.send(()).expect("waiting response");
    client
        .read_stream_until_notification_message("turn/completed")
        .await?;
    let resumed: ThreadResumeResponse = client
        .request(|request_id| ClientRequest::ThreadResume {
            request_id,
            params: ThreadResumeParams {
                thread_id: id.clone(),
                ..Default::default()
            },
        })
        .await?;
    assert_eq!(resumed.model_provider, "alpha");
    assert_eq!(resumed.thread.id, id);
    client.shutdown_gracefully().await?;
    Ok(())
}
