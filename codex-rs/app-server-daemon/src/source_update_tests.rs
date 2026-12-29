use super::*;
use std::ffi::OsStr;

#[test]
fn cli_opt_in_excludes_desktop_and_empty_commands() {
    assert!(selected(
        Some(OsStr::new("updater")),
        Some(OsStr::new("cli"))
    ));
    assert!(selected(Some(OsStr::new("updater")), None));
    for kind in [Some(OsStr::new("unknown")), Some(OsStr::new("desktop"))] {
        assert!(!selected(Some(OsStr::new("updater")), kind));
    }
    assert!(!selected(Some(OsStr::new("")), Some(OsStr::new("cli"))));
    assert!(!selected(None, Some(OsStr::new("cli"))));
}

#[cfg(unix)]
fn bundle(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path).unwrap();
    std::fs::write(
        path.join("source-build.json"),
        r#"{"identity":{},"commit":"patched"}"#,
    )
    .unwrap();
    std::fs::write(path.join("codex-package.json"), serde_json::to_vec(&serde_json::json!({
        "entrypoint": "bin/codex", "version": "0.180.0", "target": crate::prepare_install::platform_target().unwrap(),
    })).unwrap()).unwrap();
    for name in [
        "bin/codex",
        "bin/codex-code-mode-host",
        "codex-path/rg",
        "codex-resources/bwrap",
    ] {
        let file = path.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            format!("#!/bin/sh\n# {contents}\nif [ \"$CODEX_SOURCE_DAEMON_PROBE\" = 1 ]; then echo 'Error: CODEX_SOURCE_DAEMON_CAPABILITY=1' >&2; exit 1; fi\ncase \"$*\" in *--help*) exit 0 ;; esac\nif [ \"$1\" = --version ]; then echo 'codex-cli 0.180.0'; exit 0; fi\nwhile :; do sleep 1; done\n"),
        )
        .unwrap();
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

// Environment opt-in is process-local, so these tests run in isolated children.
#[cfg(unix)]
#[tokio::test]
async fn source_start_preserves_selected_worker_and_replaces_obsolete_worker() {
    for current in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let selected = root.join("selected");
        let worker_bundle = root.join("worker");
        bundle(&selected, "current");
        bundle(&worker_bundle, if current { "current" } else { "obsolete" });
        let state = root.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let daemon = Daemon {
            caller: crate::Caller::LifecycleCommand,
            socket_path: root.join("control.sock"),
            pid_file: state.join(crate::DAEMON_PID_FILE_NAME),
            update_pid_file: state.join(crate::DAEMON_UPDATE_PID_FILE_NAME),
            operation_lock_file: state.join("daemon.lock"),
            settings_file: state.join("settings.json"),
            managed_codex_bin: selected.join("bin/codex"),
        };
        let settings = daemon.load_settings().await.unwrap();
        let server = crate::backend::pid_backend(daemon.backend_paths(&settings));
        server.start().await.unwrap();
        let mut paths = daemon.backend_paths(&settings);
        paths.codex_bin = worker_bundle.join("bin/codex");
        let worker = crate::backend::pid_update_loop_backend(paths);
        worker.start().await.unwrap();
        daemon
            .stop_obsolete_source_updaters(&settings)
            .await
            .unwrap();
        assert_eq!(worker.is_starting_or_running().await.unwrap(), current);
        assert!(server.is_starting_or_running().await.unwrap());
        worker.stop().await.unwrap();
        server.stop().await.unwrap();
    }
}

