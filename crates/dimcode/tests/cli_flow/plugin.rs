use super::*;

#[test]
fn plugin_init_and_check_run_offline_without_starting_a_daemon() {
    let home = Home::new();
    let target = home.0.join("my-autoreview");
    let target_str = target.to_str().unwrap();

    let init = home
        .command()
        .args([
            "plugin",
            "init",
            target_str,
            "--template",
            "slot",
            "--slot",
            "AutoReview",
        ])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let init_stdout = String::from_utf8(init.stdout).unwrap();
    assert!(
        init_stdout.contains("Created Dim plugin scaffold in")
            && init_stdout.contains("(slot: AutoReview)"),
        "{init_stdout}"
    );
    assert!(
        init_stdout.contains("dimcode plugin install")
            && init_stdout.contains("--replace AutoReview"),
        "{init_stdout}"
    );
    assert!(target.join("AGENTS.md").is_file());
    assert!(target.join(".dimcode/sdk/types/plugin.d.ts").is_file());
    assert!(
        target
            .join(".dimcode/sdk/types/branch-services.d.ts")
            .is_file()
    );
    assert!(
        target
            .join(".dimcode/sdk/schemas/dim-plugin.schema.json")
            .is_file()
    );
    assert!(target.join(".dimcode/sdk/SKILL.md").is_file());
    assert!(!home.0.join("rust/daemon.sock").exists());

    let non_empty = home
        .command()
        .args(["plugin", "init", target_str])
        .output()
        .unwrap();
    assert_eq!(non_empty.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&non_empty.stderr).contains("is not empty; pass --force"),
        "{}",
        String::from_utf8_lossy(&non_empty.stderr)
    );

    let forced = home
        .command()
        .args([
            "plugin",
            "init",
            target_str,
            "--template",
            "slot",
            "--slot",
            "AutoReview",
            "--force",
        ])
        .output()
        .unwrap();
    assert!(
        forced.status.success(),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );

    let clean = home
        .command()
        .args(["plugin", "check", target_str])
        .output()
        .unwrap();
    assert_eq!(
        clean.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    let clean_stdout = String::from_utf8(clean.stdout).unwrap();
    assert!(
        clean_stdout.contains("Check passed: 0 errors, 0 warnings."),
        "{clean_stdout}"
    );
    assert!(!home.0.join("rust/daemon.sock").exists());

    fs::create_dir_all(target.join("hooks")).unwrap();
    fs::create_dir_all(target.join("ui")).unwrap();
    fs::write(target.join("ui/panel.js"), "export function mount() {}\n").unwrap();
    fs::write(
        target.join("hooks/hooks.json"),
        concat!(
            "{\n",
            "  \"hooks\": {\n",
            "    \"PreToolUse\": [{\n",
            "      \"hooks\": [{\n",
            "        \"type\": \"command\",\n",
            "        \"command\": \"./scripts/guard.sh\",\n",
            "        \"onFailure\": \"block\"\n",
            "      }]\n",
            "    }]\n",
            "  }\n",
            "}\n",
        ),
    )
    .unwrap();
    fs::write(
        target.join("dim-plugin.json"),
        concat!(
            "{\n",
            "  \"$schema\": \"./node_modules/dimcode/schemas/dim-plugin.schema.json\",\n",
            "  \"name\": \"AutoReview\",\n",
            "  \"code\": { \"entry\": \"index.ts\" },\n",
            "  \"agents\": true,\n",
            "  \"hooks\": \"hooks/hooks.json\",\n",
            "  \"ui\": {\n",
            "    \"version\": 1,\n",
            "    \"root\": \"ui\",\n",
            "    \"panels\": [{\n",
            "      \"id\": \"cost-panel\",\n",
            "      \"title\": { \"default\": \"Cost\" },\n",
            "      \"entry\": \"panel.js\",\n",
            "      \"placement\": \"status-line\",\n",
            "      \"requires\": [\"resources.url\"],\n",
            "      \"methods\": [{ \"name\": \"getCostSummary\", \"scope\": \"session\" }]\n",
            "    }]\n",
            "  }\n",
            "}\n",
        ),
    )
    .unwrap();

    let failed = home
        .command()
        .args(["plugin", "check", target_str])
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1));
    let failed_stdout = String::from_utf8(failed.stdout).unwrap();
    for marker in [
        "ERROR [unknown_manifest_field] dim-plugin.json:5:3",
        "ERROR [invalid_relative_hook] hooks/hooks.json:6:20",
        "ERROR [invalid_ui_placement] dim-plugin.json:14:",
        "ERROR [invalid_ui_requires] dim-plugin.json:15:",
        "ERROR [invalid_ui_method_name] dim-plugin.json:16:",
        "Check failed: 5 errors, 0 warnings.",
    ] {
        assert!(failed_stdout.contains(marker), "{marker}\n{failed_stdout}");
    }

    let failed_json = home
        .command()
        .args(["plugin", "check", target_str, "--json"])
        .output()
        .unwrap();
    assert_eq!(failed_json.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&failed_json.stdout).unwrap();
    assert_eq!(report["ok"], false, "{report}");
    assert_eq!(report["errors"].as_array().unwrap().len(), 5, "{report}");
    assert!(!home.0.join("rust/daemon.sock").exists());
}

