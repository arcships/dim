use super::*;
use dim_agent_capabilities::{
    defaults::{self, adapters::EchoModel},
    host::{ModelDriver, ModelStream},
    model_provider::ModelProviderPlugin,
    workspace_tools::WorkspaceToolsConfig,
};
use dim_agent_types::ModelRequest;
use std::sync::Mutex;

#[derive(Default)]
struct RecordingModel {
    requests: Mutex<Vec<ModelRequest>>,
}

impl ModelDriver for RecordingModel {
    fn invoke(
        &self,
        request: Arc<ModelRequest>,
        connection: dim_agent_capabilities::host::ModelConnection,
        cancel: CancellationToken,
    ) -> HostFuture<'_, ModelStream> {
        self.requests.lock().unwrap().push((*request).clone());
        EchoModel.invoke(request, connection, cancel)
    }
}

fn enable_project_skill(home: &std::path::Path, name: &str) {
    let root = home.join("work/.agents/skills");
    let root = root.canonicalize().unwrap_or(root);
    let id = format!(
        "workspace:{}:{name}",
        root.to_string_lossy().replace('\\', "/")
    );
    let path = home.join("skills.json");
    let mut document = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({"disabledSkillIds": []}));
    let list = document
        .as_object_mut()
        .unwrap()
        .entry("enabledProjectSkillIds")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .unwrap();
    if !list.iter().any(|entry| entry.as_str() == Some(&id)) {
        list.push(json!(id));
    }
    std::fs::write(path, serde_json::to_string(&document).unwrap()).unwrap();
}

fn write_skill(
    home: &std::path::Path,
    name: &str,
    description: &str,
    body: &str,
    extra_frontmatter: &str,
    enable: bool,
) {
    let dir = home.join("work/.agents/skills").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!(
            "---\nname: {name}\ndescription: {description}\n{extra_frontmatter}---\n\n{body}\n"
        ),
    )
    .unwrap();
    if enable {
        enable_project_skill(home, name);
    }
}