#[cfg(unix)]
#[test]
fn source_routes_call_commands_without_stock_http_and_preserve_failure() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    for scenario in [
        "cli",
        "command-only",
        "manual",
        "scheduled",
        "failure",
        "invalid",
        "prepare",
        "config",
        "busy",
        "restart",
        "stock-active",
        "unknown-status",
        "failure-active",
        "desktop",
        "old-source",
        "stock-pid",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("history.jsonl"), "existing user history").unwrap();
        let install = temp.path().join("source-cli");
        std::fs::create_dir_all(&install).unwrap();
        let old = temp.path().join("old");
        let new = temp.path().join("new");
        bundle(&old, "old patch");
        bundle(&new, "new patch same version");
        if scenario == "old-source" {
            let binary = new.join("bin/codex");
            let body = std::fs::read_to_string(&binary)
                .unwrap()
                .replace("CODEX_SOURCE_DAEMON_CAPABILITY=1", "no-source-integration");
            std::fs::write(binary, body).unwrap();
        }
        if scenario == "invalid" {
            std::fs::remove_file(new.join("codex-path/rg")).unwrap();
        }
        symlink(&old, install.join("current")).unwrap();
        let pointer = home.join("packages/app-server-daemon/source-current");
        std::fs::create_dir_all(pointer.parent().unwrap()).unwrap();
        symlink(&old, &pointer).unwrap();
        // Keep a stock pointer that must never be overwritten by source selection.
        symlink(&old, pointer.parent().unwrap().join("current")).unwrap();
        let updater = temp.path().join("updater");
        std::fs::write(
            &updater,
            if matches!(scenario, "failure" | "failure-active") {
                r#"#!/bin/sh
echo "$*" > "$TEST_ROOT/called"
exit 9
"#
            } else {
                r#"#!/bin/sh
echo "$*" > "$TEST_ROOT/called"
ln -sfn "$TEST_ROOT/new" "$CODEX_SOURCE_CLI_ROOT/current"
"#
            },
        )
        .unwrap();
        std::fs::set_permissions(&updater, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = temp.path().join("config.json");
        std::fs::write(
            &config,
            serde_json::to_vec(&serde_json::json!({"cli": {"install_root": install}})).unwrap(),
        )
        .unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "source_update::tests::source_child",
                "--nocapture",
            ])
            .env("SOURCE_TEST_SCENARIO", scenario)
            .env("TEST_ROOT", temp.path())
            .env("CODEX_HOME", &home)
            .env("CODEX_SOURCE_UPDATE_COMMAND", &updater)
            .env("CODEX_SOURCE_UPDATE_KIND", "cli")
            .env("CODEX_SOURCE_CLI_ROOT", &install)
            .env("CODEX_SOURCE_UPDATE_CONFIG", &config);
        if scenario == "command-only" {
            child.env_remove("CODEX_SOURCE_UPDATE_KIND");
        }
        if scenario == "desktop" {
            child.env("CODEX_SOURCE_UPDATE_KIND", "desktop");
        }
        if scenario == "config" {
            child.env_remove("CODEX_SOURCE_CLI_ROOT");
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{scenario}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if matches!(
            scenario,
            "cli"
                | "command-only"
                | "manual"
                | "scheduled"
                | "failure"
                | "invalid"
                | "busy"
                | "restart"
                | "unknown-status"
                | "failure-active"
                | "old-source"
        ) {
            assert_eq!(
                std::fs::read_to_string(temp.path().join("called"))
                    .unwrap()
                    .trim(),
                "cli"
            );
        }
        assert_eq!(
            std::fs::read_to_string(home.join("history.jsonl")).unwrap(),
            "existing user history"
        );
        assert_eq!(
            pointer
                .parent()
                .unwrap()
                .join("current")
                .canonicalize()
                .unwrap(),
            old
        );
        assert_eq!(
            pointer.canonicalize().unwrap(),
            if matches!(
                scenario,
                "failure"
                    | "invalid"
                    | "config"
                    | "busy"
                    | "stock-active"
                    | "unknown-status"
                    | "failure-active"
                    | "desktop"
                    | "old-source"
                    | "stock-pid"
            ) {
                old
            } else {
                new
            }
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn source_child() {
    let Ok(scenario) = std::env::var("SOURCE_TEST_SCENARIO") else {
        return;
    };
    let daemon = Daemon::from_environment().unwrap();
    if scenario == "desktop" {
        assert!(SourceUpdate::from_environment().unwrap().is_none());
        let bin = daemon.current_managed_codex_bin().unwrap();
        assert!(bin.ends_with("packages/app-server-daemon/current/bin/codex"));
        return;
    }
    let source = SourceUpdate::from_environment().unwrap().unwrap();
    let root = PathBuf::from(std::env::var_os("TEST_ROOT").unwrap());
    if scenario == "config" {
        assert_eq!(source.install_root, root.join("source-cli"));
        return;
    }
    if scenario == "prepare" {
        select(&root.join("source-cli/current"), &root.join("new")).unwrap();
        source.prepare(&daemon).await.unwrap();
        assert_eq!(
            daemon
                .current_managed_codex_bin()
                .unwrap()
                .canonicalize()
                .unwrap(),
            root.join("new/bin/codex")
        );
        assert_ne!(
            executable_identity(&root.join("old/bin/codex"))
                .await
                .unwrap(),
            executable_identity(&root.join("new/bin/codex"))
                .await
                .unwrap()
        );
        assert_eq!(
            managed_codex_version(&root.join("old/bin/codex"))
                .await
                .unwrap(),
            managed_codex_version(&root.join("new/bin/codex"))
                .await
                .unwrap()
        );
        return;
    }
    if scenario == "stock-pid" {
        let settings = daemon.load_settings().await.unwrap();
        let mut paths = daemon.backend_paths(&settings);
        paths.pid_file = paths.pid_file.with_file_name(crate::LEGACY_PID_FILE_NAME);
        paths.codex_bin = root.join("old/bin/codex");
        let old = crate::backend::pid_backend(paths);
        old.start().await.unwrap();
        // Match a stock process that has no serving socket and no source identity.
        let record_path = daemon.pid_file.with_file_name(crate::LEGACY_PID_FILE_NAME);
        let mut record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
        record.as_object_mut().unwrap().remove("executableIdentity");
        std::fs::write(record_path, serde_json::to_vec(&record).unwrap()).unwrap();
        let error = daemon
            .start(&std::collections::BTreeMap::new())
            .await
            .unwrap_err();
        assert!(
            error
                .error
                .to_string()
                .contains("not running the selected patched source backend")
        );
        assert!(old.is_starting_or_running().await.unwrap());
        old.stop().await.unwrap();
        return;
    }
    if matches!(
        scenario.as_str(),
        "busy" | "restart" | "stock-active" | "unknown-status" | "failure-active"
    ) {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let busy = Arc::new(AtomicBool::new(true));
        let server = mock_control(
            &daemon.socket_path,
            busy.clone(),
            scenario == "unknown-status",
        )
        .await;
        if scenario == "stock-active" {
            let error = daemon
                .start(&std::collections::BTreeMap::new())
                .await
                .unwrap_err();
            assert!(
                error
                    .error
                    .to_string()
                    .contains("not running the selected patched source backend")
            );
            assert!(crate::client::probe(&daemon.socket_path).await.is_ok());
            server.abort();
            return;
        }
        // A legacy stock PID namespace remains discoverable after source selection.
        let settings = daemon.load_settings().await.unwrap();
        let mut paths = daemon.backend_paths(&settings);
        paths.pid_file = paths.pid_file.with_file_name(crate::LEGACY_PID_FILE_NAME);
        paths.codex_bin = root.join("old/bin/codex");
        let obsolete = if scenario == "failure-active" {
            let mut updater_paths = paths.clone();
            updater_paths.update_pid_file = updater_paths
                .update_pid_file
                .with_file_name(crate::LEGACY_UPDATE_PID_FILE_NAME);
            let updater = crate::backend::pid_update_loop_backend(updater_paths);
            updater.start().await.unwrap();
            Some(updater)
        } else {
            None
        };
        let old = crate::backend::pid_backend(paths);
        old.start().await.unwrap();
        assert!(
            daemon
                .running_backend_instance(&settings)
                .await
                .unwrap()
                .is_some()
        );
        if scenario == "restart" {
            let old_for_check = old.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                assert!(
                    old_for_check.is_starting_or_running().await.unwrap(),
                    "busy source update stopped active work"
                );
                busy.store(false, Ordering::SeqCst);
            });
            let output = source
                .update(&daemon, std::future::pending())
                .await
                .unwrap();
            assert_eq!(output.status, UpdateStatus::Updated);
            assert_eq!(output.installed_version.as_deref(), Some("0.180.0"));
            assert!(!old.is_starting_or_running().await.unwrap());
            let backend = daemon
                .running_backend_instance(&settings)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                backend.running_executable_identity().await.unwrap(),
                Some(
                    executable_identity(&root.join("new/bin/codex"))
                        .await
                        .unwrap()
                )
            );
            backend.stop().await.unwrap();
        } else if scenario == "failure-active" {
            let error = source
                .update(&daemon, std::future::pending())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("failed with"));
            assert!(
                !obsolete.unwrap().is_starting_or_running().await.unwrap(),
                "obsolete stock updater survived source opt-in"
            );
            assert!(old.is_starting_or_running().await.unwrap());
            old.stop().await.unwrap();
        } else {
            let error = source
                .update(&daemon, async {
                    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                    Some(())
                })
                .await
                .unwrap_err();
            assert!(error.to_string().contains(if scenario == "busy" {
                "cancelled"
            } else {
                "not ready"
            }));
            assert!(old.is_starting_or_running().await.unwrap());
            old.stop().await.unwrap();
        }
        server.abort();
        return;
    }
    let route = if matches!(scenario.as_str(), "failure" | "invalid" | "old-source") {
        "scheduled"
    } else {
        scenario.as_str()
    };
    let result = crate::update_loop::source_test_update(&daemon, route).await;
    if matches!(scenario.as_str(), "failure" | "invalid" | "old-source") {
        assert!(result.is_err(), "failed update unexpectedly succeeded");
    } else {
        result.unwrap();
    }
    if scenario == "cli" {
        let unchanged = source
            .update(&daemon, std::future::pending())
            .await
            .unwrap();
        assert_eq!(unchanged.status, UpdateStatus::NoUpdate);
    }
    assert!(
        !daemon.pid_file.exists(),
        "stopped daemon must not be launched by an update"
    );
}