#[test]
fn plugin_slots_install_replace_overwrite_and_runtime_aliases_flow() {
    let home = Home::new();
    let sample = home.0.join("sample-plugin");
    fs::create_dir_all(&sample).unwrap();
    fs::write(sample.join("dim-plugin.json"), r#"{"name":"sample"}"#).unwrap();

    let daemon = home.daemon(|wire| {
        wire.hello(&["plugin.list"]);
        let req = wire.read("plugin.list");
        wire.reply(
            &req,
            json!([
                {
                    "name": "PluginManager",
                    "use": "builtin",
                    "status": "running",
                    "locked": true,
                    "candidates": [{"id": "builtin"}]
                },
                {
                    "name": "CodeMode",
                    "use": "builtin",
                    "status": "running",
                    "locked": false,
                    "provides": ["codeModeSlots"],
                    "candidates": [{"id": "builtin"}]
                },
                {
                    "name": "AutoReview",
                    "use": "builtin",
                    "status": "running",
                    "locked": false,
                    "candidates": [{"id": "builtin"}]
                },
                {
                    "name": "user-only",
                    "use": "user-only",
                    "status": "running",
                    "locked": false,
                    "candidates": [{"id": "user-only"}]
                }
            ]),
        );
    });
    let slots = home.command().args(["plugin", "slots"]).output().unwrap();
    daemon.join().unwrap();
    assert!(
        slots.status.success(),
        "{}",
        String::from_utf8_lossy(&slots.stderr)
    );
    let slots_stdout = String::from_utf8(slots.stdout).unwrap();
    assert!(slots_stdout.contains("SLOT"), "{slots_stdout}");
    assert!(slots_stdout.contains("CodeMode"), "{slots_stdout}");
    assert!(slots_stdout.contains("codeModeSlots"), "{slots_stdout}");
    assert!(
        slots_stdout.contains("dimcode plugin install <dir> --replace AutoReview"),
        "{slots_stdout}"
    );
    assert!(!slots_stdout.contains("PluginManager"), "{slots_stdout}");
    assert!(!slots_stdout.contains("user-only"), "{slots_stdout}");

    let _ = fs::remove_file(home.0.join("rust/daemon.sock"));
    let daemon = home.daemon(|wire| {
        wire.hello(&["plugin.list"]);
        let req = wire.read("plugin.list");
        wire.reply(
            &req,
            json!([{
                "name": "CodeMode",
                "use": "builtin",
                "status": "running",
                "locked": false,
                "provides": ["codeModeSlots"],
                "candidates": [{"id": "builtin"}]
            }]),
        );
    });
    let slots_json = home
        .command()
        .args(["plugin", "slots", "--json"])
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert!(slots_json.status.success());
    let parsed: Value = serde_json::from_slice(&slots_json.stdout).unwrap();
    assert_eq!(parsed[0]["slot"], "CodeMode", "{parsed}");
    assert_eq!(parsed[0]["requiredProvides"], json!(["codeModeSlots"]));

    let _ = fs::remove_file(home.0.join("rust/daemon.sock"));
    let daemon = home.daemon(|wire| {
        wire.hello(&["plugin.install"]);
        let req = wire.read("plugin.install");
        assert_eq!(req["params"]["replace"], "AutoReview", "{req}");
        assert_eq!(req["params"]["overwrite"], true, "{req}");
        assert_eq!(req["params"]["id"], "my-autoreview", "{req}");
        wire.reply(
            &req,
            json!({
                "status": "pending",
                "id": "my-autoreview",
                "name": "AutoReview",
                "waitingFor": ["session-node"]
            }),
        );
    });
    let install = home
        .command()
        .args([
            "plugin",
            "install",
            sample.to_str().unwrap(),
            "--replace",
            "AutoReview",
            "--id",
            "my-autoreview",
            "--overwrite",
        ])
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert!(
        install.status.success(),
        "{}",
        String::from_utf8_lossy(&install.stderr)
    );
    let install_stdout = String::from_utf8(install.stdout).unwrap();
    assert!(
        install_stdout.contains("    enable runtime: dimcode runtime install node"),
        "{install_stdout}"
    );

    let _ = fs::remove_file(home.0.join("rust/daemon.sock"));
    let daemon = home.daemon(|wire| {
        wire.hello(&["plugin.list"]);
        let req = wire.read("plugin.list");
        wire.reply(
            &req,
            json!([
                {
                    "name": "AutoReview",
                    "use": "my-autoreview",
                    "status": "pending",
                    "candidates": [{"id": "builtin"}, {"id": "my-autoreview"}],
                    "waitingFor": ["session-node"]
                },
                {
                    "name": "Broken",
                    "use": "broken",
                    "status": "failed",
                    "candidates": [{"id": "broken"}],
                    "error": "Plugin method names must use lowercase snake_case",
                    "errorCode": "invalid_method_name"
                }
            ]),
        );
    });
    let list = home.command().args(["plugin", "list"]).output().unwrap();
    daemon.join().unwrap();
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let list_stdout = String::from_utf8(list.stdout).unwrap();
    assert!(
        list_stdout.contains(
            "    waiting for: session-node\n    enable runtime: dimcode runtime install node"
        ),
        "{list_stdout}"
    );
    assert!(
        list_stdout.contains(
            "    error: Plugin method names must use lowercase snake_case [invalid_method_name]"
        ),
        "{list_stdout}"
    );

    for (sub, expected_auto) in [("enable", true), ("disable", false)] {
        let _ = fs::remove_file(home.0.join("rust/daemon.sock"));
        let daemon = home.daemon(move |wire| {
            wire.hello(&["runtime.configure"]);
            let req = wire.read("runtime.configure");
            assert_eq!(
                req["params"],
                json!({"name": "node", "auto": expected_auto})
            );
            wire.reply(
                &req,
                json!({
                    "name": "node",
                    "source": "system",
                    "auto": expected_auto,
                    "status": "ready"
                }),
            );
        });
        let output = home
            .command()
            .args(["runtime", sub, "node"])
            .output()
            .unwrap();
        daemon.join().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.contains(if expected_auto { "\ton\t" } else { "\toff\t" }),
            "{stdout}"
        );
    }
}