async fn skills_server(home: &std::path::Path) -> (RunningServer, Client, Arc<RecordingModel>) {
    let native = home.join("native");
    std::fs::create_dir_all(home.join("user")).unwrap();
    std::fs::create_dir_all(home.join("work")).unwrap();
    let model = Arc::new(RecordingModel::default());
    let mut builder = AgentBuilder::new(AgentConfig::default());
    defaults::install_local_execution(
        &mut builder,
        ModelProviderPlugin::new,
        WorkspaceToolsConfig {
            boundary: None,
            output_root: native.join("outputs"),
        },
        Default::default(),
    );
    dim_app_server::permissions::rules::install(&mut builder);
    dim_codemode::install(&mut builder);
    dim_agent_questions::install(&mut builder);
    dim_app_server::collaboration::install(&mut builder);
    defaults::mock_model_hosts_with_model(&mut builder, HistoryRenderer::default(), model.clone());
    let server = serve(
        builder,
        ServerConfig {
            product_home: Some(home.into()),
            platform_home: Some(home.join("user")),
            target_home: Some(native.clone()),
            unix_path: Some(native.join("daemon.sock")),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut client =
        Client::new_version_offering(&server, false, 3, &["session.host_config.skills"]).await;
    let provider = uuid::Uuid::new_v4().to_string();
    assert_ok(
        &client
            .rpc(
                "provider.create",
                json!({
                    "providerId":provider,"displayName":"Fixture",
                    "connection":{"driverKind":"openai-compatible","baseUrl":"http://127.0.0.1:9/v1","auth":{"type":"anonymous"}},
                    "models":[{"modelId":"alpha","displayName":"alpha","status":"active",
                        "capabilities":dim_agent_types::CatalogCapabilities::with_limits(32000,2048)}],"enabled":true
                }),
            )
            .await,
    );
    assert_ok(
        &client
            .rpc(
                "provider.select",
                json!({"providerId":provider,"modelId":"alpha"}),
            )
            .await,
    );
    (server, client, model)
}

fn skill_names_in(update: &Value) -> Vec<String> {
    update["availableCommands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|cmd| cmd["name"].as_str())
        .filter(|name| name.starts_with("skill:"))
        .map(str::to_owned)
        .collect()
}

fn last_request_text(model: &RecordingModel) -> String {
    let requests = model.requests.lock().unwrap();
    let request = requests.last().expect("recorded model request");
    serde_json::to_string(&request.messages).unwrap()
}

async fn wait_skills(peer: &mut Peer, expected: &[&str]) -> Value {
    let want: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
    peer.wait_update(|u| {
        u["sessionUpdate"] == "available_commands_update" && skill_names_in(u) == want
    })
    .await;
    peer.updates
        .iter()
        .rev()
        .find(|u| u["sessionUpdate"] == "available_commands_update")
        .unwrap()
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_v1_and_v2_list_execute_and_refresh_session_skills_end_to_end() {
    let home = private_temp_dir("acp-skills-");
    let root = home.path().canonicalize().unwrap();
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    write_skill(
        &root,
        "review-check",
        "Checks review items",
        "REVIEW-CHECK-BODY",
        "",
        true,
    );
    write_skill(
        &root,
        "release-notes",
        "Drafts release notes",
        "RELEASE-NOTES-BODY",
        "",
        true,
    );
    write_skill(
        &root,
        "user-only",
        "Manual user skill",
        "USER-ONLY-BODY",
        "disable-model-invocation: true\n",
        true,
    );
    write_skill(
        &root,
        "disabled-skill",
        "Disabled project skill",
        "DISABLED-BODY",
        "",
        false,
    );
    write_skill(
        &root,
        "hidden-skill",
        "Model only skill",
        "HIDDEN-BODY",
        "user-invocable: false\n",
        true,
    );

    let (server, mut client, model) = skills_server(&root).await;
    let cwd_str = cwd.to_string_lossy().to_string();

    for is_v2 in [false, true] {
        let mut peer = Peer::connect(&server).await;
        if is_v2 {
            peer.initialize().await;
        } else {
            let init = peer.ok("initialize", json!({"protocolVersion":1})).await;
            assert_eq!(init["protocolVersion"], 1);
        }
        let created = peer
            .ok("session/new", json!({"cwd":cwd_str,"mcpServers":[]}))
            .await;
        let id = created["sessionId"].as_str().unwrap().to_owned();
        let listed = wait_skills(
            &mut peer,
            &[
                "skill:release-notes",
                "skill:review-check",
                "skill:user-only",
            ],
        )
        .await;
        let commands = listed["availableCommands"].as_array().unwrap();
        let review = commands
            .iter()
            .find(|cmd| cmd["name"] == "skill:review-check")
            .unwrap();
        assert_eq!(review["description"], "Checks review items");
        assert!(review["input"]["hint"].is_string(), "{review}");
        assert!(
            commands
                .iter()
                .all(|cmd| cmd["name"] != "skill:disabled-skill"
                    && cmd["name"] != "skill:hidden-skill"),
            "{listed}"
        );

        peer.updates.clear();
        if is_v2 {
            peer.ok(
                "session/prompt",
                json!({"sessionId":id,"prompt":[{"type":"text","text":"/skill:review-check"}]}),
            )
            .await;
            peer.wait_update(|u| u["sessionUpdate"] == "state_update" && u["state"] == "idle")
                .await;
        } else {
            let reply = peer
                .ok(
                    "session/prompt",
                    json!({"sessionId":id,"prompt":[{"type":"text","text":"/skill:review-check"}]}),
                )
                .await;
            assert_eq!(reply["stopReason"], "end_turn");
        }
        let bare = last_request_text(&model);
        assert!(bare.contains("REVIEW-CHECK-BODY"), "{bare}");

        peer.updates.clear();
        if is_v2 {
            peer.ok(
                "session/prompt",
                json!({"sessionId":id,"prompt":[{"type":"text","text":"/skill:release-notes summarize diff"}]}),
            )
            .await;
            peer.wait_update(|u| u["sessionUpdate"] == "state_update" && u["state"] == "idle")
                .await;
        } else {
            let reply = peer
                .ok(
                    "session/prompt",
                    json!({"sessionId":id,"prompt":[{"type":"text","text":"/skill:release-notes summarize diff"}]}),
                )
                .await;
            assert_eq!(reply["stopReason"], "end_turn");
        }
        let with_extra = last_request_text(&model);
        assert!(
            with_extra.contains("RELEASE-NOTES-BODY") && with_extra.contains("summarize diff"),
            "{with_extra}"
        );
        assert!(
            peer.updates
                .iter()
                .all(|u| u["sessionUpdate"] != "available_commands_update"),
            "unchanged session must not resend commands: {:?}",
            peer.updates
        );

        if is_v2 {
            let catalog = client.rpc("skills.catalog", json!({"cwd":cwd_str})).await;
            assert_ok(&catalog);
            let user_only_id = catalog["result"]["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["name"] == "user-only")
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned();
            peer.updates.clear();
            assert_ok(
                &client
                    .rpc(
                        "skills.set_enabled",
                        json!({"cwd":cwd_str,"id":user_only_id,"enabled":false}),
                    )
                    .await,
            );
            wait_skills(&mut peer, &["skill:release-notes", "skill:review-check"]).await;
        }

        peer.finish().await;
    }

    let narrowed = client
        .rpc(
            "session.create",
            json!({"cwd":cwd_str,"skills":["review-check"]}),
        )
        .await;
    assert_ok(&narrowed);
    let narrowed_id = narrowed["result"]["sessionId"].as_str().unwrap().to_owned();
    let mut peer = Peer::connect(&server).await;
    peer.initialize().await;
    peer.ok(
        "session/resume",
        json!({"sessionId":narrowed_id,"cwd":cwd_str}),
    )
    .await;
    wait_skills(&mut peer, &["skill:review-check"]).await;
    peer.finish().await;

    server.shutdown();
    server.join().await.unwrap();
}
