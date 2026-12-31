use gat_command::{
    ConfigAction, ConfigChange, ConfigError, ConfigOutcome, ConfigRequest, ConfigScalarValue,
    ConfigSource,
};
use gat_core::config::{ConfigScope, IngestStrategy, MaterializationMode};
use gat_core::config_keys::{ConfigResource, SettingKey};
use gat_core::lifecycle::Surface;
use gat_core::lock::LockShardLevels;
use gat_engine::Repository;

/// Configuration does not need a Git repository.
fn repository() -> (tempfile::TempDir, Repository) {
    let temp = tempfile::tempdir().unwrap();
    let repo = gat_engine::test_support::repository(temp.path());
    (temp, repo)
}

fn config(repo: &Repository, request: ConfigRequest) -> Result<ConfigOutcome, ConfigError> {
    gat_command::config(repo, request, &|_| {})
}

const fn request(key: SettingKey, action: ConfigAction) -> ConfigRequest {
    ConfigRequest::new(key, action, ConfigScope::Project)
}

const fn scoped_request(
    key: SettingKey,
    action: ConfigAction,
    scope: ConfigScope,
) -> ConfigRequest {
    ConfigRequest::new(key, action, scope)
}

#[test]
fn raw_keys_and_action_cardinality_follow_the_typed_registry() {
    let err = ConfigRequest::from_raw(
        "cache.link".to_string(),
        ConfigAction::Get,
        ConfigScope::Project,
    )
    .unwrap_err();
    let ConfigError::UnknownKey { key } = err else {
        panic!("expected an unknown key");
    };
    assert_eq!(key, "cache.link");

    let (_temp, repo) = repository();
    for key in SettingKey::CANONICAL {
        config(&repo, request(key, ConfigAction::Get))
            .unwrap_or_else(|error| panic!("{key} has no command handler: {error}"));
    }

    assert!(matches!(
        config(
            &repo,
            request(SettingKey::CacheLocation, ConfigAction::Set(Vec::new()))
        ),
        Err(ConfigError::WrongValueCount {
            key: SettingKey::CacheLocation,
            got: 0
        })
    ));
    assert!(matches!(
        config(
            &repo,
            request(SettingKey::CacheLocation, ConfigAction::Clear)
        ),
        Err(ConfigError::ClearNotSupportedForScalar {
            key: SettingKey::CacheLocation
        })
    ));
    assert!(matches!(
        config(
            &repo,
            request(SettingKey::GitIgnorePatterns, ConfigAction::Set(Vec::new()))
        ),
        Err(ConfigError::EmptyListNotAllowed {
            key: SettingKey::GitIgnorePatterns
        })
    ));
}

#[test]
fn resource_keys_are_rejected_before_execution_for_every_config_action() {
    for (key, expected) in [
        ("remotes.origin.url", ConfigResource::Remote),
        ("remotes.default", ConfigResource::Remote),
        ("routes.data.remote", ConfigResource::Route),
        ("mounts.models.rev", ConfigResource::Mount),
        ("mounts.models.rev_lock", ConfigResource::Mount),
        ("selections.training.include", ConfigResource::Selection),
        ("selections.default", ConfigResource::Selection),
        ("mounts", ConfigResource::Mount),
        ("routes.data.unknown", ConfigResource::Route),
    ] {
        for action in [
            ConfigAction::Get,
            ConfigAction::Set(vec!["value".to_string()]),
            ConfigAction::Clear,
            ConfigAction::Unset,
        ] {
            let expected_action = match action {
                ConfigAction::Get => gat_command::ResourceAction::Inspect,
                ConfigAction::Clear | ConfigAction::Unset => {
                    gat_command::ResourceAction::Reset(ConfigScope::Local)
                }
                ConfigAction::Set(_) => gat_command::ResourceAction::Edit(ConfigScope::Local),
            };
            let error =
                ConfigRequest::from_raw(key.to_string(), action, ConfigScope::Local).unwrap_err();
            assert!(matches!(
                error,
                ConfigError::ManagedResource { key: rejected, resource, action }
                    if rejected == key && resource == expected && action == expected_action
            ));
        }
    }
    for key in [
        "mounts_extra.models.rev",
        "remote.origin.url",
        "cache.unknown",
    ] {
        assert!(matches!(
            ConfigRequest::from_raw(key.to_string(), ConfigAction::Get, ConfigScope::Project),
            Err(ConfigError::UnknownKey { .. })
        ));
    }
}

