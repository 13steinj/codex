//! Explicit source CLI ownership. Never run a stock installer in this mode.
use crate::Daemon;
use crate::RestartIfRunningOutcome;
use crate::RestartMode;
use crate::UpdateOutput;
use crate::UpdateStatus;
use crate::managed_install::executable_identity;
use crate::managed_install::managed_codex_version;
use anyhow::Context;
use anyhow::Result;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::process::Command;

pub(crate) fn enabled() -> bool {
    selected(
        std::env::var_os("CODEX_SOURCE_UPDATE_COMMAND").as_deref(),
        std::env::var_os("CODEX_SOURCE_UPDATE_KIND").as_deref(),
    )
}

fn selected(command: Option<&std::ffi::OsStr>, kind: Option<&std::ffi::OsStr>) -> bool {
    // Match the TUI command-only opt-in, while excluding desktop ownership.
    command.is_some_and(|value| !value.is_empty())
        && (kind.is_none() || kind == Some(std::ffi::OsStr::new("cli")))
}

pub(crate) struct SourceUpdate {
    command: PathBuf,
    install_root: PathBuf,
}

impl SourceUpdate {
    pub(crate) fn from_environment() -> Result<Option<Self>> {
        if !enabled() {
            return Ok(None);
        }
        let command = PathBuf::from(
            std::env::var_os("CODEX_SOURCE_UPDATE_COMMAND")
                .context("source update command missing")?,
        );
        let install_root = if let Some(root) = std::env::var_os("CODEX_SOURCE_CLI_ROOT") {
            PathBuf::from(root)
        } else {
            let config = std::env::var_os("CODEX_SOURCE_UPDATE_CONFIG").context(
                "source daemon requires CODEX_SOURCE_CLI_ROOT or CODEX_SOURCE_UPDATE_CONFIG",
            )?;
            let config: serde_json::Value = serde_json::from_slice(&std::fs::read(config)?)?;
            let root = config["cli"]["install_root"]
                .as_str()
                .context("source updater config has no cli.install_root")?;
            if let Some(relative) = root.strip_prefix("~/") {
                PathBuf::from(
                    std::env::var_os("HOME").context("HOME missing for source install_root")?,
                )
                .join(relative)
            } else {
                PathBuf::from(root)
            }
        };
        anyhow::ensure!(
            install_root.is_absolute(),
            "source CLI install_root must be absolute"
        );
        Ok(Some(Self {
            command,
            install_root,
        }))
    }

