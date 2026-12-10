use std::error::Error;
use std::num::NonZeroU32;

use tempfile::TempDir;
use videnoa_controller::config::{ConfigError, ControllerConfig};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

fn complete_config() -> &'static str {
    r#"
[server]
host = "127.0.0.1"
port = 3001

[auth]
secure_cookie = false
session_absolute_seconds = 86400
session_idle_seconds = 3600

[scheduler]
paused = false
default_compute_slots = 1
prefetch_per_worker = 1
max_concurrent_uploads = 1
max_concurrent_downloads = 1

[timeouts]
health_seconds = 10
poll_seconds = 5
transfer_seconds = 300

[retry]
initial_seconds = 1
maximum_seconds = 60
max_attempts = 5
"#
}

#[test]
fn policy_only_config_loads_with_workspace_derived_paths() -> TestResult {
    // Given: a complete public policy document and an existing workspace.
    let workspace = TempDir::new()?;

    // When: it crosses the typed configuration boundary.
    let config = ControllerConfig::from_toml_in(complete_config(), workspace.path())?;

    // Then: policy values load and paths derive exclusively from the workspace.
    assert_eq!(config.server.port, 3001);
    assert!(!config.auth.secure_cookie);
    assert_eq!(config.scheduler.default_compute_slots.get(), 1);
    assert_eq!(config.paths.input_roots, [workspace.path()]);
    assert_eq!(config.paths.output_roots, [workspace.path()]);
    assert_eq!(config.paths.data_root, workspace.path().join("data"));
    assert_eq!(config.paths.temp_root, workspace.path().join("data"));
    Ok(())
}

#[test]
fn removed_path_and_password_fields_are_rejected() {
    // Given: removed media-root and credential-path fields.
    let legacy = format!(
        "{}\n[paths]\ninput_roots = [\"input\"]\n",
        complete_config()
    );
    let password = complete_config().replace(
        "secure_cookie = false",
        "password_hash_file = \"secret.phc\"\nsecure_cookie = false",
    );

    // When: either document crosses the strict boundary.
    let legacy_result = ControllerConfig::from_toml(&legacy);
    let password_result = ControllerConfig::from_toml(&password);

    // Then: neither removed capability nor credential path becomes runtime input.
    assert!(matches!(legacy_result, Err(ConfigError::Schema { .. })));
    assert!(matches!(password_result, Err(ConfigError::Schema { .. })));
}

#[test]
fn invalid_public_values_return_typed_errors() {
    // Given: representative schema and value boundary violations.
    let cases = [
        format!("{}\nunknown_key = true\n", complete_config()),
        complete_config().replace("health_seconds = 10", "health_seconds = 0"),
        complete_config().replace("default_compute_slots = 1", "default_compute_slots = 0"),
        complete_config().replace("port = 3001", "port = 70000"),
        complete_config().replace("initial_seconds = 1", "initial_seconds = 61"),
        complete_config().replace(
            "session_idle_seconds = 3600",
            "session_idle_seconds = 90000",
        ),
    ];

    // When/Then: every invalid document fails at the typed boundary.
    for source in cases {
        assert!(ControllerConfig::from_toml(&source).is_err());
    }
}

#[test]
fn session_lifetimes_beyond_one_hundred_years_are_rejected() {
    // Given: lifetimes past the bound that keeps session deadlines representable.
    let absolute = complete_config().replace(
        "session_absolute_seconds = 86400",
        "session_absolute_seconds = 10000000000000",
    );
    let both = absolute.replace(
        "session_idle_seconds = 3600",
        "session_idle_seconds = 10000000000000",
    );

    // When / Then: each lifetime field fails at the typed boundary.
    assert!(matches!(
        ControllerConfig::from_toml(&absolute),
        Err(ConfigError::NumericOverflow {
            field: "auth.session_absolute_seconds",
            ..
        })
    ));
    assert!(matches!(
        ControllerConfig::from_toml(&both),
        Err(ConfigError::NumericOverflow { .. })
    ));
}

#[test]
fn timeouts_and_retry_delays_share_the_one_hundred_year_bound() -> TestResult {
    // Given: a month-long transfer timeout, and one a second past the bound.
    let month = complete_config().replace("transfer_seconds = 300", "transfer_seconds = 2592000");
    let beyond = complete_config().replace("maximum_seconds = 60", "maximum_seconds = 3153600001");

    // When / Then: the month loads and the excess fails at the typed boundary.
    assert_eq!(
        ControllerConfig::from_toml(&month)?
            .timeouts
            .transfer
            .as_secs(),
        2_592_000
    );
    assert!(matches!(
        ControllerConfig::from_toml(&beyond),
        Err(ConfigError::NumericOverflow {
            field: "retry.maximum_seconds",
            ..
        })
    ));
    Ok(())
}

