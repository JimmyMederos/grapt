//! First-run empty profile initialization and explicit account import.

use std::path::Path;

use grapt_connections::setup::first_use::{
    bootstrap_config as bootstrap, capture_legacy, capture_model_catalog, decode_config as decode,
    CONFIG_BYTES, INIT_PROFILE_SCHEMA, INVENTORY_BYTES,
};
use grapt_types::IdAuthority;

mod error;
mod staging;

use error::{ImportError, ProfileImportError};

// Let the Step watchdog govern the opening schedule, including its
// longest retry. Explicit limits in existing profiles remain authoritative.
const SERVICE_CONFIG: &[u8] = b"slot=product\ninstance=terminal\nenvironment=local\nversion=0.1.0\nserve_window_ms=86400000\nprovider_mode=production\nprovider_connect_ms=10000\nprovider_response_head_ms=180000\nprovider_active_attempts=64\n";

fn capture(path: &Path, maximum: usize) -> Result<Vec<u8>, ImportError> {
    grapt_connections::setup::first_use::capture_input(path, maximum).map_err(ImportError::from)
}

pub(crate) fn initialize_empty(requested: &Path) -> Result<String, ProfileImportError> {
    if !requested.is_absolute() {
        return Err(ImportError::RelativeEmptyProfile.into());
    }
    let _protection = grapt_login::profile_security::ProtectionBatch::begin()
        .map_err(ImportError::ProtectionBatch)?;
    let root = staging::initialize(requested, |root| -> Result<(), ImportError> {
        let build = super::executable_build()?;
        // This is the same first contact as explicit import, scoped to this
        // initializer's unpublished private directory. No target is needed.
        drop(grapt_platform::PlatformFirstContact::inspect(root).open(&build)?);
        let config = serde_json::json!({
            "product":{"build":build},
        });
        super::write_new(
            &root.join("grapt.jsonc"),
            &serde_json::to_vec_pretty(&config).map_err(ImportError::EncodeEmptyConfig)?,
        )?;
        super::write_new(&root.join("service.conf"), SERVICE_CONFIG)?;
        let ids = grapt_store::OsRandomIds::seed().map_err(ImportError::AuthenticationSeed)?;
        let authentication = format!("terminal:{}{}", ids.mint().as_str(), ids.mint().as_str());
        super::write_new(&root.join("basic.credential"), authentication.as_bytes())?;
        super::write_new(
            &root.join("model-catalog.json"),
            &grapt_connections::catalog::bundled()?,
        )?;
        grapt_connections::store::Store::open(root)
            .and_then(|mut store| {
                store.save(&grapt_connections::store::Connections {
                    connections: Vec::new(),
                    default_model: None,
                })
            })
            .map_err(ImportError::EmptyConnections)?;
        Ok(())
    })?;
    Ok(
        serde_json::json!({"schema":INIT_PROFILE_SCHEMA, "service":root,
        "outcome":"setup-required"})
        .to_string(),
    )
}