#[test]
fn plugin_sdk_runs_offline_and_exports_contracts() {
    let home = Home::new();
    let summary = home
        .command()
        .args(["--json", "plugin", "sdk"])
        .output()
        .unwrap();
    assert!(
        summary.status.success(),
        "{}",
        String::from_utf8_lossy(&summary.stderr)
    );
    let parsed: Value = serde_json::from_slice(&summary.stdout).unwrap();
    assert_eq!(parsed["daemonLogRelativePath"], "rust/daemon.log");
    assert!(
        parsed["contracts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|path| path == "types/plugin.d.ts"),
        "{parsed}"
    );
    assert!(
        parsed["services"]["session"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "toolRegistry"),
        "{parsed}"
    );
    assert!(
        parsed["workspaceTools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "exec"),
        "{parsed}"
    );
    assert!(!home.0.join("rust/daemon.sock").exists());

    let out = home.0.join("exported-sdk");
    let out_str = out.to_str().unwrap();
    let export = home
        .command()
        .args(["plugin", "sdk", "--out", out_str, "--json"])
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    assert!(out.join("types/plugin.d.ts").is_file());
    assert!(out.join("types/branch-services.d.ts").is_file());
    assert!(out.join("schemas/dim-plugin.schema.json").is_file());
    assert!(out.join("SKILL.md").is_file());
    assert!(out.join("references/plugin-rules.md").is_file());

    let conflict = home
        .command()
        .args(["plugin", "sdk", "--out", out_str])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&conflict.stderr).contains("pass --force to overwrite"),
        "{}",
        String::from_utf8_lossy(&conflict.stderr)
    );

    let forced = home
        .command()
        .args(["plugin", "sdk", "--out", out_str, "--force"])
        .output()
        .unwrap();
    assert!(
        forced.status.success(),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    assert!(!home.0.join("rust/daemon.sock").exists());
}

#[test]
fn plugin_services_formats_text_and_json_reports() {
    let home = Home::new();
    let payload = json!({
        "dimcodeVersion": "0.1.0-test",
        "rutisVersion": "0.26.0",
        "services": {
            "process": [
                { "name": "partRegistry", "providers": ["PartRegistry"] },
                { "name": "settings", "providers": ["Settings"] }
            ],
            "session": ["toolRegistry", "sessionMethods"],
            "branch": ["agentLoop", "timeline"]
        },
        "workspaceTools": ["exec", "read", "run_js"],
        "replaceableSlots": [{
            "slot": "CodeMode",
            "active": "builtin",
            "status": "running",
            "requiredProvides": ["codeModeSlots"]
        }]
    });

    let daemon_payload = payload.clone();
    let daemon = home.daemon(move |wire| {
        wire.hello(&["plugin.services"]);
        let req = wire.read("plugin.services");
        wire.reply(&req, daemon_payload);
    });
    let text = home
        .command()
        .args(["plugin", "services"])
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert!(
        text.status.success(),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    let stdout = String::from_utf8(text.stdout).unwrap();
    assert!(
        stdout.contains("Dim 0.1.0-test (@arcships/rutis 0.26.0)"),
        "{stdout}"
    );
    assert!(stdout.contains("settings  [Settings]"), "{stdout}");
    assert!(stdout.contains("toolRegistry, sessionMethods"), "{stdout}");
    assert!(stdout.contains("agentLoop, timeline"), "{stdout}");
    assert!(stdout.contains("WORKSPACE TOOLS:"), "{stdout}");
    assert!(stdout.contains("CodeMode"), "{stdout}");
    assert!(stdout.contains("codeModeSlots"), "{stdout}");

    let _ = fs::remove_file(home.0.join("rust/daemon.sock"));
    let daemon_payload = payload.clone();
    let daemon = home.daemon(move |wire| {
        wire.hello(&["plugin.services"]);
        let req = wire.read("plugin.services");
        wire.reply(&req, daemon_payload);
    });
    let json_out = home
        .command()
        .args(["--json", "plugin", "services"])
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert!(
        json_out.status.success(),
        "{}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed, payload);
}