#[test]
fn serialization_roundtrip_preserves_every_public_field() -> TestResult {
    // Given: a non-default valid configuration.
    let source = complete_config()
        .replace("port = 3001", "port = 43210")
        .replace("paused = false", "paused = true")
        .replace("max_attempts = 5", "max_attempts = 9");
    let config = ControllerConfig::from_toml(&source)?;

    // When: it is projected and parsed again.
    let projected = config.to_toml()?;
    let reloaded = ControllerConfig::from_toml(&projected)?;

    // Then: editable paths and public policy survive without exposing credentials.
    assert_eq!(reloaded, config);
    assert!(projected.contains("[paths]"));
    assert!(projected.contains("data_root"));
    assert!(projected.contains("cache_root"));
    assert!(!projected.contains("password"));
    Ok(())
}

#[test]
fn configured_paths_resolve_relative_to_workspace() -> TestResult {
    // Given: portable relative roots in the public configuration document.
    let workspace = TempDir::new()?;
    let source = format!(
        "{}\n[paths]\ndata_root = \"state\"\ncache_root = \"media/.videnoa-cache\"\n",
        complete_config()
    );

    // When: Controller loads the document from its workspace.
    let config = ControllerConfig::from_toml_in(&source, workspace.path())?;

    // Then: both roots become unambiguous Controller-visible paths.
    assert_eq!(config.paths.data_root, workspace.path().join("state"));
    assert_eq!(
        config.paths.temp_root,
        workspace.path().join("media/.videnoa-cache")
    );
    Ok(())
}

#[test]
fn iroh_relays_are_optional_validated_and_preserved() -> TestResult {
    // Given: documents without, with valid, and with invalid self-hosted relays.
    let relays = format!(
        "{}\n[iroh]\nrelay_urls = [\"https://relay.example.test\"]\nuse_public_relays = true\n",
        complete_config()
    );
    let invalid = format!(
        "{}\n[iroh]\nrelay_urls = [\"ftp://relay.example.test\"]\n",
        complete_config()
    );
    let unknown = format!("{}\n[iroh]\ndiscovery = \"none\"\n", complete_config());

    // When / Then: no section keeps the public N0 network and adds nothing on write.
    let public = ControllerConfig::from_toml(complete_config())?;
    assert_eq!(public.iroh.relay_urls, Vec::<String>::new());
    assert!(!public.to_toml()?.contains("[iroh]"));

    // Relays load and survive the projection the settings API writes back.
    let configured = ControllerConfig::from_toml(&relays)?;
    assert_eq!(configured.iroh.relay_urls, ["https://relay.example.test"]);
    assert!(configured.iroh.use_public_relays);
    assert!(!public.iroh.use_public_relays);
    assert_eq!(
        ControllerConfig::from_toml(&configured.to_toml()?)?,
        configured
    );

    // Invalid URLs and unknown keys fail at the typed boundary.
    assert!(matches!(
        ControllerConfig::from_toml(&invalid),
        Err(ConfigError::Schema { .. })
    ));
    assert!(matches!(
        ControllerConfig::from_toml(&unknown),
        Err(ConfigError::Schema { .. })
    ));
    Ok(())
}

#[test]
fn history_retention_is_off_by_default_validated_and_preserved() -> TestResult {
    // Given: documents without, with, and with a zero retention period.
    let kept = format!("{}\n[history]\nretention_days = 30\n", complete_config());
    let zero = format!("{}\n[history]\nretention_days = 0\n", complete_config());

    // When / Then: no section keeps all history and adds nothing on write.
    let default = ControllerConfig::from_toml(complete_config())?;
    assert_eq!(default.history.retention_days, None);
    assert!(!default.to_toml()?.contains("[history]"));

    // A period loads and survives the projection the settings API writes back.
    let configured = ControllerConfig::from_toml(&kept)?;
    assert_eq!(configured.history.retention_days, NonZeroU32::new(30));
    assert_eq!(
        ControllerConfig::from_toml(&configured.to_toml()?)?,
        configured
    );

    // Zero would purge everything at once, so it is rejected.
    assert!(matches!(
        ControllerConfig::from_toml(&zero),
        Err(ConfigError::ZeroValue {
            field: "history.retention_days"
        })
    ));

    // A hundred years is the longest period; more is rejected.
    let century = format!("{}\n[history]\nretention_days = 36500\n", complete_config());
    let beyond = format!("{}\n[history]\nretention_days = 36501\n", complete_config());
    assert_eq!(
        ControllerConfig::from_toml(&century)?
            .history
            .retention_days,
        NonZeroU32::new(36_500)
    );
    assert!(matches!(
        ControllerConfig::from_toml(&beyond),
        Err(ConfigError::NumericOverflow {
            field: "history.retention_days",
            value: 36_501,
            maximum: 36_500,
        })
    ));
    Ok(())
}