#[test]
fn materialization_strategy_preserves_order_and_rejected_changes_do_not_write() {
    let (temp, repo) = repository();
    let set = config(
        &repo,
        request(
            SettingKey::CacheMaterializationStrategy,
            ConfigAction::Set(vec![
                "reflink".to_string(),
                "hardlink".to_string(),
                "copy".to_string(),
            ]),
        ),
    )
    .unwrap();
    assert_eq!(
        set,
        ConfigOutcome::Changed {
            scope: ConfigScope::Project,
            change: ConfigChange::SetList {
                key: SettingKey::CacheMaterializationStrategy,
                values: vec![
                    "reflink".to_string(),
                    "hardlink".to_string(),
                    "copy".to_string()
                ],
            },
            masked_by: None,
        }
    );
    assert_eq!(
        repo.load_config()
            .unwrap()
            .cache
            .materialization_strategy
            .unwrap()
            .modes(),
        &[
            MaterializationMode::Reflink,
            MaterializationMode::Hardlink,
            MaterializationMode::Copy
        ]
    );

    let path = temp.path().join("gat.yaml");
    let before = std::fs::read(&path).unwrap();
    assert!(matches!(
        config(
            &repo,
            request(
                SettingKey::CacheMaterializationStrategy,
                ConfigAction::Set(vec!["teleport".to_string()])
            )
        ),
        Err(ConfigError::Config(
            gat_core::config::ConfigError::InvalidSettingValue {
                reason: gat_core::settings::SettingValueError::InvalidValue,
                ..
            }
        ))
    ));
    assert!(matches!(
        config(
            &repo,
            request(
                SettingKey::CacheMaterializationStrategy,
                ConfigAction::Set(vec!["copy".to_string(), "copy".to_string()])
            )
        ),
        Err(ConfigError::Config(
            gat_core::config::ConfigError::InvalidSettingValue {
                reason: gat_core::settings::SettingValueError::DuplicateElement,
                ..
            }
        ))
    ));
    assert!(matches!(
        config(
            &repo,
            request(
                SettingKey::CacheMaterializationStrategy,
                ConfigAction::Clear
            )
        ),
        Err(ConfigError::ClearAlwaysInvalid {
            key: SettingKey::CacheMaterializationStrategy,
            ..
        })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);

    config(
        &repo,
        request(
            SettingKey::CacheMaterializationStrategy,
            ConfigAction::Unset,
        ),
    )
    .unwrap();
    assert_eq!(
        config(
            &repo,
            request(SettingKey::CacheMaterializationStrategy, ConfigAction::Get)
        )
        .unwrap(),
        ConfigOutcome::Values {
            key: SettingKey::CacheMaterializationStrategy,
            values: vec!["copy".to_string()],
            source: ConfigSource::Default
        }
    );
}

#[test]
fn ingest_strategy_is_typed_and_lifecycle_reads_reuse_the_config_snapshot() {
    let (_temp, repo) = repository();
    let observed = std::cell::RefCell::new(Vec::new());
    let before = gat_engine::test_support::config_loads();
    let outcome = gat_command::config(
        &repo,
        request(SettingKey::CacheIngestStrategy, ConfigAction::Get),
        &|surface| {
            if let Surface::ConfigValue { key, value } = surface {
                observed
                    .borrow_mut()
                    .push((key.to_string(), value.to_string()));
            }
        },
    )
    .unwrap();
    assert_eq!(gat_engine::test_support::config_loads() - before, 1);
    assert_eq!(
        outcome,
        ConfigOutcome::Value {
            key: SettingKey::CacheIngestStrategy,
            value: ConfigScalarValue::IngestStrategy(IngestStrategy::Safe),
            source: ConfigSource::Default
        }
    );
    assert_eq!(
        observed.into_inner(),
        vec![("cache.ingest_strategy".to_string(), "safe".to_string())]
    );

    for (raw, expected) in [
        ("hybrid", IngestStrategy::Hybrid),
        ("mmap", IngestStrategy::Mmap),
    ] {
        assert_eq!(
            config(
                &repo,
                request(
                    SettingKey::CacheIngestStrategy,
                    ConfigAction::Set(vec![raw.to_string()])
                )
            )
            .unwrap(),
            ConfigOutcome::Changed {
                scope: ConfigScope::Project,
                change: ConfigChange::Set {
                    key: SettingKey::CacheIngestStrategy,
                    value: ConfigScalarValue::IngestStrategy(expected),
                },
                masked_by: None,
            }
        );
    }
    assert!(matches!(
        config(
            &repo,
            request(
                SettingKey::CacheIngestStrategy,
                ConfigAction::Set(vec!["teleport".to_string()])
            )
        ),
        Err(ConfigError::Config(
            gat_core::config::ConfigError::InvalidSettingValue {
                reason: gat_core::settings::SettingValueError::InvalidValue,
                ..
            }
        ))
    ));
}

#[test]
fn cache_location_stays_typed_and_get_loads_config_once() {
    let (temp, repo) = repository();
    let outcome = config(
        &repo,
        request(
            SettingKey::CacheLocation,
            ConfigAction::Set(vec!["shared-cache".to_string()]),
        ),
    )
    .unwrap();
    assert!(matches!(
        outcome,
        ConfigOutcome::Changed {
            scope: ConfigScope::Project,
            change: ConfigChange::Set {
                key: SettingKey::CacheLocation,
                value: ConfigScalarValue::CacheLocation(ref value),
            },
            masked_by: None,
        } if value.as_path() == std::path::Path::new("shared-cache")
    ));

    let before_loads = gat_engine::test_support::config_loads();
    let outcome = config(&repo, request(SettingKey::CacheLocation, ConfigAction::Get)).unwrap();
    assert_eq!(gat_engine::test_support::config_loads() - before_loads, 1);
    assert_eq!(
        outcome,
        ConfigOutcome::Value {
            key: SettingKey::CacheLocation,
            value: ConfigScalarValue::Path(temp.path().join("shared-cache")),
            source: ConfigSource::Scope(ConfigScope::Project)
        }
    );
}

#[test]
fn boolean_settings_are_typed_and_local_false_overrides_project_true() {
    let (_temp, repo) = repository();
    for key in [
        SettingKey::SyncTrustState,
        SettingKey::SyncAutoFetch,
        SettingKey::SyncAutoRepair,
    ] {
        assert_eq!(
            config(&repo, request(key, ConfigAction::Get)).unwrap(),
            ConfigOutcome::Value {
                key,
                value: ConfigScalarValue::Boolean(false),
                source: ConfigSource::Default
            }
        );
        assert_eq!(
            config(
                &repo,
                request(key, ConfigAction::Set(vec!["true".to_string()]))
            )
            .unwrap(),
            ConfigOutcome::Changed {
                scope: ConfigScope::Project,
                change: ConfigChange::Set {
                    key,
                    value: ConfigScalarValue::Boolean(true),
                },
                masked_by: None,
            }
        );
        assert!(matches!(
            config(
                &repo,
                request(key, ConfigAction::Set(vec!["nope".to_string()]))
            ),
            Err(ConfigError::Config(
                gat_core::config::ConfigError::InvalidSettingValue {
                    reason: gat_core::settings::SettingValueError::InvalidBoolean,
                    ..
                }
            ))
        ));
        config(
            &repo,
            scoped_request(
                key,
                ConfigAction::Set(vec!["false".to_string()]),
                ConfigScope::Local,
            ),
        )
        .unwrap();
        assert_eq!(
            config(&repo, request(key, ConfigAction::Get)).unwrap(),
            ConfigOutcome::Value {
                key,
                value: ConfigScalarValue::Boolean(false),
                source: ConfigSource::Scope(ConfigScope::Local)
            }
        );
    }
}

#[test]
fn shard_levels_are_typed_and_invalid_values_do_not_replace_the_saved_value() {
    let (temp, repo) = repository();
    assert_eq!(
        config(
            &repo,
            request(SettingKey::LockShardLevels, ConfigAction::Get)
        )
        .unwrap(),
        ConfigOutcome::Value {
            key: SettingKey::LockShardLevels,
            value: ConfigScalarValue::ShardLevels(LockShardLevels::new(0).unwrap()),
            source: ConfigSource::Default
        }
    );
    config(
        &repo,
        request(
            SettingKey::LockShardLevels,
            ConfigAction::Set(vec!["2".to_string()]),
        ),
    )
    .unwrap();
    let before = std::fs::read(temp.path().join("gat.yaml")).unwrap();
    for invalid in ["5", "not-a-number"] {
        assert!(matches!(
            config(
                &repo,
                request(
                    SettingKey::LockShardLevels,
                    ConfigAction::Set(vec![invalid.to_string()])
                )
            ),
            Err(ConfigError::Config(_))
        ));
    }
    assert_eq!(std::fs::read(temp.path().join("gat.yaml")).unwrap(), before);
    assert_eq!(
        repo.load_config().unwrap().lock.shard_levels,
        Some(LockShardLevels::new(2).unwrap())
    );
}

#[test]
fn list_edits_report_the_written_change_and_any_higher_priority_source() {
    let (_temp, repo) = repository();
    let key = SettingKey::GitIgnorePatterns;
    let local = Some(ConfigSource::Scope(ConfigScope::Local));
    for (scope, action, change, masked_by) in [
        (
            ConfigScope::Local,
            ConfigAction::Clear,
            ConfigChange::Cleared { key },
            None,
        ),
        (
            ConfigScope::Project,
            ConfigAction::Set(vec!["*.bin".into()]),
            ConfigChange::SetList {
                key,
                values: vec!["*.bin".into()],
            },
            local,
        ),
        (
            ConfigScope::Project,
            ConfigAction::Clear,
            ConfigChange::Cleared { key },
            local,
        ),
        (
            ConfigScope::Project,
            ConfigAction::Unset,
            ConfigChange::Unset { key },
            local,
        ),
        (
            ConfigScope::Local,
            ConfigAction::Unset,
            ConfigChange::Unset { key },
            None,
        ),
    ] {
        assert_eq!(
            config(&repo, scoped_request(key, action, scope)).unwrap(),
            ConfigOutcome::Changed {
                scope,
                change,
                masked_by
            }
        );
    }
}

#[test]
fn ignore_patterns_preserve_commas() {
    let (temp, repo) = repository();
    let values = vec![
        "*.safetensors".to_string(),
        "/artifacts,legacy/**/*.bin".to_string(),
    ];
    let outcome = config(
        &repo,
        request(
            SettingKey::GitIgnorePatterns,
            ConfigAction::Set(values.clone()),
        ),
    )
    .unwrap();
    assert_eq!(
        outcome,
        ConfigOutcome::Changed {
            scope: ConfigScope::Project,
            change: ConfigChange::SetList {
                key: SettingKey::GitIgnorePatterns,
                values: values.clone(),
            },
            masked_by: None,
        }
    );
    assert_eq!(
        config(
            &repo,
            request(SettingKey::GitIgnorePatterns, ConfigAction::Get)
        )
        .unwrap(),
        ConfigOutcome::Values {
            key: SettingKey::GitIgnorePatterns,
            values: values.clone(),
            source: ConfigSource::Scope(ConfigScope::Project)
        }
    );
    let yaml = std::fs::read_to_string(temp.path().join("gat.yaml")).unwrap();
    assert!(yaml.contains("ignore_patterns"));

    config(
        &repo,
        scoped_request(
            SettingKey::GitIgnorePatterns,
            ConfigAction::Clear,
            ConfigScope::Local,
        ),
    )
    .unwrap();
    assert_eq!(
        config(
            &repo,
            request(SettingKey::GitIgnorePatterns, ConfigAction::Get)
        )
        .unwrap(),
        ConfigOutcome::Values {
            key: SettingKey::GitIgnorePatterns,
            values: Vec::new(),
            source: ConfigSource::Scope(ConfigScope::Local)
        }
    );
    config(
        &repo,
        scoped_request(
            SettingKey::GitIgnorePatterns,
            ConfigAction::Unset,
            ConfigScope::Local,
        ),
    )
    .unwrap();
    assert_eq!(
        config(
            &repo,
            request(SettingKey::GitIgnorePatterns, ConfigAction::Get)
        )
        .unwrap(),
        ConfigOutcome::Values {
            key: SettingKey::GitIgnorePatterns,
            values,
            source: ConfigSource::Scope(ConfigScope::Project)
        }
    );
}

#[test]
fn saved_selections_resolve_without_worktree_or_lock_and_keep_sparse_definitions() {
    use gat_command::{SelectionOutcome, SelectionRequest, named_selection, saved_selection};
    use gat_core::config::SelectionConfig;
    use gat_core::globs::GatGlobPattern;
    use gat_core::lexical_path::GatSubpath;

    let (temp, repo) = repository();
    for (name, definition, matches_future) in [
        (
            "future",
            SelectionConfig {
                path: GatSubpath::normalize("future-assets").unwrap(),
                ..Default::default()
            },
            true,
        ),
        (
            "none",
            SelectionConfig {
                exclude: vec![GatGlobPattern::parse("**").unwrap()],
                ..Default::default()
            },
            false,
        ),
    ] {
        let outcome = saved_selection(
            &repo,
            SelectionRequest::Add {
                name: name.into(),
                definition,
                scope: ConfigScope::Project,
            },
        )
        .unwrap();
        assert!(matches!(
            outcome,
            SelectionOutcome::Saved {
                unrestricted: false,
                ..
            }
        ));
        let selection = named_selection(&repo, &name.into()).unwrap();
        assert!(!selection.matches_str("root.bin"));
        assert_eq!(
            selection.matches_str("future-assets/model.bin"),
            matches_future
        );
        // Resolving consumes only the in-memory configuration, not the saved definition.
        assert!(named_selection(&repo, &name.into()).is_ok());
    }
    assert!(!temp.path().join("gat.lock").exists());
    assert!(!temp.path().join("future-assets").exists());
    std::fs::write(
        temp.path().join("gat.yaml"),
        "selections:\n  all: {}\n  default: all\n",
    )
    .unwrap();
    let selection = named_selection(&repo, &"all".into()).unwrap();
    assert!(selection.is_unrestricted());
    assert!(selection.matches_str("root.bin"));
    assert!(selection.matches_str("future-assets/model.bin"));
    let outcome = saved_selection(
        &repo,
        SelectionRequest::Default {
            action: gat_engine::DefaultAction::Get,
            scope: ConfigScope::Project,
        },
    )
    .unwrap();
    let SelectionOutcome::Default {
        effective: Some(default),
        ..
    } = outcome
    else {
        panic!("expected the persisted default");
    };
    assert!(default.record.definition.is_unrestricted());
}

#[test]
fn default_mutations_report_candidate_provenance_from_one_config_snapshot() {
    use gat_command::{RemoteOutcome, RemoteRequest, SelectionOutcome, SelectionRequest};
    use gat_core::config::{Config, RemoteConfig};
    use gat_core::endpoint::RemoteUrlTemplate;

    for selection in [true, false] {
        let (_temp, repo) = repository();
        let mut config = Config::default();
        for name in ["one", "two"] {
            config
                .selections
                .by_name
                .insert(name.into(), Default::default());
            config.remotes.by_name.insert(
                name.into(),
                RemoteConfig {
                    // hygiene-ok: configuration-only fixture; no remote is opened.
                    url: RemoteUrlTemplate::from_string("file:///unused".into()),
                },
            );
        }
        repo.write_scoped_config_fixture(&config, ConfigScope::Project)
            .unwrap();
        for (name, scope, expected, chosen) in [
            (
                Some("one"),
                ConfigScope::Project,
                Some("one"),
                Some(ConfigScope::Project),
            ),
            (
                Some("two"),
                ConfigScope::Local,
                Some("two"),
                Some(ConfigScope::Local),
            ),
            // A project edit must still report the higher-priority local choice.
            (
                Some("one"),
                ConfigScope::Project,
                Some("two"),
                Some(ConfigScope::Local),
            ),
            (
                None,
                ConfigScope::Local,
                Some("one"),
                Some(ConfigScope::Project),
            ),
            (None, ConfigScope::Project, None, None),
        ] {
            let before = gat_engine::test_support::config_loads();
            let (actual, chosen_in, defined_in) = if selection {
                let SelectionOutcome::Default {
                    effective: default,
                    action,
                    scope: saved_in,
                } = gat_command::saved_selection(
                    &repo,
                    SelectionRequest::Default {
                        action: name.map_or(gat_engine::DefaultAction::Unset, |name| {
                            gat_engine::DefaultAction::Set(name.into())
                        }),
                        scope,
                    },
                )
                .unwrap()
                else {
                    panic!("expected selection default");
                };
                assert!(
                    default
                        .as_ref()
                        .is_none_or(|default| default.record.is_default)
                );
                assert_eq!(saved_in, scope);
                match action {
                    gat_engine::DefaultAction::Set(saved) => assert_eq!(Some(saved.as_str()), name),
                    gat_engine::DefaultAction::Unset => assert!(name.is_none()),
                    gat_engine::DefaultAction::Get => panic!("missing default change"),
                }
                let chosen_in = default.as_ref().map(|default| default.chosen_in);
                let defined_in = default.as_ref().map(|default| default.record.scope);
                (
                    default.map(|default| default.record.name.as_str().to_owned()),
                    chosen_in,
                    defined_in,
                )
            } else {
                let RemoteOutcome::Default {
                    effective: default,
                    action,
                    scope: saved_in,
                } = gat_command::remote(
                    &repo,
                    RemoteRequest::Default {
                        action: name.map_or(gat_engine::DefaultAction::Unset, |name| {
                            gat_engine::DefaultAction::Set(name.into())
                        }),
                        scope,
                    },
                )
                .unwrap()
                else {
                    panic!("expected remote default");
                };
                assert_eq!(saved_in, scope);
                match action {
                    gat_engine::DefaultAction::Set(saved) => assert_eq!(Some(saved.as_str()), name),
                    gat_engine::DefaultAction::Unset => assert!(name.is_none()),
                    gat_engine::DefaultAction::Get => panic!("missing default change"),
                }
                let chosen_in = default.as_ref().map(|default| default.chosen_in);
                let defined_in = default.as_ref().and_then(|default| default.defined_in);
                (
                    default.map(|default| default.name.as_str().to_owned()),
                    chosen_in,
                    defined_in,
                )
            };
            assert_eq!(gat_engine::test_support::config_loads() - before, 1);
            assert_eq!(actual.as_deref(), expected);
            assert_eq!(chosen_in, chosen);
            assert_eq!(defined_in, expected.map(|_| ConfigScope::Project));
            let saved = repo.load_config_scoped(scope).unwrap();
            let saved_name = if selection {
                saved
                    .selections
                    .default
                    .map(|name| name.as_str().to_owned())
            } else {
                saved.remotes.default.map(|name| name.as_str().to_owned())
            };
            assert_eq!(saved_name.as_deref(), name);
        }
    }
}
