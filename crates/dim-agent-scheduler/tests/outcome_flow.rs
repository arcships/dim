use crate::support::*;
use dim_agent_runtime::SessionLines;
use dim_agent_types::{
    ContentBlock, EventDraft, EventKind, InputBlock, InputConsumedData, InputMessageData,
    ModelFailureKind, TurnEndData, TurnOutcome, TurnStartData, UserInput,
};
use dim_app_server::ServerConfig;
use dim_client::{Client, Message};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

async fn save_session_job(
    client: &mut Client,
    name: &str,
    session_id: &str,
    branch_id: &str,
    input_mode: &str,
    prompt: &str,
) -> String {
    let saved = client
        .typed::<Value>(
            "schedule.save",
            json!({
                "job": {
                    "name": name,
                    "schedule": {"every_minutes": 60},
                    "prompt": prompt,
                    "target": {
                        "kind": "session",
                        "session_id": session_id,
                        "branch_id": branch_id,
                        "input_mode": input_mode,
                    }
                }
            }),
        )
        .await
        .unwrap();
    saved["job"]["id"].as_str().unwrap().to_owned()
}

async fn run_now(client: &mut Client, job_id: &str) -> String {
    let run = client
        .typed::<Value>("schedule.run_now", json!({"job_id": job_id}))
        .await
        .unwrap();
    run["run_id"].as_str().unwrap().to_owned()
}

async fn outcome_settled(client: &mut Client, job_id: &str, run_id: &str) -> Value {
    run_where(client, job_id, run_id, |run| {
        run["state"] == "delivered"
            && run["outcome"]["status"]
                .as_str()
                .is_some_and(|status| status != "pending")
    })
    .await
}