    async fn bundle(&self) -> Result<PathBuf> {
        let bundle = self
            .install_root
            .join("current")
            .canonicalize()
            .context("source CLI current bundle is unavailable; repair the source CLI first")?;
        let provenance: serde_json::Value =
            serde_json::from_slice(&std::fs::read(bundle.join("source-build.json"))?)?;
        anyhow::ensure!(
            provenance["identity"].is_object() && provenance["commit"].is_string(),
            "source bundle has no validated build provenance"
        );
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(bundle.join("codex-package.json"))?)?;
        let entrypoint = if cfg!(windows) {
            "bin/codex.exe"
        } else {
            "bin/codex"
        };
        anyhow::ensure!(
            manifest["entrypoint"] == entrypoint
                && manifest["target"] == crate::prepare_install::platform_target()?,
            "source bundle does not match this platform"
        );
        crate::prepare_install::validate_package(&bundle, entrypoint)?;
        let version = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            managed_codex_version(&bundle.join(entrypoint)),
        )
        .await
        .context("source executable version probe timed out")??;
        anyhow::ensure!(
            manifest["version"] == version,
            "source executable and manifest versions differ"
        );
        anyhow::ensure!(
            crate::managed_install::supports_daemon_update_loop(&bundle.join(entrypoint)).await,
            "source executable does not support the managed daemon updater"
        );
        let probe = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            Command::new(bundle.join(entrypoint))
                .args(["app-server", "daemon", "version"])
                .env("CODEX_SOURCE_DAEMON_PROBE", "1")
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .context("source daemon capability probe timed out")??;
        anyhow::ensure!(
            !probe.status.success()
                && String::from_utf8_lossy(&probe.stderr).trim()
                    == "Error: CODEX_SOURCE_DAEMON_CAPABILITY=1",
            "source bundle lacks safe source daemon integration; rebuild the source CLI with the daemon patch before starting it"
        );
        Ok(bundle)
    }

    pub(crate) async fn prepare(&self, daemon: &Daemon) -> Result<()> {
        let bundle = self.bundle().await?;
        select(&pointer(daemon)?, &bundle)
    }

    pub(crate) async fn update(
        &self,
        daemon: &Daemon,
        cancellation: impl Future<Output = Option<()>>,
    ) -> Result<UpdateOutput> {
        crate::update_policy::ensure_allowed(daemon).await?;
        let pointer = pointer(daemon)?;
        let root = pointer.parent().context("source pointer has no parent")?;
        let serial = root.join("source-updates");
        std::fs::create_dir_all(&serial)?;
        let mut cancellation = std::pin::pin!(cancellation);
        let _lock = tokio::select! {
            lock = crate::install_lock::acquire_install_lock(&serial) => lock?,
            _ = &mut cancellation => anyhow::bail!("source daemon update cancelled"),
        };
        // Stop obsolete stock download workers before building or waiting for
        // busy turns; app-server and its active threads remain untouched.
        {
            let _operation = daemon.acquire_operation_lock().await?;
            daemon
                .stop_obsolete_source_updaters(&daemon.load_settings().await?)
                .await?;
        }
        let old = std::fs::read_link(&pointer).ok();
        let old_bin = if daemon
            .running_backend_instance(&daemon.load_settings().await?)
            .await?
            .is_some()
        {
            daemon.current_managed_codex_bin()?.canonicalize().ok()
        } else {
            None
        };
        let previous = executable_identity(&daemon.current_managed_codex_bin()?)
            .await
            .ok();
        let mut command = Command::new(&self.command);
        command
            .arg("cli")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        // Run the updater executable directly; command is a path, never shell text.
        // It owns CLI promotion, all local patches, and repair with its last working build.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .context("failed to run source CLI updater")?;
        let status = tokio::select! {
            result = child.wait() => result.context("failed to wait for source CLI updater")?,
            _ = &mut cancellation => {
                #[cfg(unix)]
                if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
                    // Kill descendants before reaping the group leader; no PID reuse window.
                    unsafe { libc::kill(-pid, libc::SIGKILL); }
                }
                let _ = child.kill().await;
                anyhow::bail!("source daemon update cancelled");
            },
        };
        anyhow::ensure!(
            status.success(),
            "source CLI updater failed with {status}; daemon selection and running work preserved"
        );
        crate::update_policy::ensure_allowed(daemon).await?;
        let bundle = self.bundle().await?;
        let bin = bundle.join(if cfg!(windows) {
            "bin/codex.exe"
        } else {
            "bin/codex"
        });
        let identity = executable_identity(&bin).await?;
        let installed_version = managed_codex_version(&bin).await?;
        // Keep an independent rollback reference; the CLI updater owns its own
        // current/previous links and may advance them again while turns finish.
        if let Some(old) = &old
            && pointer.canonicalize().ok().as_ref() != Some(&bundle)
        {
            select(&root.join("source-previous"), old)?;
        }
        {
            let _operation = daemon.acquire_operation_lock().await?;
            anyhow::ensure!(
                std::fs::read_link(&pointer).ok() == old,
                "source daemon selection changed during build; retry the update"
            );
            select(&pointer, &bundle)?;
        }
        let result = async {
            loop {
                // Once shutdown starts, finish launch/PID publication even if cancelled.
                let restart = daemon
                    .try_restart_if_running(RestartMode::IfBinaryOrVersionChanged, &bin, root)
                    .await?;
                match restart {
                    RestartIfRunningOutcome::Busy => tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {},
                        _ = &mut cancellation => anyhow::bail!("source daemon update cancelled"),
                    },
                    RestartIfRunningOutcome::NotReady => anyhow::bail!(
                        "source daemon is not ready; finish active work and retry the update"
                    ),
                    _ => return Ok(restart),
                }
            }
        }
        .await;
        let restart = match result {
            Ok(restart) => restart,
            Err(error) => {
                let _operation = daemon.acquire_operation_lock().await?;
                if pointer.canonicalize().ok().as_ref() == Some(&bundle) {
                    if let Some(old) = old {
                        select(&pointer, &old)?;
                    } else {
                        std::fs::remove_file(&pointer)?;
                    }
                }
                // A replacement can fail after the old daemon has drained. Restore
                // the last working source binary without touching a surviving process.
                if let Some(old_bin) = old_bin {
                    let settings = daemon.load_settings().await?;
                    if daemon.running_backend_instance(&settings).await?.is_none()
                        && crate::client::probe(&daemon.socket_path).await.is_err()
                    {
                        let restoration = async {
                            daemon
                                .start_managed_backend_with_bin(&settings, &old_bin)
                                .await?;
                            daemon.wait_until_ready().await?;
                            Ok::<(), anyhow::Error>(())
                        }
                        .await;
                        if let Err(restore_error) = restoration {
                            return Err(error.context(format!("previous source selection restored, but backend recovery failed: {restore_error:#}; run `codex app-server daemon start`")));
                        }
                    }
                }
                return Err(error);
            }
        };
        Ok(UpdateOutput {
            status: if previous.as_ref() == Some(&identity) {
                UpdateStatus::NoUpdate
            } else {
                UpdateStatus::Updated
            },
            managed_codex_path: daemon.current_managed_codex_bin()?,
            installed_version: Some(installed_version),
            running_version: crate::client::probe(&daemon.socket_path)
                .await
                .ok()
                .map(|info| info.app_server_version),
            message: format!(
                "Source CLI bundle selected; daemon outcome: {restart:?}. Source updates preserve local patches."
            ),
        })
    }
}

fn pointer(daemon: &Daemon) -> Result<PathBuf> {
    let home = daemon
        .settings_file
        .parent()
        .and_then(Path::parent)
        .context("daemon settings have no Codex home")?;
    Ok(home.join("packages/app-server-daemon/source-current"))
}

fn select(pointer: &Path, bundle: &Path) -> Result<()> {
    let root = pointer.parent().context("source pointer has no parent")?;
    std::fs::create_dir_all(root)?;
    anyhow::ensure!(
        !pointer.exists() || pointer.is_symlink(),
        "refusing to replace unrelated source pointer {}",
        pointer.display()
    );
    let stage = tempfile::Builder::new()
        .prefix("source-selection-")
        .tempdir_in(root)?;
    let temporary = stage.path().join("current");
    #[cfg(unix)]
    std::os::unix::fs::symlink(bundle, &temporary)?;
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(bundle, &temporary)?;
    std::fs::rename(temporary, pointer).context("failed to select source daemon bundle")
}

#[cfg(test)]
#[path = "source_update_tests.rs"]
mod tests;
