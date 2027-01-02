use super::*;
use dim_agent_runtime::{AgentBuilder, AgentConfig, SessionConfig};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exists_answers_loaded_unloaded_closed_and_deleted() {
    let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/agents-exists")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&directory).unwrap();
    let mut builder = AgentBuilder::new(AgentConfig::default());
    dim_agent_capabilities::defaults::install(&mut builder);
    dim_agent_capabilities::defaults::mock_model_hosts(&mut builder);
    dim_agent_capabilities::defaults::tool_host(
        &mut builder,
        Arc::new(dim_agent_capabilities::defaults::adapters::MockTools),
    );
    let server = crate::serve(
        builder,
        crate::ServerConfig {
            database_path: Some(directory.join("dimcode.sqlite")),
            startup_timeout: Duration::from_secs(30),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let agent = server.agent().unwrap();
    let index = server.root.get::<AgentIndex>().unwrap();
    let exists = |id: String| {
        let index = index.clone();
        async move {
            index
                .exists(SessionRequest { session_id: id })
                .await
                .unwrap()
                .exists
        }
    };

    let unloaded = agent
        .create_session(SessionConfig::default(), Default::default())
        .await
        .unwrap();
    let unloaded_id = unloaded.id().to_owned();
    assert!(exists(unloaded_id.clone()).await);
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if agent
                .get_session(&unloaded_id)
                .unwrap()
                .unload_if_idle()
                .await
                .unwrap()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        exists(unloaded_id.clone()).await,
        "an unloaded Session exists"
    );
    index.delete(&unloaded_id).await.unwrap();
    assert!(
        !exists(unloaded_id).await,
        "a deleted Session does not exist"
    );

    let closed = agent
        .create_session(SessionConfig::default(), Default::default())
        .await
        .unwrap();
    let closed_id = closed.id().to_owned();
    closed.close().await.unwrap();
    assert!(exists(closed_id.clone()).await, "a closed Session exists");
    index.delete(&closed_id).await.unwrap();
    assert!(!exists(closed_id).await, "a deleted Session does not exist");
    server.shutdown();
    server.join().await.unwrap();
}

#[test]
fn a_routed_call_during_an_index_replacement_is_transient() {
    use serde_json::json;
    let error = super::index_reloading();
    let value = json!(error);
    assert_eq!(value["code"], "session_reloading", "{value}");
    assert!(error.retryable(), "{value}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn launch_id_is_idempotent_and_survives_deletion() {
    launch_lifecycle(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL database via DIM_TEST_POSTGRES_URL_FILE"]
async fn postgres_launch_id_is_idempotent_and_survives_deletion() {
    let file = std::env::var_os("DIM_TEST_POSTGRES_URL_FILE").expect("DIM_TEST_POSTGRES_URL_FILE");
    launch_lifecycle(Some(file.into())).await;
}

async fn launch_lifecycle(postgres: Option<std::path::PathBuf>) {
    use crate::agents::tests::{builder, call, lookup, stored_input};
    use dim_agent_runtime::{Feature, PartScope};

    let home = tempfile::tempdir().unwrap();
    let directory = home.path();
    let config = |generation: u32| crate::ServerConfig {
        database_path: Some(directory.join(if postgres.is_some() {
            format!("local-{generation}.sqlite")
        } else {
            "dimcode.sqlite".into()
        })),
        session_postgres_url_file: postgres.clone(),
        startup_timeout: Duration::from_secs(30),
        ..Default::default()
    };
    let mut first_builder = builder();
    let failed_session = Arc::new(std::sync::OnceLock::new());
    let reject_first = failed_session.clone();
    first_builder.require_feature(Feature::new("TestLaunchRecovery").when(
        PartScope::Session,
        "TestLaunchRecoverySession",
        move |mount| {
            if reject_first.set(mount.session_id.to_owned()).is_ok() {
                return Err(rutis::host::ErrorKind::PluginFailed(
                    "launch fixture refused publication".into(),
                )
                .into());
            }
            Ok(None)
        },
    ));
    let server = crate::serve(first_builder, config(1)).await.unwrap();
    let index = server.root.get::<AgentIndex>().unwrap();
    let default_agent = index.default_agent_id().to_owned();
    let key = format!("workflow:{}:stage", uuid::Uuid::new_v4());
    let request = || LaunchRequest {
        launch_id: Some(key.clone()),
        agent: None,
        cwd: directory.to_string_lossy().into_owned(),
        model: None,
        reasoning_effort: None,
        policy: None,
        starter: None,
        origin: None,
        title: None,
        tools: None,
        skills: None,
        worktree: None,
    };
    let mut incomplete = request();
    incomplete.title = Some("unpublished".into());
    assert!(
        index
            .reserve_launch_key(key.clone(), launch_fingerprint(&incomplete).unwrap(), 0)
            .await
            .unwrap()
            .is_none()
    );
    let failed = index.launch(incomplete).await.unwrap_err();
    assert!(matches!(failed, SessionsError::Failed { .. }), "{failed:?}");
    assert!(
        !index
            .exists(SessionRequest {
                session_id: failed_session
                    .get()
                    .expect("failed after Session creation")
                    .clone(),
            })
            .await
            .unwrap()
            .exists
    );
    let first = index.launch(request()).await.unwrap();
    let second = index.launch(request()).await.unwrap();
    assert_eq!(first.session_id, second.session_id);
    assert_eq!(first.policy, second.policy);

    let mut changed = request();
    changed.cwd = std::env::temp_dir().to_string_lossy().into_owned();
    assert!(matches!(
        index.launch(changed).await,
        Err(SessionsError::Rejected { .. })
    ));

    let host = index.host(None).unwrap();
    let member_config = SessionConfig {
        cwd: directory.to_string_lossy().into_owned(),
        system_prompt: "test\0prompt".into(),
        collaboration_role: dim_agent_runtime::CollaborationRole::Member,
        ..Default::default()
    };
    let member_state = index.family_state(&first.session_id).await.unwrap();
    let member = index
        .create_session(
            &host,
            member_config,
            PROTOCOL_VERSION,
            Some(crate::agents::MemberEnvironment {
                leader: first.session_id.clone(),
                state: member_state,
            }),
            SessionOrigin::Internal,
            None,
        )
        .await
        .unwrap()
        .id()
        .to_owned();
    drop(host);
    call(&server.root, "call", stored_input(&first.session_id)).await;
    let accepted = call(&server.root, "call", lookup(&first.session_id)).await;
    assert!(
        accepted["value"]["data"]["submission_id"].is_string(),
        "{accepted}"
    );
    drop(index);
    server.shutdown();
    server.join().await.unwrap();

    let server = crate::serve(builder(), config(2)).await.unwrap();
    let index = server.root.get::<AgentIndex>().unwrap();
    assert_eq!(index.default_agent_id(), default_agent);
    let stored = |id: &str| SessionRequest {
        session_id: id.to_owned(),
    };
    assert!(
        index
            .exists(stored(&first.session_id))
            .await
            .unwrap()
            .exists
    );
    assert!(index.exists(stored(&member)).await.unwrap().exists);
    assert_eq!(
        index.launch(request()).await.unwrap().session_id,
        first.session_id
    );
    assert_eq!(
        call(&server.root, "call", lookup(&first.session_id)).await,
        accepted
    );
    assert!(index.delete(&first.session_id).await.unwrap());
    assert!(
        !index
            .exists(stored(&first.session_id))
            .await
            .unwrap()
            .exists
    );
    assert!(!index.exists(stored(&member)).await.unwrap().exists);
    let after_delete = index.launch(request()).await;
    assert!(
        matches!(after_delete, Err(SessionsError::SessionClosed { .. })),
        "{after_delete:?}"
    );

    drop(index);
    server.shutdown();
    server.join().await.unwrap();
    let server = crate::serve(builder(), config(3)).await.unwrap();
    let index = server.root.get::<AgentIndex>().unwrap();
    let restarted = index.launch(request()).await;
    assert!(
        matches!(restarted, Err(SessionsError::SessionClosed { .. })),
        "{restarted:?}"
    );
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launch_without_a_starter_is_read_only_unless_it_requests_a_policy() {
    use crate::agents::sessions::LaunchRequest;
    use dim_agent_types::{PermissionPolicy, PermissionPreset};

    let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/agents-launch-policy")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&directory).unwrap();
    let mut builder = AgentBuilder::new(AgentConfig::default());
    dim_agent_capabilities::defaults::install(&mut builder);
    dim_agent_capabilities::defaults::mock_model_hosts(&mut builder);
    dim_agent_capabilities::defaults::tool_host(
        &mut builder,
        Arc::new(dim_agent_capabilities::defaults::adapters::MockTools),
    );
    let defaults = SessionConfig {
        permission_policy: PermissionPolicy {
            preset: PermissionPreset::WorkspaceWrite,
            ..PermissionPolicy::default()
        },
        ..SessionConfig::default()
    };
    let server = crate::serve(
        builder,
        crate::ServerConfig {
            database_path: Some(directory.join("dimcode.sqlite")),
            session_defaults: defaults.clone(),
            startup_timeout: Duration::from_secs(30),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let index = server.root.get::<AgentIndex>().unwrap();
    let request = |launch_id: &str, policy: Option<PermissionPolicy>| LaunchRequest {
        launch_id: Some(launch_id.into()),
        agent: None,
        cwd: directory.to_string_lossy().into_owned(),
        model: None,
        reasoning_effort: None,
        policy,
        starter: None,
        origin: None,
        title: None,
        tools: None,
        skills: None,
        worktree: None,
    };

    let launched = index
        .launch(request("workflow:default", None))
        .await
        .unwrap();
    assert_eq!(
        launched.policy,
        PermissionPolicy::default(),
        "a launch that names neither a starter nor a policy is read-only"
    );

    let wider = PermissionPolicy {
        preset: PermissionPreset::FullAccess,
        ..PermissionPolicy::default()
    };
    let capped = index
        .launch(request("workflow:capped", Some(wider)))
        .await
        .unwrap();
    assert_eq!(
        capped.policy, defaults.permission_policy,
        "the host Session default still caps a wider request"
    );

    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn launch_id_reclaims_a_stale_reservation() {
    use crate::agents::sessions::{LaunchRequest, launch_fingerprint};

    let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/agents-launch-stale")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&directory).unwrap();
    let mut builder = AgentBuilder::new(AgentConfig::default());
    dim_agent_capabilities::defaults::install(&mut builder);
    dim_agent_capabilities::defaults::mock_model_hosts(&mut builder);
    dim_agent_capabilities::defaults::tool_host(
        &mut builder,
        Arc::new(dim_agent_capabilities::defaults::adapters::MockTools),
    );
    let server = crate::serve(
        builder,
        crate::ServerConfig {
            database_path: Some(directory.join("dimcode.sqlite")),
            startup_timeout: Duration::from_secs(30),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let index = server.root.get::<AgentIndex>().unwrap();
    let request = LaunchRequest {
        launch_id: Some("workflow:stale:stage".into()),
        agent: None,
        cwd: directory.to_string_lossy().into_owned(),
        model: None,
        reasoning_effort: None,
        policy: None,
        starter: None,
        origin: None,
        title: None,
        tools: None,
        skills: None,
        worktree: None,
    };
    let fingerprint = launch_fingerprint(&request).unwrap();
    let key = request.launch_id.clone().unwrap();
    assert!(
        index
            .reserve_launch_key(key, fingerprint, 0)
            .await
            .unwrap()
            .is_none()
    );
    let launched = index.launch(request).await.unwrap();
    assert!(!launched.session_id.is_empty());
    server.shutdown();
    server.join().await.unwrap();
}

#[test]
fn an_omitted_tool_or_skill_list_keeps_the_stored_fingerprint() {
    use crate::agents::sessions::{LaunchRequest, launch_fingerprint};

    let request = LaunchRequest {
        launch_id: Some("workflow:stage".into()),
        agent: None,
        cwd: "/work".into(),
        model: None,
        reasoning_effort: None,
        policy: None,
        starter: None,
        origin: None,
        title: None,
        tools: None,
        skills: None,
        worktree: None,
    };
    let stored = r#"{"agent":null,"cwd":"/work","model":null,"policy":null,"starter":null,"origin":null,"title":null,"worktree":null}"#;
    assert_eq!(launch_fingerprint(&request).unwrap(), stored);

    let tools = LaunchRequest {
        tools: Some(vec!["exec".into()]),
        ..request.clone()
    };
    let skills = LaunchRequest {
        skills: Some(vec!["review".into()]),
        ..request.clone()
    };
    let effort = LaunchRequest {
        reasoning_effort: Some("high".into()),
        ..request.clone()
    };
    assert_ne!(launch_fingerprint(&effort).unwrap(), stored);
    assert_ne!(launch_fingerprint(&tools).unwrap(), stored);
    assert_ne!(launch_fingerprint(&skills).unwrap(), stored);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_resolution_does_not_consume_the_launch_id() {
    use crate::agents::sessions::LaunchRequest;

    let directory = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/agents-launch-retry")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&directory).unwrap();
    let mut builder = AgentBuilder::new(AgentConfig::default());
    dim_agent_capabilities::defaults::install(&mut builder);
    dim_agent_capabilities::defaults::mock_model_hosts(&mut builder);
    dim_agent_capabilities::defaults::tool_host(
        &mut builder,
        Arc::new(dim_agent_capabilities::defaults::adapters::MockTools),
    );
    let server = crate::serve(
        builder,
        crate::ServerConfig {
            database_path: Some(directory.join("dimcode.sqlite")),
            startup_timeout: Duration::from_secs(30),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let index = server.root.get::<AgentIndex>().unwrap();
    let request = LaunchRequest {
        launch_id: Some("workflow:retry:stage".into()),
        agent: Some("no-such-agent".into()),
        cwd: directory.to_string_lossy().into_owned(),
        model: None,
        reasoning_effort: None,
        policy: None,
        starter: None,
        origin: None,
        title: None,
        tools: None,
        skills: None,
        worktree: None,
    };
    assert!(index.launch(request).await.is_err());

    let request = LaunchRequest {
        launch_id: Some("workflow:retry:stage".into()),
        agent: None,
        cwd: directory.to_string_lossy().into_owned(),
        model: None,
        reasoning_effort: None,
        policy: None,
        starter: None,
        origin: None,
        title: None,
        tools: None,
        skills: None,
        worktree: None,
    };
    let launched = index.launch(request).await.unwrap();
    assert!(!launched.session_id.is_empty());
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sessions_face_matches_its_typed_rust_binding() {
    use rutis_bridge::session::call_service;
    use serde_json::{Value, json};

    let directory = tempfile::tempdir().unwrap();
    let mut builder = AgentBuilder::new(AgentConfig::default());
    dim_agent_capabilities::defaults::install(&mut builder);
    dim_agent_capabilities::defaults::mock_model_hosts(&mut builder);
    dim_agent_capabilities::defaults::tool_host(
        &mut builder,
        Arc::new(dim_agent_capabilities::defaults::adapters::MockTools),
    );
    let server = crate::serve(
        builder,
        crate::ServerConfig {
            database_path: Some(directory.path().join("dimcode.sqlite")),
            startup_timeout: Duration::from_secs(30),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let sessions = server.root.get::<Sessions>().unwrap();
    let binding_defaults = sessions
        .permission_defaults(dim_agent_capabilities::Empty {})
        .await;
    let wire_defaults: Value =
        call_service(&server.root, "sessions", "permissionDefaults", (json!({}),))
            .await
            .unwrap();
    assert_eq!(
        serde_json::to_value(binding_defaults.unwrap()).unwrap(),
        wire_defaults
    );

    let launched = sessions
        .launch(LaunchRequest {
            launch_id: None,
            agent: None,
            cwd: directory.path().to_string_lossy().into_owned(),
            model: None,
            reasoning_effort: None,
            policy: None,
            starter: None,
            origin: None,
            title: None,
            tools: None,
            skills: None,
            worktree: None,
        })
        .await
        .unwrap();

    let binding_exists = sessions
        .exists(SessionRequest {
            session_id: launched.session_id.clone(),
        })
        .await;
    let wire_exists: Value = call_service(
        &server.root,
        "sessions",
        "exists",
        (json!({"sessionId": launched.session_id}),),
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::to_value(binding_exists.unwrap()).unwrap(),
        wire_exists
    );

    let binding_validate = sessions
        .validate_launch_model(LaunchModelRequest {
            cwd: directory.path().to_string_lossy().into_owned(),
            agent: None,
            model: None,
            reasoning_effort: None,
        })
        .await;
    let wire_validate = call_service::<()>(
        &server.root,
        "sessions",
        "validateLaunchModel",
        (json!({"cwd": directory.path().to_string_lossy()}),),
    )
    .await
    .unwrap_err();
    let binding_validate = binding_validate.unwrap_err();
    assert_eq!(
        serde_json::to_value(&binding_validate).unwrap(),
        wire_validate.data().unwrap()
    );
    assert!(matches!(binding_validate, SessionsError::Rejected { .. }));

    let binding_seq = sessions
        .call(CallRequest::line(
            &launched.session_id,
            "main",
            "timeline",
            "sequence",
            vec![],
        ))
        .await;
    let wire_seq: Value = call_service(
        &server.root,
        "sessions",
        "call",
        (json!({
            "sessionId": launched.session_id,
            "lineId": "main",
            "service": "timeline",
            "method": "sequence",
        }),),
    )
    .await
    .unwrap();
    let binding_seq = binding_seq.unwrap().expect("a routed sequence");
    assert_eq!(binding_seq, wire_seq);
    assert!(binding_seq.is_u64());

    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let refused = sessions
        .call(
            CallRequest::line(
                &launched.session_id,
                "main",
                "timelineContext",
                "input",
                vec![json!({"mode":"append","blocks":[{"type":"raw","text":"late"}]})],
            )
            .with_caller(cancelled),
        )
        .await;
    assert!(
        matches!(refused, Err(SessionsError::SessionReloading { .. })),
        "a cancelled caller row cannot write an input: {refused:?}"
    );

    let missing = sessions
        .call(CallRequest::line(
            "missing",
            "main",
            "timeline",
            "sequence",
            vec![],
        ))
        .await;
    let wire_missing = call_service::<Value>(
        &server.root,
        "sessions",
        "call",
        (json!({
            "sessionId": "missing",
            "lineId": "main",
            "service": "timeline",
            "method": "sequence",
        }),),
    )
    .await
    .unwrap_err();
    let missing = missing.unwrap_err();
    assert_eq!(
        serde_json::to_value(&missing).unwrap(),
        wire_missing.data().unwrap()
    );
    assert!(matches!(missing, SessionsError::NoSession { .. }));

    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_launch_prefers_its_request_then_the_profile_selection() {
    use crate::agents::AgentProfile;

    let profile = |name: &str, skills| AgentProfile {
        name: name.into(),
        description: String::new(),
        system_prompt: String::new(),
        tools: None,
        skills,
        model: None,
    };
    for default in [Some(Vec::new()), Some(vec!["host-default".into()])] {
        let home = tempfile::tempdir().unwrap();
        let server = crate::serve(
            crate::agents::tests::builder(),
            crate::ServerConfig {
                database_path: Some(home.path().join("dimcode.sqlite")),
                session_defaults: dim_agent_runtime::SessionConfig {
                    skills: default,
                    ..Default::default()
                },
                startup_timeout: Duration::from_secs(30),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let index = server.root.get::<AgentIndex>().unwrap();
        let docs = index
            .create(
                uuid::Uuid::new_v4(),
                Some(profile("docs", Some(vec!["docs-style".into()]))),
                None,
            )
            .await
            .unwrap()
            .agent_id
            .clone();
        let empty = index
            .create(
                uuid::Uuid::new_v4(),
                Some(profile("empty", Some(Vec::new()))),
                None,
            )
            .await
            .unwrap()
            .agent_id
            .clone();
        let cwd = home.path().to_string_lossy().into_owned();
        let request = |agent: Option<String>, skills: Option<Vec<String>>| LaunchRequest {
            launch_id: None,
            agent,
            cwd: cwd.clone(),
            model: None,
            reasoning_effort: None,
            policy: None,
            starter: None,
            origin: None,
            title: None,
            tools: None,
            skills,
            worktree: None,
        };
        let launched = async |agent: Option<String>, skills: Option<Vec<String>>| {
            let launched = index.launch(request(agent, skills)).await.unwrap();
            index
                .acquire(&launched.session_id)
                .await
                .unwrap()
                .session
                .config()
                .skills
                .clone()
        };
        assert_eq!(
            launched(Some(docs.clone()), Some(vec!["release-ops".into()])).await,
            Some(vec!["release-ops".into()])
        );
        assert_eq!(
            launched(Some(docs.clone()), Some(Vec::new())).await,
            Some(Vec::new())
        );
        assert_eq!(
            launched(Some(docs), None).await,
            Some(vec!["docs-style".into()])
        );
        assert_eq!(launched(Some(empty), None).await, Some(Vec::new()));
        assert_eq!(launched(None, None).await, None);
        server.shutdown();
        server.join().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_result_reads_live_unloaded_closed_and_matches_wire_parity() {
    use dim_agent_types::{
        ContentBlock, EventDraft, EventKind, InputConsumedData, InputDeletedData, InputMessageData,
        ModelFailure, ModelFailureKind, ModelOutputEndData, ModelOutputOutcome, TurnEndData,
        TurnOutcome, TurnStartData, UserInput,
    };
    use rutis_bridge::session::call_service;
    use serde_json::{Value, json};

    let home = tempfile::tempdir().unwrap();
    let db_path = home.path().join("dimcode.sqlite");
    let mut builder = AgentBuilder::new(AgentConfig::default());
    dim_agent_capabilities::defaults::install(&mut builder);
    dim_agent_capabilities::defaults::mock_model_hosts(&mut builder);
    dim_agent_capabilities::defaults::tool_host(
        &mut builder,
        Arc::new(dim_agent_capabilities::defaults::adapters::MockTools),
    );
    let server = crate::serve(
        builder,
        crate::ServerConfig {
            database_path: Some(db_path.clone()),
            startup_timeout: Duration::from_secs(30),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let agent = server.agent().unwrap();
    let index = server.root.get::<AgentIndex>().unwrap();
    let sessions = server.root.get::<Sessions>().unwrap();

    let assert_ok_parity = |sid: String, branch: String, input: String| {
        let sessions = sessions.clone();
        let root = server.root.clone();
        async move {
            let native = sessions
                .input_result(InputResultRequest {
                    session_id: sid.clone(),
                    branch_id: branch.clone(),
                    input_id: input.clone(),
                })
                .await
                .unwrap();
            let wire: Value = call_service(
                &root,
                "sessions",
                "inputResult",
                (json!({
                    "sessionId": sid,
                    "branchId": branch,
                    "inputId": input,
                }),),
            )
            .await
            .unwrap();
            assert_eq!(serde_json::to_value(&native).unwrap(), wire);
            native
        }
    };
    let assert_err_parity = |sid: String, branch: String, input: String| {
        let sessions = sessions.clone();
        let root = server.root.clone();
        async move {
            let native = sessions
                .input_result(InputResultRequest {
                    session_id: sid.clone(),
                    branch_id: branch.clone(),
                    input_id: input.clone(),
                })
                .await
                .unwrap_err();
            let wire = call_service::<Value>(
                &root,
                "sessions",
                "inputResult",
                (json!({
                    "sessionId": sid,
                    "branchId": branch,
                    "inputId": input,
                }),),
            )
            .await
            .unwrap_err();
            assert_eq!(serde_json::to_value(&native).unwrap(), wire.data().unwrap());
            native
        }
    };

    let launched = sessions
        .launch(LaunchRequest {
            launch_id: None,
            agent: None,
            cwd: home.path().to_string_lossy().into_owned(),
            model: None,
            reasoning_effort: None,
            policy: None,
            starter: None,
            origin: None,
            title: None,
            tools: None,
            skills: None,
            worktree: None,
        })
        .await
        .unwrap();
    let sid = launched.session_id;
    let session = agent.get_session(&sid).unwrap();
    let line = session.line("main").unwrap();
    let timeline = line.timeline();

    let make_msg = |text: &str| {
        EventDraft::from(EventKind::InputMessage(InputMessageData {
            mode: Some(dim_agent_types::InputMode::Append),
            user: Some(UserInput {
                content: vec![ContentBlock::Text { text: text.into() }],
            }),
            ..Default::default()
        }))
    };

    let empty_err = assert_err_parity(sid.clone(), "main".into(), String::new()).await;
    assert!(matches!(empty_err, SessionsError::Rejected { .. }));

    let missing_input = assert_err_parity(sid.clone(), "main".into(), "no-such-input".into()).await;
    assert!(matches!(missing_input, SessionsError::Rejected { .. }));

    let missing_live =
        assert_err_parity(sid.clone(), "missing-branch".into(), "any-input".into()).await;
    assert!(matches!(missing_live, SessionsError::BranchMissing { .. }));

    let withdrawn_msg = timeline.append(make_msg("withdraw me")).unwrap();
    let withdrawn_del = timeline
        .append(EventDraft::from(EventKind::InputDeleted(
            InputDeletedData {
                input_id: withdrawn_msg.id.clone(),
            },
        )))
        .unwrap();
    timeline.published(withdrawn_del.sequence).await.unwrap();
    let withdrawn_reply =
        assert_ok_parity(sid.clone(), "main".into(), withdrawn_msg.id.clone()).await;
    assert_eq!(
        withdrawn_reply,
        InputResultReply::Withdrawn {
            input_id: withdrawn_msg.id.clone(),
            at: withdrawn_del.create_at,
        }
    );

    let orig_msg = timeline.append(make_msg("original")).unwrap();
    let replace_batch = timeline
        .append_batch(vec![
            make_msg("replacement"),
            EventDraft::from(EventKind::InputDeleted(InputDeletedData {
                input_id: orig_msg.id.clone(),
            })),
        ])
        .unwrap();
    let replaced_id = replace_batch[0].id.clone();
    timeline
        .published(replace_batch.last().unwrap().sequence)
        .await
        .unwrap();

    let queued_reply = assert_ok_parity(sid.clone(), "main".into(), orig_msg.id.clone()).await;
    assert_eq!(
        queued_reply,
        InputResultReply::Queued {
            input_id: replaced_id.clone(),
        }
    );

    drop(session);
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if agent
                .get_session(&sid)
                .unwrap()
                .unload_if_idle()
                .await
                .unwrap()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(agent.get_session(&sid).is_none());

    let store = server.service::<crate::storage::SessionStore>().unwrap();
    let stored = dim_agent_capabilities::timeline_tree::read::stored_history(
        server.root.clone(),
        dim_agent_runtime::TimelineKey {
            session_id: sid.clone(),
            branch_id: "main".into(),
        },
        store.timeline_store(),
    )
    .await
    .unwrap();

    let running_batch = stored
        .append_batch(vec![
            EventDraft::from(EventKind::TurnStart(TurnStartData {
                turn_id: "turn-ok".into(),
            })),
            EventDraft::from(EventKind::InputConsumed(InputConsumedData {
                input_id: replaced_id.clone(),
            })),
        ])
        .unwrap();
    stored
        .published(running_batch.last().unwrap().sequence)
        .await
        .unwrap();
    let running_reply = assert_ok_parity(sid.clone(), "main".into(), orig_msg.id.clone()).await;
    assert_eq!(
        running_reply,
        InputResultReply::Running {
            input_id: replaced_id.clone(),
            turn_id: "turn-ok".into(),
        }
    );

    let completed_end = stored
        .append(EventDraft::from(EventKind::TurnEnd(TurnEndData {
            turn_id: "turn-ok".into(),
            outcome: TurnOutcome::Completed {
                reason: "end_turn".into(),
            },
        })))
        .unwrap();
    stored.published(completed_end.sequence).await.unwrap();

    let fail_msg = stored.append(make_msg("fail matched")).unwrap();
    let fail_batch = stored
        .append_batch(vec![
            EventDraft::from(EventKind::TurnStart(TurnStartData {
                turn_id: "turn-fail".into(),
            })),
            EventDraft::from(EventKind::InputConsumed(InputConsumedData {
                input_id: fail_msg.id.clone(),
            })),
            EventDraft::from(EventKind::ModelOutputEnd(ModelOutputEndData {
                turn_id: "turn-fail".into(),
                request_id: "req-fail".into(),
                outcome: ModelOutputOutcome::Failed {
                    error: "quota hit".into(),
                    budget: None,
                    failure: Some(Box::new(ModelFailure {
                        kind: ModelFailureKind::QuotaExhausted,
                        status: None,
                        provider_code: None,
                        request_id: None,
                        reason: Some("quota hit".into()),
                        cause: Vec::new(),
                        attempts: 1,
                        waited_ms: 0,
                        retry_after_ms: None,
                        retry_forbidden: true,
                        retried: false,
                        thinking_part_id: None,
                    })),
                    presentation: None,
                },
            })),
            EventDraft::from(EventKind::TurnEnd(TurnEndData {
                turn_id: "turn-fail".into(),
                outcome: TurnOutcome::Failed {
                    error: "quota hit".into(),
                },
            })),
        ])
        .unwrap();
    let fail_end = fail_batch.last().unwrap().clone();
    stored.published(fail_end.sequence).await.unwrap();

    let mismatch_msg = stored.append(make_msg("fail mismatched")).unwrap();
    let mismatch_batch = stored
        .append_batch(vec![
            EventDraft::from(EventKind::TurnStart(TurnStartData {
                turn_id: "turn-mismatch".into(),
            })),
            EventDraft::from(EventKind::InputConsumed(InputConsumedData {
                input_id: mismatch_msg.id.clone(),
            })),
            EventDraft::from(EventKind::ModelOutputEnd(ModelOutputEndData {
                turn_id: "turn-mismatch".into(),
                request_id: "req-mismatch".into(),
                outcome: ModelOutputOutcome::Failed {
                    error: "other error".into(),
                    budget: None,
                    failure: Some(Box::new(ModelFailure {
                        kind: ModelFailureKind::AuthRejected,
                        status: None,
                        provider_code: None,
                        request_id: None,
                        reason: Some("other error".into()),
                        cause: Vec::new(),
                        attempts: 1,
                        waited_ms: 0,
                        retry_after_ms: None,
                        retry_forbidden: true,
                        retried: false,
                        thinking_part_id: None,
                    })),
                    presentation: None,
                },
            })),
            EventDraft::from(EventKind::TurnEnd(TurnEndData {
                turn_id: "turn-mismatch".into(),
                outcome: TurnOutcome::Failed {
                    error: "different turn error".into(),
                },
            })),
        ])
        .unwrap();
    let mismatch_end = mismatch_batch.last().unwrap().clone();
    stored.published(mismatch_end.sequence).await.unwrap();
    drop(stored);

    let ended_reply = InputResultReply::Ended {
        input_id: replaced_id.clone(),
        turn_id: "turn-ok".into(),
        at: completed_end.create_at,
        outcome: TurnOutcome::Completed {
            reason: "end_turn".into(),
        },
        failure_kind: None,
    };
    let failed_reply = InputResultReply::Ended {
        input_id: fail_msg.id.clone(),
        turn_id: "turn-fail".into(),
        at: fail_end.create_at,
        outcome: TurnOutcome::Failed {
            error: "quota hit".into(),
        },
        failure_kind: Some(ModelFailureKind::QuotaExhausted),
    };
    let mismatch_reply = InputResultReply::Ended {
        input_id: mismatch_msg.id.clone(),
        turn_id: "turn-mismatch".into(),
        at: mismatch_end.create_at,
        outcome: TurnOutcome::Failed {
            error: "different turn error".into(),
        },
        failure_kind: None,
    };

    assert_eq!(
        assert_ok_parity(sid.clone(), "main".into(), withdrawn_msg.id.clone()).await,
        withdrawn_reply
    );
    assert_eq!(
        assert_ok_parity(sid.clone(), "main".into(), orig_msg.id.clone()).await,
        ended_reply
    );
    assert_eq!(
        assert_ok_parity(sid.clone(), "main".into(), fail_msg.id.clone()).await,
        failed_reply
    );
    assert_eq!(
        assert_ok_parity(sid.clone(), "main".into(), mismatch_msg.id.clone()).await,
        mismatch_reply
    );
    assert!(
        agent.get_session(&sid).is_none(),
        "inputResult must not load an unloaded session"
    );

    let missing_stored =
        assert_err_parity(sid.clone(), "missing-branch".into(), orig_msg.id.clone()).await;
    assert!(matches!(
        missing_stored,
        SessionsError::BranchMissing { .. }
    ));

    let missing_stored_input =
        assert_err_parity(sid.clone(), "main".into(), "no-such-input".into()).await;
    assert!(matches!(
        missing_stored_input,
        SessionsError::Rejected { .. }
    ));

    let reloaded = index.acquire(&sid).await.unwrap();
    assert!(agent.get_session(&sid).is_some());
    assert_eq!(
        assert_ok_parity(sid.clone(), "main".into(), orig_msg.id.clone()).await,
        ended_reply
    );
    assert_eq!(
        assert_ok_parity(sid.clone(), "main".into(), fail_msg.id.clone()).await,
        failed_reply
    );
    assert_eq!(
        assert_ok_parity(sid.clone(), "main".into(), mismatch_msg.id.clone()).await,
        mismatch_reply
    );
    {
        let _held_gate = index.slot(&sid).gate.clone().lock_owned().await;
        let without_gate = tokio::time::timeout(
            Duration::from_secs(5),
            sessions.input_result(InputResultRequest {
                session_id: sid.clone(),
                branch_id: "main".into(),
                input_id: orig_msg.id.clone(),
            }),
        )
        .await
        .expect("inputResult must not wait on slot.gate")
        .unwrap();
        assert_eq!(without_gate, ended_reply);
    }
    drop(reloaded);
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if agent
                .get_session(&sid)
                .unwrap()
                .unload_if_idle()
                .await
                .unwrap()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(agent.get_session(&sid).is_none());

    let closed_session = agent
        .create_session(SessionConfig::default(), Default::default())
        .await
        .unwrap();
    let closed_id = closed_session.id().to_owned();
    let closed_line = closed_session.line("main").unwrap();
    let closed_ev = closed_line
        .timeline()
        .append(make_msg("before-close"))
        .unwrap();
    closed_line
        .timeline()
        .published(closed_ev.sequence)
        .await
        .unwrap();
    index.close_session(&closed_id).await.unwrap();
    let closed_reply =
        assert_ok_parity(closed_id.clone(), "main".into(), closed_ev.id.clone()).await;
    assert_eq!(
        closed_reply,
        InputResultReply::Queued {
            input_id: closed_ev.id.clone(),
        }
    );

    index.delete(&closed_id).await.unwrap();
    let deleted_err = assert_err_parity(closed_id, "main".into(), closed_ev.id.clone()).await;
    assert!(matches!(deleted_err, SessionsError::SessionClosed { .. }));

    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TABLE timeline_events;").unwrap();
    }
    let storage_err = assert_err_parity(sid, "main".into(), orig_msg.id.clone()).await;
    assert!(matches!(storage_err, SessionsError::Failed { .. }));

    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_result_and_turn_get_handle_imported_standalone_and_nested_turns() {
    use dim_agent_types::{
        AgentEvent, EventKind, InputAppliedData, InputConsumedData, InputMessageData, InputMode,
        TurnEndData, TurnOutcome, TurnStartData,
    };
    use rutis_bridge::session::call_service;
    use serde_json::{Value, json};

    let home = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let db_path = home.path().join("dimcode.sqlite");
    let sock_path = home.path().join("native.sock");
    let mut builder = AgentBuilder::new(AgentConfig::default());
    dim_agent_capabilities::defaults::install(&mut builder);
    dim_agent_capabilities::defaults::mock_model_hosts(&mut builder);
    dim_agent_capabilities::defaults::tool_host(
        &mut builder,
        Arc::new(dim_agent_capabilities::defaults::adapters::MockTools),
    );
    let server = crate::serve(
        builder,
        crate::ServerConfig {
            database_path: Some(db_path.clone()),
            unix_path: Some(sock_path.clone()),
            startup_timeout: Duration::from_secs(30),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let sessions = server.root.get::<Sessions>().unwrap();
    let mut client = dim_client::Client::connect(&dim_client::ConnectionConfig {
        endpoint: sock_path,
        server: dim_client::Server {
            program: std::env::current_exe().unwrap(),
            embedded: false,
        },
        profile: None,
        client_kind: "cli",
        client_name: "input-result-import-test",
        protocol_version: 4,
    })
    .await
    .unwrap();

    let mk = |id: &str, sequence: u64, parent_call_id: Option<&str>, kind: EventKind| AgentEvent {
        id: id.into(),
        sequence,
        create_at: 1_700_000_000_000 + sequence * 1000,
        tags: None,
        parent_call_id: parent_call_id.map(str::to_owned),
        kind,
    };

    let archive = dim_agent_types::PortableSessionArchive {
        format_version: 1,
        title: Some("imported".into()),
        source_session_id: None,
        source_branch_id: None,
        cut_seq: None,
        exported_at_ms: None,
        events: vec![
            mk(
                "imp-append-before",
                1,
                None,
                EventKind::InputMessage(InputMessageData::text(
                    "standalone",
                    Some(InputMode::Append),
                )),
            ),
            mk(
                "imp-append-before-app",
                2,
                None,
                EventKind::InputApplied(InputAppliedData {
                    input_id: "imp-append-before".into(),
                    mode: Some(InputMode::Append),
                }),
            ),
            mk(
                "imp-append-before-con",
                3,
                None,
                EventKind::InputConsumed(InputConsumedData {
                    input_id: "imp-append-before".into(),
                }),
            ),
            mk(
                "imp-nested-start",
                4,
                Some("call-nested"),
                EventKind::TurnStart(TurnStartData {
                    turn_id: "turn-nested".into(),
                }),
            ),
            mk(
                "imp-nested-msg",
                5,
                Some("call-nested"),
                EventKind::InputMessage(InputMessageData::text("nested", Some(InputMode::Queue))),
            ),
            mk(
                "imp-nested-con",
                6,
                Some("call-nested"),
                EventKind::InputConsumed(InputConsumedData {
                    input_id: "imp-nested-msg".into(),
                }),
            ),
            mk(
                "imp-nested-end",
                7,
                Some("call-nested"),
                EventKind::TurnEnd(TurnEndData {
                    turn_id: "turn-nested".into(),
                    outcome: TurnOutcome::Completed {
                        reason: "end_turn".into(),
                    },
                }),
            ),
            mk(
                "imp-append-between",
                8,
                None,
                EventKind::InputMessage(InputMessageData::text(
                    "standalone-after-nested",
                    Some(InputMode::Append),
                )),
            ),
            mk(
                "imp-append-between-app",
                9,
                None,
                EventKind::InputApplied(InputAppliedData {
                    input_id: "imp-append-between".into(),
                    mode: Some(InputMode::Append),
                }),
            ),
            mk(
                "imp-append-between-con",
                10,
                None,
                EventKind::InputConsumed(InputConsumedData {
                    input_id: "imp-append-between".into(),
                }),
            ),
            mk(
                "imp-follow-start",
                11,
                None,
                EventKind::TurnStart(TurnStartData {
                    turn_id: "turn-following".into(),
                }),
            ),
            mk(
                "imp-follow-msg",
                12,
                None,
                EventKind::InputMessage(InputMessageData::text(
                    "following",
                    Some(InputMode::Queue),
                )),
            ),
            mk(
                "imp-follow-con",
                13,
                None,
                EventKind::InputConsumed(InputConsumedData {
                    input_id: "imp-follow-msg".into(),
                }),
            ),
            mk(
                "imp-follow-end",
                14,
                None,
                EventKind::TurnEnd(TurnEndData {
                    turn_id: "turn-following".into(),
                    outcome: TurnOutcome::Completed {
                        reason: "end_turn".into(),
                    },
                }),
            ),
        ],
    };

    let imported: Value = client
        .typed(
            "session.import",
            json!({
                "cwd": home.path(),
                "archive": archive,
            }),
        )
        .await
        .unwrap();
    let sid = imported["sessionId"].as_str().unwrap().to_owned();

    let assert_ok = |input_id: &str| {
        let sessions = sessions.clone();
        let root = server.root.clone();
        let sid = sid.clone();
        let input_id = input_id.to_owned();
        async move {
            let native = sessions
                .input_result(InputResultRequest {
                    session_id: sid.clone(),
                    branch_id: "main".into(),
                    input_id: input_id.clone(),
                })
                .await
                .unwrap();
            let wire: Value = call_service(
                &root,
                "sessions",
                "inputResult",
                (json!({
                    "sessionId": sid,
                    "branchId": "main",
                    "inputId": input_id,
                }),),
            )
            .await
            .unwrap();
            assert_eq!(serde_json::to_value(&native).unwrap(), wire);
            native
        }
    };
    let assert_err = |input_id: &str| {
        let sessions = sessions.clone();
        let root = server.root.clone();
        let sid = sid.clone();
        let input_id = input_id.to_owned();
        async move {
            let native = sessions
                .input_result(InputResultRequest {
                    session_id: sid.clone(),
                    branch_id: "main".into(),
                    input_id: input_id.clone(),
                })
                .await
                .unwrap_err();
            let wire = call_service::<Value>(
                &root,
                "sessions",
                "inputResult",
                (json!({
                    "sessionId": sid,
                    "branchId": "main",
                    "inputId": input_id,
                }),),
            )
            .await
            .unwrap_err();
            assert_eq!(serde_json::to_value(&native).unwrap(), wire.data().unwrap());
            native
        }
    };

    let before_err = assert_err("imp-append-before").await;
    assert!(
        matches!(before_err, SessionsError::Rejected { ref message } if message.contains("not consumed within a turn")),
        "standalone append before any turn must be rejected: {before_err:?}"
    );
    let between_err = assert_err("imp-append-between").await;
    assert!(
        matches!(between_err, SessionsError::Rejected { ref message } if message.contains("not consumed within a turn")),
        "standalone append after an ended turn must be rejected: {between_err:?}"
    );

    assert_eq!(
        assert_ok("imp-nested-msg").await,
        InputResultReply::Ended {
            input_id: "imp-nested-msg".into(),
            turn_id: "turn-nested".into(),
            at: 1_700_000_007_000,
            outcome: TurnOutcome::Completed {
                reason: "end_turn".into(),
            },
            failure_kind: None,
        }
    );
    assert_eq!(
        assert_ok("imp-follow-msg").await,
        InputResultReply::Ended {
            input_id: "imp-follow-msg".into(),
            turn_id: "turn-following".into(),
            at: 1_700_000_014_000,
            outcome: TurnOutcome::Completed {
                reason: "end_turn".into(),
            },
            failure_kind: None,
        }
    );

    client
        .rpc("session.attach", json!({"sessionId": sid}))
        .await
        .unwrap();
    let by_input: Value = client
        .typed(
            "session.turn.get",
            json!({"sessionId": sid, "branchId": "main", "inputId": "imp-nested-msg"}),
        )
        .await
        .unwrap();
    let by_turn: Value = client
        .typed(
            "session.turn.get",
            json!({"sessionId": sid, "branchId": "main", "turnId": "turn-nested"}),
        )
        .await
        .unwrap();
    assert_eq!(by_input["turn"]["turnId"], "turn-nested", "{by_input}");
    assert_eq!(by_input["turn"]["ended"], true, "{by_input}");
    assert_eq!(by_input["turn"]["sequence"], 7, "{by_input}");
    assert_eq!(by_turn["turn"], by_input["turn"], "{by_turn}");

    client
        .rpc("session.close", json!({"sessionId": sid}))
        .await
        .unwrap();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let updated = conn
            .execute(
                "UPDATE timeline_events SET body = json_set(body, '$.record.event.data.status', 'unknown_status') WHERE session_id = ?1 AND branch_id = 'main' AND kind = 'turn/end' AND json_extract(body, '$.record.event.data.turn_id') = 'turn-following'",
                [&sid],
            )
            .unwrap();
        assert_eq!(updated, 1);
    }
    let corrupt_err = assert_err("imp-follow-msg").await;
    assert!(
        matches!(corrupt_err, SessionsError::Failed { .. }),
        "corrupt turn/end must return Failed without panicking: {corrupt_err:?}"
    );

    drop(client);
    server.shutdown();
    server.join().await.unwrap();
}