#[cfg(unix)]
async fn mock_control(
    socket: &Path,
    busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
    malformed: bool,
) -> tokio::task::JoinHandle<()> {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let mut listener = codex_uds::UnixListener::bind(socket).await.unwrap();
    tokio::spawn(async move {
        loop {
            let connection = listener.accept().await.unwrap();
            let busy = busy.clone();
            tokio::spawn(async move {
                let mut websocket = tokio_tungstenite::accept_async(connection).await.unwrap();
                while let Some(Ok(Message::Text(text))) = websocket.next().await {
                    let request: serde_json::Value = serde_json::from_str(&text).unwrap();
                    let method = request["method"].as_str().unwrap_or_default();
                    let result = match method {
                        "initialize" => {
                            serde_json::json!({"userAgent": "codex_app_server_daemon/0.180.0", "codexHome": "/unused", "platformFamily": "unix", "platformOs": "linux"})
                        }
                        "thread/loaded/list" => {
                            if request["params"]["cursor"].is_null() {
                                serde_json::json!({"data": ["idle"], "nextCursor": "page-two"})
                            } else {
                                serde_json::json!({"data": ["agent"], "nextCursor": null})
                            }
                        }
                        "thread/read" => {
                            serde_json::json!({"thread": {"status": {"type": if malformed { "unknown" } else if request["params"]["threadId"] == "agent" && busy.load(std::sync::atomic::Ordering::SeqCst) { "active" } else { "idle" }, "activeFlags": []}}})
                        }
                        _ => continue,
                    };
                    if websocket
                        .send(Message::Text(
                            serde_json::json!({"id": request["id"], "result": result})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
    })
}

#[test]
fn source_capability_probe_is_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let missing_home = temp.path().join("not-created");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "source_update::tests::capability_child",
            "--nocapture",
        ])
        .env("CODEX_SOURCE_DAEMON_PROBE", "1")
        .env("CODEX_HOME", &missing_home)
        .env_remove("CODEX_SOURCE_UPDATE_COMMAND")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!missing_home.exists());
}

#[tokio::test]
async fn capability_child() {
    if std::env::var_os("CODEX_SOURCE_DAEMON_PROBE").is_none() {
        return;
    }
    let result = crate::run(crate::LifecycleCommand::Version).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "CODEX_SOURCE_DAEMON_CAPABILITY=1"
    );
}