async fn next_schedule_changed(client: &mut Client) -> Value {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match client.next().await.expect("client stream open") {
                Message::Notice { method, params } if method == "schedule.changed" => {
                    return params;
                }
                Message::Notice { .. } | Message::Response { .. } => {}
            }
        }
    })
    .await
    .expect("timed out waiting for schedule.changed")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn derives_all_outcomes_reason_codes_and_output_limit() {
    let home = home();
    let script = Arc::new(Script::default());
    let server = start(home.path(), script.clone()).await;
    let mut client = connect(&server).await;

    let sid = create_session_with(&mut client, home.path(), &["schedule", "branch"], true).await;

    let job_ok = save_session_job(&mut client, "ok", &sid, "main", "queue", "complete me").await;
    let run_ok = run_now(&mut client, &job_ok).await;
    let done_ok = outcome_settled(&mut client, &job_ok, &run_ok).await;
    assert_eq!(done_ok["outcome"]["status"], "completed", "{done_ok}");
    assert!(done_ok["outcome"]["turn_id"].is_string());
    assert!(done_ok["outcome"]["finished_at"].is_string());
    assert!(done_ok["outcome"].get("reason_code").is_none());

    script.push_max_tokens();
    let job_limit = save_session_job(
        &mut client,
        "output-cap",
        &sid,
        "main",
        "queue",
        "hit max tokens",
    )
    .await;
    let run_limit = run_now(&mut client, &job_limit).await;
    let done_limit = outcome_settled(&mut client, &job_limit, &run_limit).await;
    assert_eq!(done_limit["outcome"]["status"], "completed", "{done_limit}");
    assert_eq!(
        done_limit["outcome"]["reason_code"], "output_limit",
        "{done_limit}"
    );

    for (kind, expected_code) in [
        (Some(ModelFailureKind::QuotaExhausted), "quota_exhausted"),
        (Some(ModelFailureKind::AuthRejected), "auth_rejected"),
        (Some(ModelFailureKind::ContextTooLong), "context_too_long"),
        (None, "unknown"),
    ] {
        script.push_failure(kind, format!("failure {expected_code}"));
        let job_fail = save_session_job(
            &mut client,
            &format!("fail-{expected_code}"),
            &sid,
            "main",
            "queue",
            &format!("trigger {expected_code}"),
        )
        .await;
        let run_fail = run_now(&mut client, &job_fail).await;
        let done_fail = outcome_settled(&mut client, &job_fail, &run_fail).await;
        assert_eq!(done_fail["outcome"]["status"], "failed", "{done_fail}");
        assert_eq!(
            done_fail["outcome"]["reason_code"], expected_code,
            "{done_fail}"
        );
    }

    script.hold("hold-for-stop");
    let job_stop =
        save_session_job(&mut client, "stop", &sid, "main", "queue", "hold-for-stop").await;
    let run_stop = run_now(&mut client, &job_stop).await;
    let pending = settled(&mut client, &job_stop, &run_stop).await;
    assert_eq!(pending["outcome"]["status"], "pending", "{pending}");
    script.wait_for_request("hold-for-stop").await;
    client
        .rpc(
            "session.stop",
            json!({"sessionId": sid, "branchId": "main", "reason": "user stopped"}),
        )
        .await
        .unwrap();
    let done_stop = outcome_settled(&mut client, &job_stop, &run_stop).await;
    assert_eq!(done_stop["outcome"]["status"], "stopped", "{done_stop}");
    assert!(done_stop["outcome"]["turn_id"].is_string());
    assert!(done_stop["outcome"].get("reason_code").is_none());
    script.release();

    let listed = client
        .typed::<Value>("schedule.list", json!({}))
        .await
        .unwrap();
    let stop_item = listed["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == job_stop)
        .unwrap();
    assert_eq!(stop_item["last_run"]["outcome"]["status"], "stopped");

    for row in stored_runs(home.path()) {
        assert!(
            row.get("outcome").is_none(),
            "stored delivery record must never persist outcome: {row}"
        );
    }

    drop(client);
    server.shutdown();
    server.join().await.unwrap();

    edit_records(home.path(), "run", |rows| {
        rows.push(json!({
            "run_id": "legacy-no-input",
            "job_id": job_ok,
            "window": "manual",
            "state": "failed",
            "deadline_at": "2026-01-01T01:00:00.000Z",
            "created_at": "2026-01-01T00:00:00.000Z",
            "ended_at": "2026-01-01T00:00:01.000Z",
            "detail": "legacy_error",
            "submission_id": "scheduler:legacy-no-input",
        }));
    });
    let restarted = start(home.path(), Arc::new(Script::default())).await;
    let mut client = connect(&restarted).await;
    let history = client
        .typed::<Value>("schedule.history", json!({"job_id": job_ok}))
        .await
        .unwrap();
    let legacy = history["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["run_id"] == "legacy-no-input")
        .expect("legacy record loads");
    assert!(
        legacy.get("outcome").is_none(),
        "record without input_event_id must omit outcome: {legacy}"
    );

    drop(client);
    restarted.shutdown();
    restarted.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn launch_job_reaching_stop_time_derives_time_limit() {
    let home = home();
    let script = Arc::new(Script::default());
    script.hold("launch-stop-limit");
    let server = start(home.path(), script.clone()).await;
    let mut client = connect(&server).await;

    let saved = client
        .typed::<Value>(
            "schedule.save",
            json!({
                "job": {
                    "name": "timed-launch",
                    "schedule": {"every_minutes": 60},
                    "prompt": "launch-stop-limit",
                    "target": {"kind": "launch", "cwd": home.path(), "max_run_minutes": 5},
                }
            }),
        )
        .await
        .unwrap();
    let job_id = saved["job"]["id"].as_str().unwrap().to_owned();
    let parks = stop_parks(home.path());
    let run_id = run_now(&mut client, &job_id).await;
    let delivered = settled(&mut client, &job_id, &run_id).await;
    assert_eq!(delivered["outcome"]["status"], "pending", "{delivered}");
    script.wait_for_request("launch-stop-limit").await;

    let ended = stop_timers(home.path());
    stop_time(home.path(), parks).await;
    stop_ended(home.path(), ended).await;

    let done = outcome_settled(&mut client, &job_id, &run_id).await;
    assert_eq!(done["outcome"]["status"], "time_limit", "{done}");
    assert!(done["outcome"]["turn_id"].is_string());
    assert!(done["outcome"].get("reason_code").is_none());

    script.release();
    drop(client);
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_and_session_close_both_derive_interrupted_without_loading_session() {
    let home = home();
    let script = Arc::new(Script::default());
    script.hold("interrupt-me");
    let server = start(home.path(), script.clone()).await;
    let mut client = connect(&server).await;

    let sid_shutdown =
        create_session_with(&mut client, home.path(), &["schedule", "branch"], true).await;
    let sid_close =
        create_session_with(&mut client, home.path(), &["schedule", "branch"], true).await;

    let job_shutdown = save_session_job(
        &mut client,
        "shutdown-run",
        &sid_shutdown,
        "main",
        "queue",
        "interrupt-me shutdown",
    )
    .await;
    let job_close = save_session_job(
        &mut client,
        "close-run",
        &sid_close,
        "main",
        "queue",
        "interrupt-me close",
    )
    .await;

    let run_shutdown = run_now(&mut client, &job_shutdown).await;
    let run_close = run_now(&mut client, &job_close).await;
    script.wait_for_request("interrupt-me shutdown").await;
    script.wait_for_request("interrupt-me close").await;
    assert_eq!(
        settled(&mut client, &job_shutdown, &run_shutdown).await["outcome"]["status"],
        "pending"
    );
    assert_eq!(
        settled(&mut client, &job_close, &run_close).await["outcome"]["status"],
        "pending"
    );

    client
        .rpc("session.close", json!({"sessionId": sid_close}))
        .await
        .unwrap();
    let close_done = outcome_settled(&mut client, &job_close, &run_close).await;
    assert_eq!(
        close_done["outcome"]["status"], "interrupted",
        "{close_done}"
    );

    client
        .rpc(
            "daemon.shutdown",
            json!({"drain": true, "drainTimeoutMs": 0}),
        )
        .await
        .unwrap();
    drop(client);
    server.join().await.unwrap();
    script.release();

    let restarted = start(home.path(), Arc::new(Script::default())).await;
    let mut client = connect(&restarted).await;
    assert!(
        restarted
            .agent()
            .unwrap()
            .get_session(&sid_shutdown)
            .is_none()
    );

    let after = settled(&mut client, &job_shutdown, &run_shutdown).await;
    assert_eq!(after["outcome"]["status"], "interrupted", "{after}");
    assert!(after["outcome"]["turn_id"].is_string());
    assert!(
        restarted
            .agent()
            .unwrap()
            .get_session(&sid_shutdown)
            .is_none(),
        "reading outcome after restart must not load the session"
    );

    drop(client);
    restarted.shutdown();
    restarted.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_without_turn_end_stays_pending_until_branch_opens_and_idle_branch_stays_unstarted() {
    use dim_agent_capabilities::timeline_tree::TimelineTree;
    use dim_agent_runtime::{AgentBuilder, AgentConfig, Feature, Names, PartScope};
    use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect, ErrorKind, Key, TypeKey};
    use tokio::sync::Notify;

    struct GateSessionPlugin {
        tree: Key<TimelineTree>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        fail: bool,
        target: String,
    }

    impl GateSessionPlugin {
        fn new(
            names: &Names<'_>,
            entered: Arc<Notify>,
            release: Arc<Notify>,
            fail: bool,
            target: String,
        ) -> rutis::Result<Self> {
            Ok(Self {
                tree: names.key()?,
                entered,
                release,
                fail,
                target,
            })
        }
    }

    impl DynPlugin for GateSessionPlugin {
        fn name(&self) -> &str {
            "GateSessionActivation"
        }

        fn injects(&self) -> Vec<TypeKey> {
            vec![self.tree.erase()]
        }

        fn apply<'a>(&'a self, ctx: &'a rutis::Ctx) -> BoxFuture<'a, rutis::Result<Effect>> {
            Box::pin(async move {
                let tree = ctx.require_at(&self.tree)?;
                let _ = tree.directory();
                let released = self.release.notified();
                tokio::pin!(released);
                released.as_mut().enable();
                self.entered.notify_one();
                released.await;
                if self.fail {
                    return Err(ErrorKind::PluginFailed(
                        format!("abort opening {}", self.target).into(),
                    )
                    .into());
                }
                Ok(Effect::Done)
            })
        }
    }

    let home = home();
    let script = Arc::new(Script::default());
    script.hold("crash-mid-turn");
    let server = start(home.path(), script.clone()).await;
    let mut client = connect(&server).await;

    let sid = create_session_with(&mut client, home.path(), &["schedule", "branch"], true).await;
    let live = server.agent().unwrap().get_session(&sid).unwrap();
    let at = live.sequence("main").unwrap();
    let idle_branch = client
        .rpc(
            "session.branch_create",
            json!({
                "sessionId": sid,
                "parentBranchId": "main",
                "at": at,
                "prompt": "idle side branch",
            }),
        )
        .await
        .unwrap()["branch"]["branchId"]
        .as_str()
        .unwrap()
        .to_owned();
    live.idle(&idle_branch).await.unwrap();

    let job_id = save_session_job(
        &mut client,
        "crash-job",
        &sid,
        "main",
        "queue",
        "crash-mid-turn",
    )
    .await;
    let run_id = run_now(&mut client, &job_id).await;
    script.wait_for_request("crash-mid-turn").await;
    assert_eq!(
        settled(&mut client, &job_id, &run_id).await["outcome"]["status"],
        "pending"
    );

    let crash_home = super::support::home();
    let rollback_home = super::support::home();
    {
        let src = rusqlite::Connection::open(home.path().join("dimcode.sqlite")).unwrap();
        let dest = crash_home.path().join("dimcode.sqlite");
        src.execute("VACUUM INTO ?1", [dest.to_str().unwrap()])
            .unwrap();
        let rollback_dest = rollback_home.path().join("dimcode.sqlite");
        src.execute("VACUUM INTO ?1", [rollback_dest.to_str().unwrap()])
            .unwrap();
    }

    script.release();
    drop(client);
    server.shutdown();
    server.join().await.unwrap();

    let start_gated = |path: &Path, fail: bool| {
        let path = path.to_path_buf();
        let target = sid.clone();
        async move {
            let entered = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let mut builder = AgentBuilder::new(AgentConfig::default());
            dim_agent_capabilities::defaults::install(&mut builder);
            dim_agent_capabilities::defaults::mock_hosts_with_model(
                &mut builder,
                dim_agent_capabilities::history::HistoryRenderer::default(),
                Arc::new(Script::default()),
            );
            let entered_clone = entered.clone();
            let release_clone = release.clone();
            builder.require_feature(Feature::new("GateSessionActivationFeature").when(
                PartScope::Session,
                "GateSessionActivation",
                move |mount| {
                    if mount.session_id == target {
                        Ok(Some(Box::new(GateSessionPlugin::new(
                            mount.names,
                            entered_clone.clone(),
                            release_clone.clone(),
                            fail,
                            target.clone(),
                        )?)))
                    } else {
                        Ok(None)
                    }
                },
            ));
            let server = serve_scheduler(&path, builder, ServerConfig::default()).await;
            (server, entered, release)
        }
    };

    let (rollback_server, rb_entered, rb_release) = start_gated(rollback_home.path(), true).await;
    let mut rb_watcher = connect(&rollback_server).await;
    let mut rb_client = connect(&rollback_server).await;
    let rb_jobs = rollback_server
        .service::<dim_agent_scheduler::ScheduleJobs>()
        .unwrap();
    rb_watcher
        .typed::<Value>("schedule.subscribe", json!({}))
        .await
        .unwrap();
    let rb_before = settled(&mut rb_client, &job_id, &run_id).await;
    assert_eq!(rb_before["outcome"]["status"], "pending", "{rb_before}");
    wait_outcome_checks_idle(&rb_jobs).await;
    let rb_wait_entered = rb_entered.notified();
    tokio::pin!(rb_wait_entered);
    rb_wait_entered.as_mut().enable();
    let rb_sid = sid.clone();
    let rb_attach_task = tokio::spawn(async move {
        rb_client
            .rpc("session.attach", json!({"sessionId": rb_sid}))
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), rb_wait_entered)
        .await
        .expect("rollback session reached activation gate");
    assert!(
        rollback_server.agent().unwrap().get_session(&sid).is_none(),
        "rollback session must not be published before activation"
    );
    rb_release.notify_one();
    let attach_err = rb_attach_task.await.unwrap();
    assert!(
        attach_err.is_err(),
        "aborted assembly must fail attach: {attach_err:?}"
    );
    wait_outcome_checks_idle(&rb_jobs).await;
    let rb_extra = tokio::time::timeout(Duration::from_millis(250), rb_watcher.next()).await;
    assert!(
        rb_extra.is_err(),
        "failed session assembly before activation must emit zero notifications: {rb_extra:?}"
    );
    drop(rb_watcher);
    rollback_server.shutdown();
    rollback_server.join().await.unwrap();

    let (reopened, entered, release) = start_gated(crash_home.path(), false).await;
    let mut watcher = connect(&reopened).await;
    let mut client = connect(&reopened).await;
    let jobs = reopened
        .service::<dim_agent_scheduler::ScheduleJobs>()
        .unwrap();
    watcher
        .typed::<Value>("schedule.subscribe", json!({}))
        .await
        .unwrap();

    let before_open = settled(&mut client, &job_id, &run_id).await;
    assert_eq!(
        before_open["outcome"]["status"], "pending",
        "crash without turn/end stays pending until branch opens: {before_open}"
    );
    assert!(
        reopened.agent().unwrap().get_session(&sid).is_none(),
        "reading pending outcome must not load session"
    );
    wait_outcome_checks_idle(&jobs).await;

    let wait_entered = entered.notified();
    tokio::pin!(wait_entered);
    wait_entered.as_mut().enable();
    let sid_attach = sid.clone();
    let mut attacher = connect(&reopened).await;
    let attach_task = tokio::spawn(async move {
        attacher
            .rpc("session.attach", json!({"sessionId": sid_attach}))
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), wait_entered)
        .await
        .expect("session reached activation gate");
    assert!(
        reopened.agent().unwrap().get_session(&sid).is_none(),
        "session must not be published while activation is held"
    );
    let premature = tokio::time::timeout(Duration::from_millis(250), watcher.next()).await;
    assert!(
        premature.is_err(),
        "must not emit outcome notification before session activation: {premature:?}"
    );

    release.notify_one();
    attach_task.await.unwrap().unwrap();
    wait_outcome_checks_idle(&jobs).await;

    let post_restart_notice =
        tokio::time::timeout(Duration::from_millis(250), watcher.next()).await;
    assert!(
        post_restart_notice.is_err(),
        "restarted process must not emit notifications for runs delivered before restart: {post_restart_notice:?}"
    );

    let after_open = outcome_settled(&mut client, &job_id, &run_id).await;
    assert_eq!(
        after_open["outcome"]["status"], "interrupted",
        "{after_open}"
    );

    let session = reopened.agent().unwrap().get_session(&sid).unwrap();
    assert!(
        session.line(&idle_branch).is_err(),
        "idle branch must remain unstarted because SchedulerBranch is TimelineRecoverableBranch"
    );

    drop(watcher);
    drop(client);
    reopened.shutdown();
    reopened.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edit_steer_merge_withdraw_spoof_and_fork_follow_branch_causality() {
    let home = home();
    let script = Arc::new(Script::default());
    script.hold("carrier-turn");
    let server = start(home.path(), script.clone()).await;
    let mut client = connect(&server).await;

    let sid = create_session_with(&mut client, home.path(), &["schedule", "branch"], true).await;
    let session = server.agent().unwrap().get_session(&sid).unwrap();
    let at = session.sequence("main").unwrap();
    let side_branch = client
        .rpc(
            "session.branch_create",
            json!({
                "sessionId": sid,
                "parentBranchId": "main",
                "at": at,
                "prompt": "side branch",
            }),
        )
        .await
        .unwrap()["branch"]["branchId"]
        .as_str()
        .unwrap()
        .to_owned();
    session.idle(&side_branch).await.unwrap();

    client
        .rpc(
            "session.submit",
            json!({"sessionId": sid, "branchId": "main", "mode": "queue", "text": "carrier-turn"}),
        )
        .await
        .unwrap();
    script.wait_for_request("carrier-turn").await;

    let job_edit = save_session_job(&mut client, "edit", &sid, "main", "queue", "edit-me").await;
    let job_promote =
        save_session_job(&mut client, "promote", &sid, "main", "queue", "promote-me").await;
    let job_explicit_steer = save_session_job(
        &mut client,
        "explicit-steer",
        &sid,
        "main",
        "queue",
        "explicit-steer-me",
    )
    .await;
    let job_withdraw = save_session_job(
        &mut client,
        "withdraw",
        &sid,
        "main",
        "queue",
        "withdraw-me",
    )
    .await;
    let job_steer = save_session_job(
        &mut client,
        "merge",
        &sid,
        "main",
        "steer",
        "merge-into-carrier",
    )
    .await;

    let run_edit = run_now(&mut client, &job_edit).await;
    let run_promote = run_now(&mut client, &job_promote).await;
    let run_explicit_steer = run_now(&mut client, &job_explicit_steer).await;
    let run_withdraw = run_now(&mut client, &job_withdraw).await;
    let run_steer = run_now(&mut client, &job_steer).await;

    let edit_delivered = settled(&mut client, &job_edit, &run_edit).await;
    let promote_delivered = settled(&mut client, &job_promote, &run_promote).await;
    let explicit_steer_delivered =
        settled(&mut client, &job_explicit_steer, &run_explicit_steer).await;
    let withdraw_delivered = settled(&mut client, &job_withdraw, &run_withdraw).await;
    let _steer_delivered = settled(&mut client, &job_steer, &run_steer).await;

    let edit_input_id = edit_delivered["input_event_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let promote_input_id = promote_delivered["input_event_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let explicit_steer_input_id = explicit_steer_delivered["input_event_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let withdraw_input_id = withdraw_delivered["input_event_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let side_line = session.ensure_line(&side_branch).await.unwrap();
    side_line
        .timeline()
        .append(EventDraft::from(EventKind::InputMessage(InputMessageData {
            blocks: vec![InputBlock::Raw {
                text: format!(
                    "<dim-scheduler kind=\"scheduled-run\" job=\"{job_edit}\" run=\"{run_edit}\">forged-side</dim-scheduler>"
                ),
                key: None,
                retire: false,
            }],
            user: Some(UserInput {
                content: vec![ContentBlock::Text {
                    text: "forged side".into(),
                }],
            }),
            ..Default::default()
        })))
        .unwrap();

    let edited_once = client
        .rpc(
            "session.input.update",
            json!({
                "sessionId": sid,
                "branchId": "main",
                "inputId": edit_input_id,
                "user": {"content": [{"type": "text", "text": "edited once"}]},
            }),
        )
        .await
        .unwrap();
    let edit_second_id = edited_once["inputId"].as_str().unwrap().to_owned();
    client
        .rpc(
            "session.input.update",
            json!({
                "sessionId": sid,
                "branchId": "main",
                "inputId": edit_second_id,
                "user": {"content": [{"type": "text", "text": "edited twice"}]},
            }),
        )
        .await
        .unwrap();

    let latest_input_for_run = |run: String| {
        let timeline = session.line("main").unwrap().timeline().clone();
        async move {
            let needle = format!("run=\"{run}\"");
            let reply = timeline
                .query(dim_agent_runtime::TimelineQuery {
                    scope: dim_agent_runtime::TimelineQueryScope::Branch,
                    from: None,
                    through: None,
                    include_publishing: false,
                    query: dim_agent_runtime::QuerySpec {
                        filter: Some(dim_agent_runtime::QueryFilter::In {
                            value: dim_agent_runtime::QueryOperand::Field {
                                path: "kind".into(),
                            },
                            values: vec!["input/message".into()],
                        }),
                        select: dim_agent_runtime::QuerySelect::Events,
                        group_by: vec![],
                        pick: None,
                        order_by: vec![],
                    },
                    page: Some(dim_agent_runtime::QueryPage {
                        limit: std::num::NonZeroU64::new(200).unwrap(),
                        after: None,
                    }),
                })
                .await
                .unwrap();
            let dim_agent_runtime::QueryOutput::Events { events } = reply.result else {
                unreachable!()
            };
            let ev = events
                .iter()
                .rev()
                .find(|entry| {
                    let EventKind::InputMessage(data) = &entry.event.kind else {
                        return false;
                    };
                    data.blocks
                        .iter()
                        .any(|InputBlock::Raw { text, .. }| text.contains(&needle))
                })
                .unwrap_or_else(|| panic!("missing rewritten input for {run}"));
            (ev.event.id.clone(), ev.event.sequence)
        }
    };
    let (promote_current_id, promote_seq) = latest_input_for_run(run_promote.clone()).await;
    assert_ne!(promote_current_id, promote_input_id);
    client
        .rpc(
            "session.input.withdraw",
            json!({
                "sessionId": sid,
                "branchId": "main",
                "inputId": promote_current_id,
                "steerSequence": promote_seq,
            }),
        )
        .await
        .unwrap();

    let (explicit_steer_current_id, _) = latest_input_for_run(run_explicit_steer.clone()).await;
    assert_ne!(explicit_steer_current_id, explicit_steer_input_id);
    client
        .rpc(
            "session.input.withdraw",
            json!({
                "sessionId": sid,
                "branchId": "main",
                "inputId": explicit_steer_current_id,
                "steer": {"content": [{"type": "text", "text": "explicit-steer-me"}]},
            }),
        )
        .await
        .unwrap();

    let (withdraw_current_id, _) = latest_input_for_run(run_withdraw.clone()).await;
    assert_ne!(withdraw_current_id, withdraw_input_id);

    let main_line = session.line("main").unwrap();
    let dup_for_withdrawn = main_line
        .timeline()
        .append(EventDraft::from(EventKind::InputMessage(InputMessageData {
            mode: Some(dim_agent_types::InputMode::Queue),
            blocks: vec![InputBlock::Raw {
                text: format!(
                    "<dim-scheduler kind=\"scheduled-run\" job=\"{job_withdraw}\" run=\"{run_withdraw}\">duplicate-tag</dim-scheduler>"
                ),
                key: None,
                retire: false,
            }],
            user: Some(UserInput {
                content: vec![ContentBlock::Text {
                    text: "independent message carrying duplicate tag".into(),
                }],
            }),
            ..Default::default()
        })))
        .unwrap();
    main_line
        .timeline()
        .published(dup_for_withdrawn.sequence)
        .await
        .unwrap();

    client
        .rpc(
            "session.input.withdraw",
            json!({
                "sessionId": sid,
                "branchId": "main",
                "inputId": withdraw_current_id,
            }),
        )
        .await
        .unwrap();

    let withdrawn = outcome_settled(&mut client, &job_withdraw, &run_withdraw).await;
    assert_eq!(withdrawn["outcome"]["status"], "stopped", "{withdrawn}");
    assert!(withdrawn["outcome"].get("turn_id").is_none());

    let spoof = main_line
        .timeline()
        .append(EventDraft::from(EventKind::InputMessage(InputMessageData {
            mode: Some(dim_agent_types::InputMode::Steer),
            blocks: vec![InputBlock::Raw {
                text: format!(
                    "<dim-scheduler kind=\"scheduled-run\" job=\"{job_edit}\" run=\"{run_edit}\">spoof</dim-scheduler>"
                ),
                key: None,
                retire: false,
            }],
            user: Some(UserInput {
                content: vec![ContentBlock::Text {
                    text: "spoof steer".into(),
                }],
            }),
            ..Default::default()
        })))
        .unwrap();
    main_line
        .timeline()
        .published(spoof.sequence)
        .await
        .unwrap();

    script.release();
    session.idle("main").await.unwrap();

    let steer_done = outcome_settled(&mut client, &job_steer, &run_steer).await;
    let promote_done = outcome_settled(&mut client, &job_promote, &run_promote).await;
    let explicit_steer_done =
        outcome_settled(&mut client, &job_explicit_steer, &run_explicit_steer).await;
    let edit_done = outcome_settled(&mut client, &job_edit, &run_edit).await;
    let withdrawn_after_dup = outcome_settled(&mut client, &job_withdraw, &run_withdraw).await;
    assert_eq!(steer_done["outcome"]["status"], "completed", "{steer_done}");
    assert_eq!(
        promote_done["outcome"]["status"], "completed",
        "{promote_done}"
    );
    assert_eq!(
        explicit_steer_done["outcome"]["status"], "completed",
        "explicit steer withdrawal must follow history_replacements even without marker blocks: {explicit_steer_done}"
    );
    assert!(
        explicit_steer_done["outcome"]["turn_id"].is_string(),
        "{explicit_steer_done}"
    );
    assert_eq!(edit_done["outcome"]["status"], "completed", "{edit_done}");
    assert_ne!(
        edit_done["outcome"]["turn_id"], steer_done["outcome"]["turn_id"],
        "edited queued run finishes in its own turn, not hijacked by spoofed marker"
    );
    assert_eq!(
        withdrawn_after_dup["outcome"]["status"], "stopped",
        "withdrawn run must stay stopped even after an independent same-tag message completes: {withdrawn_after_dup}"
    );
    assert!(withdrawn_after_dup["outcome"].get("turn_id").is_none());

    script.hold("clear-carrier");
    client
        .rpc(
            "session.submit",
            json!({"sessionId": sid, "branchId": side_branch, "mode": "queue", "text": "clear-carrier"}),
        )
        .await
        .unwrap();
    script.wait_for_request("clear-carrier").await;
    client
        .rpc(
            "session.submit",
            json!({"sessionId": sid, "branchId": side_branch, "mode": "queue", "text": "extra-queued"}),
        )
        .await
        .unwrap();
    let job_clear = save_session_job(
        &mut client,
        "clear",
        &sid,
        &side_branch,
        "queue",
        "clear-me",
    )
    .await;
    let run_clear = run_now(&mut client, &job_clear).await;
    assert_eq!(
        settled(&mut client, &job_clear, &run_clear).await["outcome"]["status"],
        "pending"
    );
    client
        .rpc(
            "session.branch_end",
            json!({"sessionId": sid, "branchId": side_branch}),
        )
        .await
        .unwrap();
    script.release();
    let cleared = outcome_settled(&mut client, &job_clear, &run_clear).await;
    assert_eq!(cleared["outcome"]["status"], "stopped", "{cleared}");
    assert!(
        cleared["outcome"].get("turn_id").is_none(),
        "queued input cleared on branch end was never consumed into a turn: {cleared}"
    );

    let fork_at = session.sequence("main").unwrap();
    let forked = client
        .typed::<Value>(
            "session.fork",
            json!({"sessionId": sid, "branchId": "main", "at": fork_at}),
        )
        .await
        .unwrap();
    assert!(forked["sessionId"].is_string());
    let still_ok = outcome_settled(&mut client, &job_edit, &run_edit).await;
    assert_eq!(still_ok["outcome"], edit_done["outcome"]);

    drop(client);
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleted_session_omits_outcome_even_after_cached_read_and_for_unconsumed_append() {
    let home = home();
    let script = Arc::new(Script::default());
    let server = start(home.path(), script.clone()).await;
    let mut client = connect(&server).await;

    let sid = create_session_with(&mut client, home.path(), &["schedule", "branch"], true).await;
    let job_done = save_session_job(&mut client, "done", &sid, "main", "queue", "finish").await;
    let run_done = run_now(&mut client, &job_done).await;
    let settled_before = outcome_settled(&mut client, &job_done, &run_done).await;
    assert_eq!(settled_before["outcome"]["status"], "completed");

    let job_append =
        save_session_job(&mut client, "append", &sid, "main", "append", "passive").await;
    let run_append = run_now(&mut client, &job_append).await;
    let append_before = settled(&mut client, &job_append, &run_append).await;
    assert_eq!(append_before["outcome"]["status"], "pending");

    client
        .rpc("session.delete", json!({"sessionId": sid}))
        .await
        .unwrap();

    let after_done = settled(&mut client, &job_done, &run_done).await;
    assert!(
        after_done.get("outcome").is_none(),
        "cached outcome must be evicted and omitted once session is deleted: {after_done}"
    );
    let after_append = settled(&mut client, &job_append, &run_append).await;
    assert!(
        after_append.get("outcome").is_none(),
        "unconsumed append must omit outcome rather than stick at pending: {after_append}"
    );

    drop(client);
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fast_turn_finishing_before_settle_delivered_emits_three_ordered_frames_once() {
    let home = home();
    let script = Arc::new(Script::default());
    let server = start(home.path(), script.clone()).await;
    let mut watcher = connect(&server).await;
    let mut client = connect(&server).await;

    watcher
        .typed::<Value>("schedule.subscribe", json!({}))
        .await
        .unwrap();

    let sid = create_session_with(&mut client, home.path(), &["schedule", "branch"], true).await;
    let live = server.agent().unwrap().get_session(&sid).unwrap();
    let job_id = save_session_job(&mut client, "fast", &sid, "main", "queue", "fast turn").await;

    holds(home.path()).lose_next_input_reply();
    holds(home.path()).reloading_lookups(1);
    let run_id = run_now(&mut client, &job_id).await;
    script.wait_for_request("fast turn").await;
    live.idle("main").await.unwrap();
    wait_for(
        "first lookup attempt recorded while still delivering",
        || {
            stored_runs(home.path()).iter().any(|run| {
                run["run_id"] == run_id.as_str()
                    && run["state"] == "delivering"
                    && run["attempts"] == json!(1)
            })
        },
    )
    .await;

    step(home.path(), 60).await;

    let mut run_frames = Vec::new();
    while run_frames.len() < 3 {
        let frame = next_schedule_changed(&mut watcher).await;
        if frame["kind"] == "run" && frame["run_id"] == run_id {
            run_frames.push(frame);
        }
    }
    assert_eq!(run_frames[0]["state"], "delivering");
    assert!(run_frames[0].get("outcome").is_none());
    assert_eq!(run_frames[1]["state"], "delivered");
    assert_eq!(run_frames[1]["outcome"]["status"], "pending");
    assert_eq!(run_frames[2]["state"], "delivered");
    assert_eq!(run_frames[2]["outcome"]["status"], "completed");
    assert!(
        run_frames[0]["seq"].as_u64().unwrap() < run_frames[1]["seq"].as_u64().unwrap()
            && run_frames[1]["seq"].as_u64().unwrap() < run_frames[2]["seq"].as_u64().unwrap()
    );

    let extra = tokio::time::timeout(Duration::from_millis(300), watcher.next()).await;
    if let Ok(Ok(Message::Notice { method, params })) = extra
        && method == "schedule.changed"
    {
        assert_ne!(
            params["run_id"], run_id,
            "duplicate frame for fast turn: {params}"
        );
    }

    drop(watcher);
    drop(client);
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stalled_outcome_read_never_blocks_stop_close_create_or_shutdown_and_times_out_at_5s() {
    let home = home();
    let script = Arc::new(Script::default());
    script.hold("other-launch-hold");
    let server = start(home.path(), script.clone()).await;
    let mut client = connect(&server).await;

    let sid = create_session_with(&mut client, home.path(), &["schedule", "branch"], true).await;
    let job_a = save_session_job(&mut client, "read-target", &sid, "main", "queue", "quick").await;
    let run_a = run_now(&mut client, &job_a).await;
    let _ = settled(&mut client, &job_a, &run_a).await;
    let close_sid =
        create_session_with(&mut client, home.path(), &["schedule", "branch"], true).await;

    let launch_saved = client
        .typed::<Value>(
            "schedule.save",
            json!({
                "job": {
                    "name": "other-launch",
                    "schedule": {"every_minutes": 60},
                    "prompt": "other-launch-hold",
                    "target": {"kind": "launch", "cwd": home.path(), "max_run_minutes": 5},
                }
            }),
        )
        .await
        .unwrap();
    let launch_job = launch_saved["job"]["id"].as_str().unwrap().to_owned();
    let launch_run = run_now(&mut client, &launch_job).await;
    let _ = settled(&mut client, &launch_job, &launch_run).await;
    script.wait_for_request("other-launch-hold").await;

    drop(client);
    script.release();
    server.shutdown();
    server.join().await.unwrap();

    let script2 = Arc::new(Script::default());
    script2.hold("second-launch-hold");
    let server = start(home.path(), script2.clone()).await;
    let mut client = connect(&server).await;
    let mut reader = connect(&server).await;

    let launch_saved2 = client
        .typed::<Value>(
            "schedule.save",
            json!({
                "job": {
                    "name": "other-launch-2",
                    "schedule": {"every_minutes": 60},
                    "prompt": "second-launch-hold",
                    "target": {"kind": "launch", "cwd": home.path(), "max_run_minutes": 5},
                }
            }),
        )
        .await
        .unwrap();
    let launch_job2 = launch_saved2["job"]["id"].as_str().unwrap().to_owned();
    let parks = stop_parks(home.path());
    let launch_run2 = run_now(&mut client, &launch_job2).await;
    let _ = settled(&mut client, &launch_job2, &launch_run2).await;
    script2.wait_for_request("second-launch-hold").await;

    let close_sid2 =
        create_session_with(&mut client, home.path(), &["schedule", "branch"], true).await;

    let hold = holds(home.path()).hold_next_outcome_query();
    let entered = hold.read.notified();
    tokio::pin!(entered);
    let job_a_clone = job_a.clone();
    let history_task = tokio::spawn(async move {
        reader
            .typed::<Value>("schedule.history", json!({"job_id": job_a_clone}))
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("schedule.history entered outcome query");

    let ended = stop_timers(home.path());
    stop_time(home.path(), parks).await;
    tokio::time::timeout(Duration::from_secs(3), stop_ended(home.path(), ended))
        .await
        .expect("other launch job stops on deadline while outcome read is stalled");

    tokio::time::timeout(
        Duration::from_secs(3),
        client.rpc("session.close", json!({"sessionId": close_sid2})),
    )
    .await
    .expect("session.close returns promptly while outcome read is stalled")
    .unwrap();

    let new_sid = tokio::time::timeout(
        Duration::from_secs(3),
        create_session_with(&mut client, home.path(), &["schedule"], true),
    )
    .await
    .expect("session.create returns promptly while outcome read is stalled");
    assert!(!new_sid.is_empty());

    let timed = tokio::time::timeout(Duration::from_secs(10), history_task)
        .await
        .expect("schedule.history timed out within 10s")
        .unwrap()
        .unwrap();
    let timed_run = timed["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"] == run_a)
        .unwrap();
    assert_eq!(timed_run["state"], "delivered");
    assert!(
        timed_run.get("outcome").is_none(),
        "timed-out outcome lookup omits outcome: {timed_run}"
    );
    hold.release();

    let mut reader2 = connect(&server).await;
    let hold2 = holds(home.path()).hold_next_outcome_query();
    let entered2 = hold2.read.notified();
    tokio::pin!(entered2);
    let job_a_clone = job_a.clone();
    let _stalled = tokio::spawn(async move {
        let _ = reader2
            .typed::<Value>("schedule.history", json!({"job_id": job_a_clone}))
            .await;
    });
    tokio::time::timeout(Duration::from_secs(5), entered2)
        .await
        .expect("second history entered outcome query");

    let shutdown_start = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(3),
        client.rpc(
            "daemon.shutdown",
            json!({"drain": true, "drainTimeoutMs": 0}),
        ),
    )
    .await
    .expect("daemon.shutdown returns promptly while outcome read is stalled")
    .unwrap();
    drop(client);
    tokio::time::timeout(Duration::from_secs(3), server.join())
        .await
        .expect("server join completes promptly")
        .unwrap();
    assert!(
        shutdown_start.elapsed() < Duration::from_secs(3),
        "shutdown took {:?}",
        shutdown_start.elapsed()
    );
    hold2.release();
    script2.release();
    let _ = close_sid;
}

async fn measure_spaced_fifty_runs(total_gap_turns: usize) -> Duration {
    let home = home();
    let script = Arc::new(Script::default());
    let server = start(home.path(), script.clone()).await;
    let mut client = connect(&server).await;

    let sid = create_session_with(&mut client, home.path(), &["schedule"], true).await;
    let job_id = save_session_job(&mut client, "bulk-50", &sid, "main", "queue", "run").await;
    client
        .rpc("session.close", json!({"sessionId": sid}))
        .await
        .unwrap();

    let store = server
        .service::<dim_app_server::storage::SessionStore>()
        .unwrap();
    let timeline = dim_agent_capabilities::timeline_tree::read::stored_history(
        server.root().clone(),
        dim_agent_runtime::TimelineKey {
            session_id: sid.clone(),
            branch_id: "main".into(),
        },
        store.timeline_store(),
    )
    .await
    .unwrap();

    let mut last_seq = 0u64;
    let mut seeded_runs = Vec::with_capacity(50);
    let gap_per_interval = total_gap_turns / 49;
    let remainder = total_gap_turns % 49;
    let mut turn_counter = 0usize;

    for i in 0..50 {
        let run_id = format!("bulk-run-{i:02}");
        let msg = timeline
            .append(EventDraft::from(EventKind::InputMessage(InputMessageData {
                submission_id: Some(format!("scheduler:{run_id}")),
                blocks: vec![InputBlock::Raw {
                    text: format!(
                        "<dim-scheduler kind=\"scheduled-run\" job=\"{job_id}\" run=\"{run_id}\">bulk-50</dim-scheduler>"
                    ),
                    key: None,
                    retire: false,
                }],
                ..Default::default()
            })))
            .unwrap();
        let turn_id = format!("sched-turn-{i:02}");
        let appended = timeline
            .append_batch(vec![
                EventDraft::from(EventKind::TurnStart(TurnStartData {
                    turn_id: turn_id.clone(),
                })),
                EventDraft::from(EventKind::InputConsumed(InputConsumedData {
                    input_id: msg.id.clone(),
                })),
                EventDraft::from(EventKind::TurnEnd(TurnEndData {
                    turn_id,
                    outcome: TurnOutcome::Completed {
                        reason: "end_turn".into(),
                    },
                })),
            ])
            .unwrap();
        last_seq = appended.last().unwrap().sequence;
        seeded_runs.push((run_id, msg.id.clone()));

        if i < 49 {
            let gap = gap_per_interval + usize::from(i < remainder);
            let mut remaining = gap;
            while remaining > 0 {
                let chunk = remaining.min(500);
                let mut drafts = Vec::with_capacity(chunk * 3);
                for _ in 0..chunk {
                    let filler_turn = format!("gap-turn-{turn_counter}");
                    turn_counter += 1;
                    drafts.push(EventDraft::from(EventKind::InputMessage(
                        InputMessageData {
                            user: Some(UserInput {
                                content: vec![ContentBlock::Text {
                                    text: format!("chat turn {turn_counter}"),
                                }],
                            }),
                            ..Default::default()
                        },
                    )));
                    drafts.push(EventDraft::from(EventKind::TurnStart(TurnStartData {
                        turn_id: filler_turn.clone(),
                    })));
                    drafts.push(EventDraft::from(EventKind::TurnEnd(TurnEndData {
                        turn_id: filler_turn,
                        outcome: TurnOutcome::Completed {
                            reason: "end_turn".into(),
                        },
                    })));
                }
                let batch = timeline.append_batch(drafts).unwrap();
                last_seq = batch.last().unwrap().sequence;
                remaining -= chunk;
            }
        }
    }
    timeline.published(last_seq).await.unwrap();
    drop(timeline);

    drop(client);
    server.shutdown();
    server.join().await.unwrap();

    edit_records(home.path(), "run", |rows| {
        for (i, (run_id, input_id)) in seeded_runs.iter().enumerate() {
            rows.push(json!({
                "run_id": run_id,
                "job_id": job_id,
                "window": "manual",
                "state": "delivered",
                "session_id": sid,
                "branch_id": "main",
                "session_origin": "reuse",
                "policy": {"preset": "read-only"},
                "input_event_id": input_id,
                "submission_id": format!("scheduler:{run_id}"),
                "created_at": format!("2026-01-01T00:00:{:02}.000Z", i),
                "ended_at": format!("2026-01-01T00:00:{:02}.500Z", i),
                "detail": "",
            }));
        }
    });

    let restarted = start(home.path(), Arc::new(Script::default())).await;
    let mut client = connect(&restarted).await;
    let jobs = restarted
        .service::<dim_agent_scheduler::ScheduleJobs>()
        .unwrap();
    reset_outcome_queries(&jobs);

    let start_cold = Instant::now();
    let history = client
        .typed::<Value>("schedule.history", json!({"job_id": job_id, "limit": 50}))
        .await
        .unwrap();
    let cold_elapsed = start_cold.elapsed();
    let cold_queries = outcome_queries(&jobs);

    let runs = history["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 50);
    for run in runs {
        assert_eq!(run["outcome"]["status"], "completed", "{run}");
        assert!(run["outcome"]["turn_id"].is_string(), "{run}");
    }
    assert_eq!(
        cold_queries, 50,
        "50 runs should make exactly 50 inputResult calls, got {cold_queries}"
    );
    eprintln!(
        "BENCH 50-run cold history with {total_gap_turns} interleaved turns: {cold_queries} inputResult calls in {cold_elapsed:?}"
    );
    assert!(
        restarted.agent().unwrap().get_session(&sid).is_none(),
        "reading 50 runs on long session must not load it"
    );

    drop(client);
    restarted.shutdown();
    restarted.join().await.unwrap();
    cold_elapsed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_run_history_does_not_scale_with_interleaved_turn_gap() {
    let _ = measure_spaced_fifty_runs(1_000).await;
    let _ = measure_spaced_fifty_runs(10_000).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owed_notification_recovers_after_query_failure_or_timeout_once() {
    let home = home();
    let script = Arc::new(Script::default());
    script.hold("fail-first-check");
    let server = start(home.path(), script.clone()).await;
    let mut watcher = connect(&server).await;
    let mut client = connect(&server).await;
    let jobs = server
        .service::<dim_agent_scheduler::ScheduleJobs>()
        .unwrap();
    watcher
        .typed::<Value>("schedule.subscribe", json!({}))
        .await
        .unwrap();

    let sid = create_session_with(&mut client, home.path(), &["schedule"], true).await;
    let live = server.agent().unwrap().get_session(&sid).unwrap();
    let job_fail = save_session_job(
        &mut client,
        "recover-fail",
        &sid,
        "main",
        "queue",
        "fail-first-check",
    )
    .await;
    let run_fail = run_now(&mut client, &job_fail).await;
    script.wait_for_request("fail-first-check").await;
    let mut frames = Vec::new();
    while frames.len() < 2 {
        let notice = next_schedule_changed(&mut watcher).await;
        if notice["kind"] == "run" && notice["run_id"] == run_fail {
            frames.push(notice);
        }
    }
    assert_eq!(frames[0]["state"], "delivering");
    assert_eq!(frames[1]["state"], "delivered");
    assert_eq!(frames[1]["outcome"]["status"], "pending");
    wait_outcome_checks_idle(&jobs).await;

    holds(home.path()).fail_outcome_queries(1);
    script.release();
    live.idle("main").await.unwrap();
    wait_outcome_checks_idle(&jobs).await;
    let missing_after_fail = tokio::time::timeout(Duration::from_millis(200), watcher.next()).await;
    assert!(
        missing_after_fail.is_err(),
        "failed lookup must stay owed without emitting: {missing_after_fail:?}"
    );

    client
        .rpc(
            "session.submit",
            json!({"sessionId": sid, "branchId": "main", "mode": "queue", "text": "next-turn"}),
        )
        .await
        .unwrap();
    live.idle("main").await.unwrap();
    let recovered = loop {
        let notice = next_schedule_changed(&mut watcher).await;
        if notice["kind"] == "run" && notice["run_id"] == run_fail {
            break notice;
        }
    };
    assert_eq!(recovered["outcome"]["status"], "completed", "{recovered}");
    wait_outcome_checks_idle(&jobs).await;
    client
        .rpc(
            "session.submit",
            json!({"sessionId": sid, "branchId": "main", "mode": "queue", "text": "after-recovered"}),
        )
        .await
        .unwrap();
    live.idle("main").await.unwrap();
    let dup = tokio::time::timeout(Duration::from_millis(200), watcher.next()).await;
    assert!(
        dup.is_err(),
        "recovered owed run must notify only once: {dup:?}"
    );

    script.hold("timeout-first-check");
    let job_timeout = save_session_job(
        &mut client,
        "recover-timeout",
        &sid,
        "main",
        "queue",
        "timeout-first-check",
    )
    .await;
    let run_timeout = run_now(&mut client, &job_timeout).await;
    script.wait_for_request("timeout-first-check").await;
    let mut frames2 = Vec::new();
    while frames2.len() < 2 {
        let notice = next_schedule_changed(&mut watcher).await;
        if notice["kind"] == "run" && notice["run_id"] == run_timeout {
            frames2.push(notice);
        }
    }
    assert_eq!(frames2[1]["outcome"]["status"], "pending");
    wait_outcome_checks_idle(&jobs).await;

    let hold = holds(home.path()).hold_next_outcome_query();
    let entered = hold.read.notified();
    tokio::pin!(entered);
    script.release();
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("turn-end check entered outcome query");
    live.idle("main").await.unwrap();
    wait_outcome_checks_idle(&jobs).await;
    hold.release();

    let history = client
        .typed::<Value>("schedule.history", json!({"job_id": job_timeout}))
        .await
        .unwrap();
    assert_eq!(
        history["runs"][0]["outcome"]["status"], "completed",
        "{history}"
    );
    let no_read_notice = tokio::time::timeout(Duration::from_millis(250), watcher.next()).await;
    assert!(
        no_read_notice.is_err(),
        "reading history must stay read-only and must not emit notifications: {no_read_notice:?}"
    );

    client
        .rpc(
            "session.submit",
            json!({"sessionId": sid, "branchId": "main", "mode": "queue", "text": "trigger-branch-activity"}),
        )
        .await
        .unwrap();
    live.idle("main").await.unwrap();
    let recovered_by_activity = loop {
        let notice = next_schedule_changed(&mut watcher).await;
        if notice["kind"] == "run" && notice["run_id"] == run_timeout {
            break notice;
        }
    };
    assert_eq!(
        recovered_by_activity["outcome"]["status"], "completed",
        "{recovered_by_activity}"
    );

    client
        .rpc(
            "session.submit",
            json!({"sessionId": sid, "branchId": "main", "mode": "queue", "text": "after-activity-recovery"}),
        )
        .await
        .unwrap();
    live.idle("main").await.unwrap();
    wait_outcome_checks_idle(&jobs).await;
    let dup2 = tokio::time::timeout(Duration::from_millis(200), watcher.next()).await;
    assert!(
        dup2.is_err(),
        "run settled via subsequent branch activity must notify only once: {dup2:?}"
    );

    drop(watcher);
    drop(client);
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notification_table_skips_known_settled_runs_on_subsequent_turns() {
    let home = home();
    let script = Arc::new(Script::default());
    let server = start(home.path(), script.clone()).await;
    let mut client = connect(&server).await;

    let sid = create_session_with(&mut client, home.path(), &["schedule"], true).await;
    let job_id = save_session_job(&mut client, "old", &sid, "main", "queue", "old run").await;
    let run_id = run_now(&mut client, &job_id).await;
    let done = outcome_settled(&mut client, &job_id, &run_id).await;
    assert_eq!(done["outcome"]["status"], "completed");

    drop(client);
    server.shutdown();
    server.join().await.unwrap();

    let restarted = start(home.path(), Arc::new(Script::default())).await;
    let mut watcher = connect(&restarted).await;
    let mut client = connect(&restarted).await;
    watcher
        .typed::<Value>("schedule.subscribe", json!({}))
        .await
        .unwrap();
    let jobs = restarted
        .service::<dim_agent_scheduler::ScheduleJobs>()
        .unwrap();

    client
        .rpc("session.attach", json!({"sessionId": sid}))
        .await
        .unwrap();
    let live = restarted.agent().unwrap().get_session(&sid).unwrap();

    let run2 = run_now(&mut client, &job_id).await;
    loop {
        let frame = next_schedule_changed(&mut watcher).await;
        if frame["kind"] == "run" && frame["run_id"] == run_id {
            panic!("old settled run must not re-notify after restart: {frame}");
        }
        if frame["kind"] == "run"
            && frame["run_id"] == run2
            && frame["outcome"]["status"] == "completed"
        {
            break;
        }
    }
    wait_outcome_checks_idle(&jobs).await;

    reset_outcome_queries(&jobs);
    client
        .rpc(
            "session.submit",
            json!({"sessionId": sid, "branchId": "main", "mode": "queue", "text": "ordinary"}),
        )
        .await
        .unwrap();
    live.idle("main").await.unwrap();
    wait_outcome_checks_idle(&jobs).await;
    let extra = tokio::time::timeout(Duration::from_millis(200), watcher.next()).await;
    if let Ok(Ok(Message::Notice { method, params })) = extra
        && method == "schedule.changed"
    {
        assert_ne!(
            params["run_id"], run_id,
            "old settled run must not re-notify on ordinary turns: {params}"
        );
    }
    assert_eq!(
        outcome_queries(&jobs),
        0,
        "subsequent turns must not query when no runs are owed"
    );

    drop(watcher);
    drop(client);
    restarted.shutdown();
    restarted.join().await.unwrap();
}

async fn seed_fifty_distinct_sessions(
    home_path: &Path,
    config: ServerConfig,
    label: &str,
) -> Duration {
    let server = start_configured(home_path, Arc::new(Script::default()), config.clone()).await;
    let mut client = connect(&server).await;

    let saved = client
        .typed::<Value>(
            "schedule.save",
            json!({
                "job": {
                    "name": "fifty-launch",
                    "schedule": {"every_minutes": 60},
                    "prompt": "quick launch",
                    "target": {"kind": "launch", "cwd": home_path, "max_run_minutes": 5},
                }
            }),
        )
        .await
        .unwrap();
    let job_id = saved["job"]["id"].as_str().unwrap().to_owned();

    let store = server
        .service::<dim_app_server::storage::SessionStore>()
        .unwrap();
    let mut seeded = Vec::with_capacity(50);
    for i in 0..50 {
        let sid = create_session_with(&mut client, home_path, &["schedule"], true).await;
        client
            .rpc("session.close", json!({"sessionId": sid}))
            .await
            .unwrap();
        let timeline = dim_agent_capabilities::timeline_tree::read::stored_history(
            server.root().clone(),
            dim_agent_runtime::TimelineKey {
                session_id: sid.clone(),
                branch_id: "main".into(),
            },
            store.timeline_store(),
        )
        .await
        .unwrap();
        let run_id = format!("launch-50-{i:02}");
        let msg = timeline
            .append(EventDraft::from(EventKind::InputMessage(InputMessageData {
                submission_id: Some(format!("scheduler:{run_id}")),
                blocks: vec![InputBlock::Raw {
                    text: format!(
                        "<dim-scheduler kind=\"scheduled-run\" job=\"{job_id}\" run=\"{run_id}\">fifty-launch</dim-scheduler>"
                    ),
                    key: None,
                    retire: false,
                }],
                ..Default::default()
            })))
            .unwrap();
        let turn_id = format!("launch-turn-{i:02}");
        let ended = timeline
            .append_batch(vec![
                EventDraft::from(EventKind::TurnStart(TurnStartData {
                    turn_id: turn_id.clone(),
                })),
                EventDraft::from(EventKind::InputConsumed(InputConsumedData {
                    input_id: msg.id.clone(),
                })),
                EventDraft::from(EventKind::TurnEnd(TurnEndData {
                    turn_id,
                    outcome: TurnOutcome::Completed {
                        reason: "end_turn".into(),
                    },
                })),
            ])
            .unwrap()
            .pop()
            .unwrap();
        timeline.published(ended.sequence).await.unwrap();
        seeded.push((run_id, sid, msg.id.clone()));
    }

    drop(client);
    server.shutdown();
    server.join().await.unwrap();

    let records_server =
        start_configured(home_path, Arc::new(Script::default()), config.clone()).await;
    let records = records_server
        .service::<dim_agent_capabilities::file_storage::plugin_records::PluginRecords>()
        .unwrap();
    let page = records
        .read(
            dim_agent_capabilities::file_storage::plugin_records::ReadRecords {
                store: "scheduler".into(),
                limit: 0,
                at: None,
                after: None,
            },
        )
        .await
        .unwrap();
    let changes: Vec<_> = seeded
        .iter()
        .enumerate()
        .map(|(i, (run_id, sid, input_id))| {
            dim_agent_capabilities::file_storage::plugin_records::RecordChange::Insert {
                key: format!("run/{run_id}"),
                body: json!({
                    "run_id": run_id,
                    "job_id": job_id,
                    "window": "manual",
                    "state": "delivered",
                    "deadline_at": "2030-01-01T01:00:00.000Z",
                    "session_id": sid,
                    "branch_id": "main",
                    "session_origin": "launch",
                    "policy": {"preset": "read-only"},
                    "input_event_id": input_id,
                    "submission_id": format!("scheduler:{run_id}"),
                    "created_at": format!("2026-01-01T00:00:{:02}.000Z", i),
                    "ended_at": format!("2026-01-01T00:00:{:02}.500Z", i),
                    "detail": "",
                })
                .to_string(),
            }
        })
        .collect();
    records
        .commit(
            dim_agent_capabilities::file_storage::plugin_records::CommitRecords {
                store: "scheduler".into(),
                base: page.revision,
                changes,
            },
        )
        .await
        .unwrap();
    records_server.shutdown();
    records_server.join().await.unwrap();

    let restarted = start_configured(home_path, Arc::new(Script::default()), config).await;
    let mut client = connect(&restarted).await;
    let start_read = Instant::now();
    let history = client
        .typed::<Value>("schedule.history", json!({"job_id": job_id, "limit": 50}))
        .await
        .unwrap();
    let elapsed = start_read.elapsed();
    let runs = history["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 50);
    for run in runs {
        assert_eq!(run["outcome"]["status"], "completed", "{run}");
    }
    for (_, sid, _) in &seeded {
        assert!(
            restarted.agent().unwrap().get_session(sid).is_none(),
            "50-session history read must not load session {sid}"
        );
    }
    eprintln!("BENCH {label} 50-run 50-distinct-sessions cold history: {elapsed:?}");

    drop(client);
    restarted.shutdown();
    restarted.join().await.unwrap();
    elapsed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_runs_across_fifty_sessions_sqlite_cold_read() {
    let home = home();
    let _ = seed_fifty_distinct_sessions(home.path(), ServerConfig::default(), "sqlite").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL database via DIM_TEST_POSTGRES_URL_FILE"]
async fn postgres_fifty_runs_across_fifty_sessions_cold_read() {
    let (pg, schema, url_file) = isolated_postgres_schema().await;
    let home = home();
    let config = ServerConfig {
        session_postgres_url_file: Some(url_file.to_path_buf()),
        database_path: Some(home.path().join("local.sqlite")),
        ..Default::default()
    };
    let _ = seed_fifty_distinct_sessions(home.path(), config, "postgres").await;
    let _ = pg
        .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .await;
}

async fn isolated_postgres_schema() -> (tokio_postgres::Client, String, tempfile::TempPath) {
    let base_url = std::fs::read_to_string(
        std::env::var_os("DIM_TEST_POSTGRES_URL_FILE").expect("DIM_TEST_POSTGRES_URL_FILE"),
    )
    .expect("read DIM_TEST_POSTGRES_URL_FILE")
    .trim()
    .to_owned();
    let schema = format!("sched_out_{}", uuid::Uuid::new_v4().simple());
    let (client, connection) = tokio_postgres::connect(&base_url, tokio_postgres::NoTls)
        .await
        .expect("connect postgres");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
        .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
        .await
        .expect("create isolated schema");
    let mut parsed = url::Url::parse(&base_url).expect("parse postgres url");
    parsed
        .query_pairs_mut()
        .append_pair("options", &format!("-csearch_path={schema}"));
    let mut file = tempfile::NamedTempFile::new().expect("temp pg url file");
    std::io::Write::write_all(&mut file, parsed.as_str().as_bytes()).unwrap();
    (client, schema, file.into_temp_path())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL database via DIM_TEST_POSTGRES_URL_FILE"]
async fn postgres_two_processes_derive_outcome_without_opening_session_and_keep_main_row_schema() {
    let (pg, schema, url_file) = isolated_postgres_schema().await;
    let home_a = home();
    let home_b = home();
    let pg_config = |path: &Path| ServerConfig {
        session_postgres_url_file: Some(url_file.to_path_buf()),
        database_path: Some(path.join("local.sqlite")),
        ..Default::default()
    };

    let script_a = Arc::new(Script::default());
    let server_a =
        start_configured(home_a.path(), script_a.clone(), pg_config(home_a.path())).await;
    let server_b = start_configured(
        home_b.path(),
        Arc::new(Script::default()),
        pg_config(home_b.path()),
    )
    .await;
    let mut client_a = connect(&server_a).await;
    let mut client_b = connect(&server_b).await;

    let sid = create_session_with(&mut client_a, home_a.path(), &["schedule"], true).await;
    let job_id = save_session_job(&mut client_a, "pg-job", &sid, "main", "queue", "run on A").await;
    let run_id = run_now(&mut client_a, &job_id).await;
    let done_a = outcome_settled(&mut client_a, &job_id, &run_id).await;
    assert_eq!(done_a["outcome"]["status"], "completed", "{done_a}");

    script_a.push_failure(Some(ModelFailureKind::QuotaExhausted), "pg quota exhausted");
    let fail_run_id = run_now(&mut client_a, &job_id).await;
    let fail_a = outcome_settled(&mut client_a, &job_id, &fail_run_id).await;
    assert_eq!(fail_a["outcome"]["status"], "failed", "{fail_a}");
    assert_eq!(
        fail_a["outcome"]["reason_code"], "quota_exhausted",
        "{fail_a}"
    );

    refresh(&server_b).await;

    assert!(
        server_b.agent().unwrap().get_session(&sid).is_none(),
        "process B must not have session loaded"
    );
    let history_b = client_b
        .typed::<Value>("schedule.history", json!({"job_id": job_id}))
        .await
        .unwrap();
    let done_b = history_b["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"] == run_id)
        .unwrap();
    assert_eq!(done_b["outcome"]["status"], "completed", "{done_b}");
    assert_eq!(done_b["outcome"]["turn_id"], done_a["outcome"]["turn_id"]);
    let fail_b = history_b["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["run_id"] == fail_run_id)
        .unwrap();
    assert_eq!(fail_b["outcome"]["status"], "failed", "{fail_b}");
    assert_eq!(
        fail_b["outcome"]["reason_code"], "quota_exhausted",
        "{fail_b}"
    );
    assert!(
        server_b.agent().unwrap().get_session(&sid).is_none(),
        "reading outcome on process B must not open the session"
    );

    let row = pg
        .query_one(
            &format!(
                "SELECT body FROM \"{schema}\".plugin_records WHERE store='scheduler' AND key=$1"
            ),
            &[&format!("run/{run_id}")],
        )
        .await
        .expect("run row in postgres");
    let body: Value = serde_json::from_str(row.get::<_, &str>(0)).unwrap();
    assert!(
        body.get("outcome").is_none(),
        "PG plugin_records row must not contain outcome: {body}"
    );
    let parsed: dim_agent_scheduler::Delivery = serde_json::from_value(body.clone()).unwrap();
    assert_eq!(parsed.validate(), Ok(()));

    drop(client_a);
    drop(client_b);
    server_a.shutdown();
    server_b.shutdown();
    server_a.join().await.unwrap();
    server_b.join().await.unwrap();
    let _ = pg
        .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupt_turn_end_omits_only_that_run_outcome_without_failing_history() {
    let home = home();
    let script = Arc::new(Script::default());
    let server = start(home.path(), script.clone()).await;
    let mut client = connect(&server).await;

    let sid = create_session_with(&mut client, home.path(), &["schedule"], true).await;
    let job_id = save_session_job(&mut client, "corrupt-job", &sid, "main", "queue", "run").await;

    let run_ok = run_now(&mut client, &job_id).await;
    let done_ok = outcome_settled(&mut client, &job_id, &run_ok).await;
    assert_eq!(done_ok["outcome"]["status"], "completed", "{done_ok}");

    let run_bad = run_now(&mut client, &job_id).await;
    let done_bad = outcome_settled(&mut client, &job_id, &run_bad).await;
    assert_eq!(done_bad["outcome"]["status"], "completed", "{done_bad}");
    let bad_turn_id = done_bad["outcome"]["turn_id"].as_str().unwrap().to_owned();
    let bad_input_id = done_bad["input_event_id"].as_str().unwrap().to_owned();

    client
        .rpc("session.close", json!({"sessionId": sid}))
        .await
        .unwrap();
    {
        let conn = rusqlite::Connection::open(home.path().join("dimcode.sqlite")).unwrap();
        let updated = conn
            .execute(
                "UPDATE timeline_events SET body = json_set(body, '$.record.event.data.status', 'unknown_status') WHERE session_id = ?1 AND branch_id = 'main' AND kind = 'turn/end' AND json_extract(body, '$.record.event.data.turn_id') = ?2",
                rusqlite::params![sid, bad_turn_id],
            )
            .unwrap();
        assert_eq!(updated, 1);
    }

    let sessions = server
        .service::<dim_agent_capabilities::Sessions>()
        .unwrap();
    let direct_err = sessions
        .input_result(dim_agent_capabilities::InputResultRequest {
            session_id: sid.clone(),
            branch_id: "main".into(),
            input_id: bad_input_id,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            direct_err,
            dim_agent_capabilities::SessionsError::Failed { .. }
        ),
        "corrupt turn/end must fail inputResult cleanly: {direct_err:?}"
    );

    let history = client
        .typed::<Value>("schedule.history", json!({"job_id": job_id}))
        .await
        .unwrap();
    let runs = history["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2, "{history}");
    let ok_view = runs.iter().find(|r| r["run_id"] == run_ok).unwrap();
    let bad_view = runs.iter().find(|r| r["run_id"] == run_bad).unwrap();
    assert_eq!(ok_view["outcome"]["status"], "completed", "{ok_view}");
    assert!(
        bad_view.get("outcome").is_none(),
        "only the corrupt run should omit outcome: {bad_view}"
    );

    let listed = client
        .typed::<Value>("schedule.list", json!({}))
        .await
        .unwrap();
    let item = listed["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["id"] == job_id)
        .unwrap();
    assert!(item["last_run"].get("outcome").is_none(), "{item}");

    drop(client);
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_history_read_does_not_re_emit_settled_notification() {
    let home = home();
    let script = Arc::new(Script::default());
    script.hold("overlap-run");
    let server = start(home.path(), script.clone()).await;
    let mut watcher = connect(&server).await;
    let mut client = connect(&server).await;
    let mut reader = connect(&server).await;
    let jobs = server
        .service::<dim_agent_scheduler::ScheduleJobs>()
        .unwrap();
    watcher
        .typed::<Value>("schedule.subscribe", json!({}))
        .await
        .unwrap();

    let sid = create_session_with(&mut client, home.path(), &["schedule"], true).await;
    let job_id =
        save_session_job(&mut client, "overlap", &sid, "main", "queue", "overlap-run").await;
    let run_id = run_now(&mut client, &job_id).await;
    script.wait_for_request("overlap-run").await;

    let mut initial = Vec::new();
    while initial.len() < 2 {
        let notice = next_schedule_changed(&mut watcher).await;
        if notice["kind"] == "run" && notice["run_id"] == run_id {
            initial.push(notice);
        }
    }
    assert_eq!(initial[0]["state"], "delivering");
    assert_eq!(initial[1]["state"], "delivered");
    assert_eq!(initial[1]["outcome"]["status"], "pending");
    wait_outcome_checks_idle(&jobs).await;

    let hold = holds(home.path()).hold_next_after_outcome_query();
    let entered = hold.read.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let job_clone = job_id.clone();
    let read_task = tokio::spawn(async move {
        reader
            .typed::<Value>("schedule.history", json!({"job_id": job_clone}))
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("history read paused after seeing pending");

    script.release();
    let settled_frame = loop {
        let notice = next_schedule_changed(&mut watcher).await;
        if notice["kind"] == "run" && notice["run_id"] == run_id {
            break notice;
        }
    };
    assert_eq!(settled_frame["outcome"]["status"], "completed");

    hold.release();
    let stale_history = tokio::time::timeout(Duration::from_secs(5), read_task)
        .await
        .expect("paused history read finished")
        .unwrap();
    assert_eq!(
        stale_history["runs"][0]["outcome"]["status"], "pending",
        "{stale_history}"
    );
    wait_outcome_checks_idle(&jobs).await;

    let duplicate = tokio::time::timeout(Duration::from_millis(250), watcher.next()).await;
    assert!(
        duplicate.is_err(),
        "stale overlapping history read must not emit a duplicate settled notification: {duplicate:?}"
    );

    drop(watcher);
    drop(client);
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable PostgreSQL database via DIM_TEST_POSTGRES_URL_FILE"]
async fn postgres_process_b_reading_pending_never_emits_and_reads_settled_outcome() {
    let (pg, schema, url_file) = isolated_postgres_schema().await;
    let home_a = home();
    let home_b = home();
    let pg_config = |path: &Path| ServerConfig {
        session_postgres_url_file: Some(url_file.to_path_buf()),
        database_path: Some(path.join("local.sqlite")),
        ..Default::default()
    };

    let script_a = Arc::new(Script::default());
    script_a.hold("pg-owner-only-notify");
    let server_a =
        start_configured(home_a.path(), script_a.clone(), pg_config(home_a.path())).await;
    let server_b = start_configured(
        home_b.path(),
        Arc::new(Script::default()),
        pg_config(home_b.path()),
    )
    .await;
    let mut watcher_a = connect(&server_a).await;
    let mut watcher_b = connect(&server_b).await;
    let mut client_a = connect(&server_a).await;
    let mut client_b = connect(&server_b).await;
    let jobs_b = server_b
        .service::<dim_agent_scheduler::ScheduleJobs>()
        .unwrap();

    watcher_a
        .typed::<Value>("schedule.subscribe", json!({}))
        .await
        .unwrap();
    watcher_b
        .typed::<Value>("schedule.subscribe", json!({}))
        .await
        .unwrap();

    let sid = create_session_with(&mut client_a, home_a.path(), &["schedule"], true).await;
    let job_id = save_session_job(
        &mut client_a,
        "pg-owner-only",
        &sid,
        "main",
        "queue",
        "pg-owner-only-notify",
    )
    .await;
    let run_id = run_now(&mut client_a, &job_id).await;
    script_a.wait_for_request("pg-owner-only-notify").await;

    let mut a_frames = Vec::new();
    while a_frames.len() < 2 {
        let notice = next_schedule_changed(&mut watcher_a).await;
        if notice["kind"] == "run" && notice["run_id"] == run_id {
            a_frames.push(notice);
        }
    }
    assert_eq!(a_frames[1]["outcome"]["status"], "pending");

    refresh(&server_b).await;
    let b_before = client_b
        .typed::<Value>("schedule.history", json!({"job_id": job_id}))
        .await
        .unwrap();
    assert_eq!(b_before["runs"][0]["outcome"]["status"], "pending");
    wait_outcome_checks_idle(&jobs_b).await;

    script_a.release();
    let a_done = loop {
        let notice = next_schedule_changed(&mut watcher_a).await;
        if notice["kind"] == "run" && notice["run_id"] == run_id {
            break notice;
        }
    };
    assert_eq!(a_done["outcome"]["status"], "completed", "{a_done}");

    let a_extra = tokio::time::timeout(Duration::from_millis(250), watcher_a.next()).await;
    assert!(
        a_extra.is_err(),
        "process A should emit only one settled frame: {a_extra:?}"
    );

    let b_after = client_b
        .typed::<Value>("schedule.history", json!({"job_id": job_id}))
        .await
        .unwrap();
    assert_eq!(
        b_after["runs"][0]["outcome"]["status"], "completed",
        "{b_after}"
    );
    wait_outcome_checks_idle(&jobs_b).await;

    while let Ok(Ok(Message::Notice { method, params })) =
        tokio::time::timeout(Duration::from_millis(250), watcher_b.next()).await
    {
        if method == "schedule.changed" && params["kind"] == "run" {
            panic!("process B must never emit run outcome notifications: {params}");
        }
    }

    drop(watcher_a);
    drop(watcher_b);
    drop(client_a);
    drop(client_b);
    server_a.shutdown();
    server_b.shutdown();
    server_a.join().await.unwrap();
    server_b.join().await.unwrap();
    let _ = pg
        .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn editing_first_of_48_queued_runs_coalesces_checks_and_keeps_history_complete() {
    let home = home();
    let script = Arc::new(Script::default());
    script.hold("carrier-48");
    let server = start(home.path(), script.clone()).await;
    let mut client = connect(&server).await;
    let jobs = server
        .service::<dim_agent_scheduler::ScheduleJobs>()
        .unwrap();

    let sid = create_session_with(&mut client, home.path(), &["schedule"], true).await;
    client
        .rpc(
            "session.submit",
            json!({"sessionId": sid, "branchId": "main", "mode": "queue", "text": "carrier-48"}),
        )
        .await
        .unwrap();
    script.wait_for_request("carrier-48").await;

    let job_id = save_session_job(&mut client, "queue-48", &sid, "main", "queue", "queued").await;
    let mut first_input_id = None;
    for i in 0..48 {
        let run_id = run_now(&mut client, &job_id).await;
        let delivered = settled(&mut client, &job_id, &run_id).await;
        assert_eq!(delivered["state"], "delivered", "run {i}: {delivered}");
        if i == 0 {
            first_input_id = Some(delivered["input_event_id"].as_str().unwrap().to_owned());
        }
    }
    wait_outcome_checks_idle(&jobs).await;
    reset_outcome_queries(&jobs);

    client
        .rpc(
            "session.input.update",
            json!({
                "sessionId": sid,
                "branchId": "main",
                "inputId": first_input_id.unwrap(),
                "user": {"content": [{"type": "text", "text": "edited-head"}]},
            }),
        )
        .await
        .unwrap();

    let history = client
        .typed::<Value>("schedule.history", json!({"job_id": job_id, "limit": 50}))
        .await
        .unwrap();
    wait_outcome_checks_idle(&jobs).await;
    let total_queries = outcome_queries(&jobs);

    let runs = history["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 48, "{history}");
    let with_outcome = runs
        .iter()
        .filter(|run| run["outcome"]["status"] == "pending")
        .count();
    assert_eq!(
        with_outcome, 48,
        "all 48 runs must carry pending outcome during head edit (total_queries={total_queries})"
    );
    assert!(
        total_queries <= 48 * 4,
        "editing head of 48 queued runs must stay O(N), got {total_queries} queries"
    );

    script.release();
    drop(client);
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delivering_48_runs_during_held_turn_checks_only_new_run_and_notifies_all_once() {
    let home = home();
    let script = Arc::new(Script::default());
    script.hold("carrier-deliver-48");
    let server = start(home.path(), script.clone()).await;
    let mut watcher = connect(&server).await;
    let mut client = connect(&server).await;
    let jobs = server
        .service::<dim_agent_scheduler::ScheduleJobs>()
        .unwrap();
    watcher
        .typed::<Value>("schedule.subscribe", json!({}))
        .await
        .unwrap();

    let sid = create_session_with(&mut client, home.path(), &["schedule"], true).await;
    let live = server.agent().unwrap().get_session(&sid).unwrap();
    client
        .rpc(
            "session.submit",
            json!({"sessionId": sid, "branchId": "main", "mode": "queue", "text": "carrier-deliver-48"}),
        )
        .await
        .unwrap();
    script.wait_for_request("carrier-deliver-48").await;

    let job_id = save_session_job(
        &mut client,
        "deliver-48",
        &sid,
        "main",
        "queue",
        "queued-48",
    )
    .await;
    wait_outcome_checks_idle(&jobs).await;
    reset_outcome_queries(&jobs);

    let mut run_ids = std::collections::HashSet::with_capacity(48);
    for _ in 0..48 {
        let run_id = run_now(&mut client, &job_id).await;
        let mut saw_delivering = false;
        loop {
            let notice = next_schedule_changed(&mut watcher).await;
            if notice["kind"] == "run" && notice["run_id"] == run_id {
                if notice["state"] == "delivering" {
                    saw_delivering = true;
                } else if notice["state"] == "delivered" {
                    assert_eq!(notice["outcome"]["status"], "pending", "{notice}");
                    break;
                }
            }
        }
        assert!(saw_delivering, "missing delivering frame for {run_id}");
        wait_outcome_checks_idle(&jobs).await;
        run_ids.insert(run_id);
    }

    let delivery_queries = outcome_queries(&jobs);
    assert!(
        delivery_queries <= 48 * 2,
        "delivering 48 runs during a held turn must check only the new run, got {delivery_queries} queries"
    );

    script.release();
    let mut settled_runs = std::collections::HashSet::with_capacity(48);
    while settled_runs.len() < run_ids.len() {
        let notice = next_schedule_changed(&mut watcher).await;
        if notice["kind"] == "run"
            && notice["state"] == "delivered"
            && notice["outcome"]["status"] != "pending"
        {
            let run_id = notice["run_id"].as_str().unwrap().to_owned();
            assert_eq!(notice["outcome"]["status"], "completed", "{notice}");
            assert!(
                run_ids.contains(&run_id),
                "unexpected run notification: {notice}"
            );
            assert!(
                settled_runs.insert(run_id.clone()),
                "duplicate settled notification for {run_id}: {notice}"
            );
        }
    }
    live.idle("main").await.unwrap();
    wait_outcome_checks_idle(&jobs).await;

    let extra = tokio::time::timeout(Duration::from_millis(250), watcher.next()).await;
    assert!(
        extra.is_err(),
        "48 settled runs must emit zero duplicate notifications: {extra:?}"
    );

    drop(watcher);
    drop(client);
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branch_check_rechecks_when_turn_ends_during_pending_lookup_and_emits_once() {
    let home = home();
    let script = Arc::new(Script::default());
    script.hold("recheck-mid-pass");
    let server = start(home.path(), script.clone()).await;
    let mut watcher = connect(&server).await;
    let mut client = connect(&server).await;
    let jobs = server
        .service::<dim_agent_scheduler::ScheduleJobs>()
        .unwrap();
    watcher
        .typed::<Value>("schedule.subscribe", json!({}))
        .await
        .unwrap();

    let sid = create_session_with(&mut client, home.path(), &["schedule"], true).await;
    let live = server.agent().unwrap().get_session(&sid).unwrap();
    let job_id = save_session_job(
        &mut client,
        "recheck",
        &sid,
        "main",
        "queue",
        "recheck-mid-pass",
    )
    .await;
    let run_id = run_now(&mut client, &job_id).await;
    script.wait_for_request("recheck-mid-pass").await;

    let mut initial = Vec::new();
    while initial.len() < 2 {
        let notice = next_schedule_changed(&mut watcher).await;
        if notice["kind"] == "run" && notice["run_id"] == run_id {
            initial.push(notice);
        }
    }
    assert_eq!(initial[0]["state"], "delivering");
    assert_eq!(initial[1]["state"], "delivered");
    assert_eq!(initial[1]["outcome"]["status"], "pending");
    wait_outcome_checks_idle(&jobs).await;

    let queued = client
        .rpc(
            "session.submit",
            json!({
                "sessionId": sid,
                "branchId": "main",
                "mode": "queue",
                "text": "withdraw-to-trigger-branch-check",
            }),
        )
        .await
        .unwrap();
    let queued_id = queued["event"]["id"].as_str().unwrap().to_owned();

    let hold = holds(home.path()).hold_next_after_outcome_query();
    let entered = hold.read.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    client
        .rpc(
            "session.input.withdraw",
            json!({
                "sessionId": sid,
                "branchId": "main",
                "inputId": queued_id,
            }),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("branch check paused after seeing pending");

    script.release();
    live.idle("main").await.unwrap();
    hold.release();

    let settled_frame = loop {
        let notice = next_schedule_changed(&mut watcher).await;
        if notice["kind"] == "run" && notice["run_id"] == run_id {
            break notice;
        }
    };
    assert_eq!(settled_frame["state"], "delivered", "{settled_frame}");
    assert_eq!(
        settled_frame["outcome"]["status"], "completed",
        "{settled_frame}"
    );
    wait_outcome_checks_idle(&jobs).await;

    let duplicate = tokio::time::timeout(Duration::from_millis(250), watcher.next()).await;
    assert!(
        duplicate.is_err(),
        "rechecked branch pass must emit only one settled notification: {duplicate:?}"
    );

    drop(watcher);
    drop(client);
    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prune_after_snapshot_keeps_newly_delivered_owed_run_and_notifies_once() {
    let home = home();
    let script = Arc::new(Script::default());
    script.hold("hold-prune-race");
    let server = start(home.path(), script.clone()).await;
    retention(home.path(), 0).await;

    let mut watcher = connect(&server).await;
    let mut client = connect(&server).await;
    let jobs = server
        .service::<dim_agent_scheduler::ScheduleJobs>()
        .unwrap();
    watcher
        .typed::<Value>("schedule.subscribe", json!({}))
        .await
        .unwrap();

    let sid_first = create_session_with(&mut client, home.path(), &["schedule"], true).await;
    let sid_second = create_session_with(&mut client, home.path(), &["schedule"], true).await;
    let live_first = server.agent().unwrap().get_session(&sid_first).unwrap();
    let live_second = server.agent().unwrap().get_session(&sid_second).unwrap();

    let job_first = save_session_job(
        &mut client,
        "prune-first",
        &sid_first,
        "main",
        "queue",
        "hold-prune-race-1",
    )
    .await;
    let job_second = save_session_job(
        &mut client,
        "prune-second",
        &sid_second,
        "main",
        "queue",
        "hold-prune-race-2",
    )
    .await;
    let dummy_job = save_session_job(
        &mut client,
        "prune-trigger",
        &sid_first,
        "main",
        "queue",
        "unused",
    )
    .await;

    let before_first = signals(home.path()).retention();
    let first_run = run_now(&mut client, &job_first).await;
    script.wait_for_request("hold-prune-race-1").await;
    loop {
        let notice = next_schedule_changed(&mut watcher).await;
        if notice["kind"] == "run"
            && notice["run_id"] == first_run
            && notice["state"] == "delivered"
        {
            assert_eq!(notice["outcome"]["status"], "pending", "{notice}");
            break;
        }
    }
    wait_outcome_checks_idle(&jobs).await;
    retention(home.path(), before_first + 1).await;

    let hold = holds(home.path()).hold_next_owed_prune();
    let entered = hold.read.notified();
    tokio::pin!(entered);
    entered.as_mut().enable();
    let before_delete_prune = signals(home.path()).retention();
    client
        .typed::<Value>("schedule.delete", json!({"job_id": dummy_job}))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("retention paused after reading snapshot and before pruning owed");

    let second_run = run_now(&mut client, &job_second).await;
    script.wait_for_request("hold-prune-race-2").await;
    let mut second_initial = Vec::new();
    while second_initial.len() < 2 {
        let notice = next_schedule_changed(&mut watcher).await;
        if notice["kind"] == "run" && notice["run_id"] == second_run {
            second_initial.push(notice);
        }
    }
    assert_eq!(
        second_initial[0]["state"], "delivering",
        "{second_initial:?}"
    );
    assert_eq!(
        second_initial[1]["state"], "delivered",
        "{second_initial:?}"
    );
    assert_eq!(
        second_initial[1]["outcome"]["status"], "pending",
        "{second_initial:?}"
    );
    wait_outcome_checks_idle(&jobs).await;

    hold.release();
    retention(home.path(), before_delete_prune).await;

    script.release();
    live_first.idle("main").await.unwrap();
    live_second.idle("main").await.unwrap();

    let history = client
        .typed::<Value>(
            "schedule.history",
            json!({"job_id": job_second, "limit": 10}),
        )
        .await
        .unwrap();
    let record = history["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["run_id"] == second_run)
        .expect("newly delivered run record must remain in history");
    assert_eq!(record["state"], "delivered", "{record}");
    assert_eq!(record["outcome"]["status"], "completed", "{record}");

    let settled = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notice = next_schedule_changed(&mut watcher).await;
            if notice["kind"] == "run" && notice["run_id"] == second_run {
                return notice;
            }
        }
    })
    .await
    .expect("newly delivered run must still emit its settled schedule.changed notification");
    assert_eq!(settled["state"], "delivered", "{settled}");
    assert_eq!(settled["outcome"]["status"], "completed", "{settled}");
    wait_outcome_checks_idle(&jobs).await;

    let duplicate = tokio::time::timeout(Duration::from_millis(250), async {
        loop {
            let notice = next_schedule_changed(&mut watcher).await;
            if notice["kind"] == "run" && notice["run_id"] == second_run {
                return notice;
            }
        }
    })
    .await;
    assert!(
        duplicate.is_err(),
        "newly delivered run must emit only one settled notification: {duplicate:?}"
    );

    drop(watcher);
    drop(client);
    server.shutdown();
    server.join().await.unwrap();
}