pub(crate) fn initialize(requested: &Path, source: &Path) -> Result<String, ProfileImportError> {
    if !requested.is_absolute() || !source.is_absolute() {
        return Err(ImportError::RelativeImport.into());
    }
    let _protection = grapt_login::profile_security::ProtectionBatch::begin()
        .map_err(ImportError::ProtectionBatch)?;
    let source_identity =
        same_file::Handle::from_path(source).map_err(ImportError::RetainSource)?;
    // A profile from before the rename is imported from its legacy file; the
    // NEW profile is always written under the current name.
    let source_spelling = grapt_extensions::legacy_names::config_spelling(source);
    let source_config = source.join(source_spelling.config_jsonc());
    let original = capture(&source_config, CONFIG_BYTES)?;
    let parsed = decode(&original)?;
    let mut managed = grapt_connections::store::ProfileImport::capture(source)
        .map_err(ImportError::CaptureConnections)?;
    let (captured, sign_in) = if managed.is_some() {
        (capture_model_catalog(source)?, None)
    } else {
        capture_legacy(source, &parsed)?
    };
    let build = super::executable_build().map_err(ImportError::from)?;
    let initial = bootstrap(&original, &parsed, &build)?;
    let root = staging::initialize(requested, |root| -> Result<(), ImportError> {
        #[cfg(test)]
        tests::fresh_crash::cut(requested, "directory").map_err(ImportError::CrashFixture)?;
        super::write_new(&root.join("grapt.jsonc"), &initial)?;
        #[cfg(test)]
        tests::fresh_crash::cut(requested, "config").map_err(ImportError::CrashFixture)?;
        for (name, bytes) in &captured {
            super::write_new(&root.join(name), bytes)?;
        }
        if let Some(tokens) = &sign_in {
            grapt_login::chatgpt::save(root, tokens).map_err(ImportError::SaveSignIn)?;
        }
        super::write_new(&root.join("service.conf"), SERVICE_CONFIG)?;
        let ids = grapt_store::OsRandomIds::seed().map_err(ImportError::AuthenticationSeed)?;
        let authentication = format!("terminal:{}{}", ids.mint().as_str(), ids.mint().as_str());
        super::write_new(&root.join("basic.credential"), authentication.as_bytes())?;
        if let Some(managed) = &mut managed {
            managed
                .install(root, ids.mint().as_str())
                .map_err(ImportError::InstallConnections)?;
        }
        #[cfg(test)]
        tests::fresh_crash::cut(requested, "inputs").map_err(ImportError::CrashFixture)?;
        drop(
            grapt_platform::PlatformOwner::prepare(root)
                .map_err(ImportError::PrepareProfile)?
                .settle(),
        );
        #[cfg(test)]
        tests::fresh_crash::cut(requested, "store").map_err(ImportError::CrashFixture)?;
        #[cfg(test)]
        tests::fresh_crash::cut(requested, "final-config").map_err(ImportError::CrashFixture)?;
        // First run and explicit import publish the managed connection generation
        // within the same unpublished profile; no extra live-profile write path.
        grapt_platform::PublishedConfig::load(root)?.ensure_connection_store()?;
        if let Some(managed) = &managed {
            managed.check().map_err(ImportError::ManagedSourceChanged)?;
        } else {
            let (current_files, current_sign_in) = capture_legacy(source, &parsed)?;
            if current_files != captured || current_sign_in != sign_in {
                return Err(ImportError::InputsChanged);
            }
            grapt_connections::store::ProfileImport::require_absent(source)
                .map_err(ImportError::ConnectionsChanged)?;
        }
        if same_file::Handle::from_path(source).map_err(ImportError::SourceChanged)?
            != source_identity
            || grapt_extensions::legacy_names::config_resolution(source).spelling != source_spelling
            || capture(&source_config, CONFIG_BYTES)? != original
        {
            return Err(ImportError::InputsChanged);
        }
        if managed.is_some() {
            for (name, bytes) in &captured {
                let current = capture(&source.join(name), INVENTORY_BYTES)
                    .map_err(|error| ImportError::CapturedInputChanged(Box::new(error)))?;
                if current != *bytes {
                    return Err(ImportError::InputsChanged);
                }
            }
            if captured.is_empty() {
                match std::fs::symlink_metadata(source.join("model-catalog.json")) {
                    Ok(_) => return Err(ImportError::InputsChanged),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(ImportError::CatalogChanged(error)),
                }
            }
        }
        Ok(())
    })?;
    Ok(serde_json::json!({"schema":INIT_PROFILE_SCHEMA, "service":root, "outcome":"configured", "provider_calls":0, "next":"grapt code --profile <profile> [repository]"}).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;
    pub(super) mod fresh_crash;
    mod local_inventory;
    mod sign_in;

    pub(super) struct Scratch(pub(super) std::path::PathBuf);

    impl Scratch {
        pub(super) fn new(name: &str) -> Result<Self, String> {
            let ids = grapt_store::OsRandomIds::seed().map_err(|error| error.to_string())?;
            let root = std::env::temp_dir().join(format!("frc-{name}-{}", ids.mint().as_str()));
            std::fs::create_dir(&root).map_err(|error| error.to_string())?;
            grapt_login::profile_security::isolate_test_keystore()
                .map_err(|error| error.to_string())?;
            Ok(Self(root))
        }

        pub(super) fn account(&self) -> Result<std::path::PathBuf, String> {
            let source = self.0.join("account");
            std::fs::create_dir(&source).map_err(|error| error.to_string())?;
            super::super::write_new(&source.join("grapt.jsonc"), br#"{
                // Existing configuration is kept; setup owns only the build.
                "provider":{"id":"openai","model":"test-model","base_model":"test-model","family":"test-model",
                    "route":"test-route","account":"test-account","credential_version":"test-v1","policy_version":"test-policy","variants":[]},
                "precise":9007199254740993,"explicit_null":null,
            }"#)?;
            super::super::write_new(
                &source.join("provider.credential"),
                b"FRC_DUMMY_CREDENTIAL_NO_PROVIDER_CALL",
            )?;
            Ok(source)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _owned_fixture_cleanup = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn frc_setup_imports_existing_account_without_a_source_store_or_provider_call(
    ) -> Result<(), String> {
        let scratch = Scratch::new("import")?;
        let source = scratch.account()?;
        let before = capture(&source.join("grapt.jsonc"), CONFIG_BYTES)?;
        let target = scratch.0.join("new-profile");
        let receipt: serde_json::Value = serde_json::from_str(&initialize(&target, &source)?)
            .map_err(|error| error.to_string())?;
        assert_eq!(receipt["provider_calls"], 0);
        let config = crate::input::read_config(&target.join("service.conf"), "test")
            .map_err(|error| error.to_string())?;
        let policy =
            grapt_runtime::StepPolicy::ruled_default().map_err(|error| error.to_string())?;
        assert_eq!(
            u128::from(config.provider_response_head_ms),
            policy.stream_silence().as_millis()
        );
        assert!(!source.join("database.sqlite3").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| {
                std::fs::metadata(path)
                    .map(|metadata| metadata.permissions().mode() & 0o777)
                    .map_err(|error| error.to_string())
            };
            assert_eq!(mode(&target)?, 0o700, "the profile holds credentials");
            assert_eq!(mode(&target.join("provider.credential"))?, 0o600);
        }
        assert_eq!(capture(&source.join("grapt.jsonc"), CONFIG_BYTES)?, before);
        let after = capture(&target.join("grapt.jsonc"), CONFIG_BYTES)?;
        let parsed = decode(&after).map_err(|error| error.to_string())?;
        assert!(
            parsed.value().get("store").is_none(),
            "setup wrote a store setting the store no longer reads"
        );
        assert!(String::from_utf8(after)
            .map_err(|error| error.to_string())?
            .contains("\"precise\":9007199254740993,\"explicit_null\":null"));
        let platform =
            grapt_platform::PlatformOwner::prepare(&target).map_err(|error| error.to_string())?;
        assert_eq!(
            platform
                .target()
                .map_err(|error| error.to_string())?
                .provider()
                .as_str(),
            "openai"
        );
        drop(platform.settle());
        let already_configured = initialize(&target, &source)
            .err()
            .ok_or("setup overwrote an existing profile")?;
        assert!(
            already_configured.to_string().contains("already published")
                && already_configured.to_string().contains("use it"),
            "a verified complete own profile must be named as published: {already_configured}"
        );
        Ok(())
    }

    #[test]
    fn frc_setup_keeps_the_public_catalog_and_connected_model_inventory() -> Result<(), String> {
        let scratch = Scratch::new("inventory")?;
        let source = scratch.account()?;
        let mut config: serde_json::Value = serde_json::json!({
            "provider":{"id":"openai","model":"test-model","base_model":"test-model","family":"test-model",
                "route":"test-route","account":"test-account","credential_version":"test-v1","policy_version":"test-policy","variants":[]},
            "catalog":{"source":"models.dev-chatgpt"}
        });
        config["store"] = serde_json::json!({"authority":"open-ready"});
        std::fs::write(
            source.join("grapt.jsonc"),
            serde_json::to_vec(&config).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        let catalog = serde_json::to_vec(&serde_json::json!({"openai":{"id":"openai","name":"OpenAI","npm":"@ai-sdk/openai",
            "models":{"test-model":{"id":"test-model","name":"Test Model","family":"test-model","tool_call":true,
                "modalities":{"input":["text"],"output":["text"]},"limit":{"output":32000}}}}}))
            .map_err(|error| error.to_string())?;
        let connected = serde_json::to_vec(&serde_json::json!({"models":[{"slug":"test-model","visibility":"list","context_window":128000,"supported_reasoning_levels":[]}]}))
            .map_err(|error| error.to_string())?;
        super::super::write_new(&source.join("account-models.json"), &connected)?;
        let target = scratch.0.join("new-profile");
        let missing = initialize(&target, &source)
            .err()
            .ok_or("missing public catalog accepted")?;
        assert!(missing.to_string().contains("model-catalog.json"));
        assert!(!target.exists());
        super::super::write_new(&source.join("model-catalog.json"), &catalog)?;
        initialize(&target, &source)?;
        assert_eq!(
            capture(&target.join("model-catalog.json"), INVENTORY_BYTES)?,
            catalog
        );
        assert_eq!(
            capture(&target.join("account-models.json"), INVENTORY_BYTES)?,
            connected
        );
        Ok(())
    }

    #[test]
    fn frc_setup_missing_and_invalid_credentials_do_not_substitute_a_script() -> Result<(), String>
    {
        let scratch = Scratch::new("credentials")?;
        let source = scratch.account()?;
        std::fs::remove_file(source.join("provider.credential"))
            .map_err(|error| error.to_string())?;
        let target = scratch.0.join("missing-profile");
        let missing = initialize(&target, &source)
            .err()
            .ok_or("missing credential was accepted")?;
        assert_eq!(
            missing.to_string(),
            format!(
                "account input {} is missing; supply the explicitly named file",
                source.join("provider.credential").display()
            )
        );
        assert_eq!(
            missing
                .source()
                .and_then(Error::source)
                .and_then(|cause| cause.downcast_ref::<std::io::Error>())
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::NotFound)
        );
        assert!(
            !target.exists(),
            "missing input must fail before profile creation"
        );
        super::super::write_new(&source.join("provider.credential"), &[0xff])?;
        let invalid = initialize(&target, &source)
            .err()
            .ok_or("invalid credential was accepted")?;
        assert_eq!(
            invalid.to_string(),
            "configured account credential was rejected; repair the named credential file"
        );
        assert!(
            std::iter::successors(invalid.source(), |&error| error.source()).any(|cause| {
                matches!(
                    cause.downcast_ref::<grapt_platform::PlatformRefusal>(),
                    Some(grapt_platform::PlatformRefusal::Credential(
                        grapt_platform::CredentialRefusal::Encoding
                    ))
                )
            })
        );
        assert!(
            !target.exists(),
            "a refused staged profile must never be published"
        );
        assert!(!target.join("local-plan.json").exists());
        Ok(())
    }

    #[test]
    fn frc_setup_invalid_config_reports_no_secret_and_creates_no_profile() -> Result<(), String> {
        let scratch = Scratch::new("invalid-config")?;
        let source = scratch.account()?;
        std::fs::write(
            source.join("grapt.jsonc"),
            b"{\"secret\":\"FRC_SECRET_SENTINEL\",broken}",
        )
        .map_err(|error| error.to_string())?;
        let target = scratch.0.join("new-profile");
        let error = initialize(&target, &source)
            .err()
            .ok_or("invalid config was accepted")?;
        assert_eq!(
            error.to_string(),
            "account configuration is invalid JSONC; repair grapt.jsonc"
        );
        assert!(error
            .source()
            .and_then(Error::source)
            .is_some_and(|cause| cause.is::<grapt_config::JsoncError>()));
        assert!(!error.to_string().contains("FRC_SECRET_SENTINEL"));
        assert!(!target.exists());
        Ok(())
    }
}
