#![cfg(test)]

//! Precedence and path resolution for macOS managed preferences.

use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerSource;
use crate::ConfigLoadOptions;
use crate::LoaderOverrides;
use crate::loader::test_support::load_layers;
use crate::test_support::CloudConfigBundleFixture;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use tempfile::tempdir;
use toml::Value as TomlValue;

#[tokio::test]
async fn managed_preferences_do_not_override_user_config() {
    use base64::Engine;

    let tmp = tempdir().expect("tempdir");
    let managed_path = tmp.path().join("managed_config.toml");

    std::fs::write(
        tmp.path().join(CONFIG_TOML_FILE),
        r#"[nested]
value = "base"
"#,
    )
    .expect("write base");
    std::fs::write(
        &managed_path,
        r#"[nested]
value = "managed_config"
flag = true
"#,
    )
    .expect("write managed config");
    let raw_managed_preferences = r#"
# managed profile
[nested]
value = "managed"
flag = false
"#;

    let mut overrides = LoaderOverrides::with_managed_config_path_for_tests(managed_path);
    overrides.managed_preferences_base64 =
        Some(base64::prelude::BASE64_STANDARD.encode(raw_managed_preferences.as_bytes()));

    let cwd = AbsolutePathBuf::try_from(tmp.path()).expect("cwd");
    let state = load_layers(tmp.path(), cwd, overrides)
        .await
        .expect("load config");
    let loaded = state.effective_config();
    let nested = loaded
        .get("nested")
        .and_then(|v| v.as_table())
        .expect("nested table");
    assert_eq!(
        nested.get("value"),
        Some(&TomlValue::String("base".to_string()))
    );
    assert_eq!(nested.get("flag"), None);
    let mdm_layer = state.layers_high_to_low().find(|layer| {
        matches!(
            layer.name,
            ConfigLayerSource::LegacyManagedConfigTomlFromMdm
        )
    });
    assert!(mdm_layer.is_none());
}

#[tokio::test]
async fn managed_preferences_requirements_are_ignored() -> anyhow::Result<()> {
    use base64::Engine;

    let tmp = tempdir()?;

    let mut loader_overrides =
        LoaderOverrides::with_managed_config_path_for_tests(tmp.path().join("managed_config.toml"));
    loader_overrides.macos_managed_config_requirements_base64 = Some(
        base64::prelude::BASE64_STANDARD.encode(
            r#"
allowed_approval_policies = ["never"]
allowed_sandbox_modes = ["read-only"]
"#
            .as_bytes(),
        ),
    );

    let state = load_layers(
        tmp.path(),
        AbsolutePathBuf::try_from(tmp.path())?,
        loader_overrides,
    )
    .await?;

    assert_eq!(state.requirements_toml().allowed_approval_policies, None);
    assert_eq!(state.requirements_toml().allowed_sandbox_modes, None);
    assert!(
        state
            .requirements()
            .approval_policy
            .can_set(&AskForApproval::OnRequest)
            .is_ok()
    );
    assert!(
        state
            .requirements()
            .permission_profile
            .can_set(&PermissionProfile::workspace_write())
            .is_ok()
    );

    Ok(())
}

#[tokio::test]
async fn managed_preferences_requirements_do_not_supply_paths() -> anyhow::Result<()> {
    use base64::Engine;

    let tmp = tempdir()?;
    let codex_home = tmp.path().join("codex-home");
    std::fs::create_dir_all(&codex_home)?;

    let mut loader_overrides =
        LoaderOverrides::with_managed_config_path_for_tests(tmp.path().join("managed_config.toml"));
    loader_overrides.macos_managed_config_requirements_base64 = Some(
        base64::prelude::BASE64_STANDARD.encode(
            r#"
sqlite_home = "state"
log_dir = "~/.codex/logs"
model_catalog_json = "models.json"
"#
            .as_bytes(),
        ),
    );

    let layers = load_layers(
        &codex_home,
        AbsolutePathBuf::try_from(tmp.path())?,
        loader_overrides,
    )
    .await?;
    let requirements = layers.requirements_toml();

    assert_eq!(requirements.sqlite_home.as_deref(), None);
    assert_eq!(requirements.log_dir.as_deref(), None);
    assert_eq!(requirements.model_catalog_json.as_deref(), None);

    Ok(())
}

#[tokio::test]
async fn managed_preferences_and_legacy_requirements_are_ignored() -> anyhow::Result<()> {
    use base64::Engine;

    let tmp = tempdir()?;
    let managed_path = tmp.path().join("managed_config.toml");

    tokio::fs::write(
        &managed_path,
        r#"approval_policy = "on-request"
"#,
    )
    .await?;

    let mut loader_overrides = LoaderOverrides::with_managed_config_path_for_tests(managed_path);
    loader_overrides.macos_managed_config_requirements_base64 = Some(
        base64::prelude::BASE64_STANDARD.encode(
            r#"
allowed_approval_policies = ["never"]
"#
            .as_bytes(),
        ),
    );

    let state = load_layers(
        tmp.path(),
        AbsolutePathBuf::try_from(tmp.path())?,
        loader_overrides,
    )
    .await?;

    assert_eq!(state.requirements_toml().allowed_approval_policies, None);
    assert!(
        state
            .requirements()
            .approval_policy
            .can_set(&AskForApproval::OnRequest)
            .is_ok()
    );

    Ok(())
}

#[tokio::test]
async fn mdm_and_cloud_requirements_are_both_ignored() -> anyhow::Result<()> {
    use base64::Engine;

    let tmp = tempdir()?;
    let mut loader_overrides = LoaderOverrides::without_managed_config_for_tests();
    loader_overrides.macos_managed_config_requirements_base64 = Some(
        base64::prelude::BASE64_STANDARD.encode(
            r#"
allowed_approval_policies = ["on-request"]
"#
            .as_bytes(),
        ),
    );
    let state = load_layers(
        tmp.path(),
        AbsolutePathBuf::try_from(tmp.path())?,
        ConfigLoadOptions {
            loader_overrides,
            cloud_config_bundle: CloudConfigBundleFixture::loader_with_enterprise_requirement(
                r#"allowed_approval_policies = ["never"]"#,
            ),
            ..Default::default()
        },
    )
    .await?;

    assert_eq!(state.requirements_toml().allowed_approval_policies, None);
    assert_eq!(
        state
            .requirements()
            .approval_policy
            .can_set(&AskForApproval::Never),
        Ok(())
    );

    Ok(())
}
