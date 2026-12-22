//! Public-API contract of `ailu-config`: environment parsing, typed issues and feature flags.
//!
//! Every value is synthetic. `parse_env` takes an injected map, so no test touches the process
//! environment.

use std::collections::HashMap;

use ailu_config::{
    get_all_flags, is_enabled, parse_env, ConfigError, ConfigIssue, ConfigIssueKind, Env,
    FeatureFlag, LogLevel, NodeEnv, FEATURE_FLAGS,
};

fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

/// The smallest valid source: every required key, nothing else.
fn base() -> Vec<(&'static str, &'static str)> {
    vec![
        ("NODE_ENV", "local"),
        ("DATABASE_URL", "postgres://db.test/ailu"),
        ("JWT_SECRET", "test-jwt-secret"),
    ]
}

/// `base()` with one key added or replaced.
fn with(key: &'static str, value: &'static str) -> HashMap<String, String> {
    let mut pairs: Vec<_> = base().into_iter().filter(|(k, _)| *k != key).collect();
    pairs.push((key, value));
    map(&pairs)
}

fn parse_err(source: &HashMap<String, String>) -> Vec<(String, ConfigIssueKind)> {
    parse_env(source)
        .expect_err("source must be rejected")
        .issues()
        .iter()
        .map(|i| (i.key.clone(), i.kind))
        .collect()
}

fn parse_ok(source: &HashMap<String, String>) -> Env {
    parse_env(source).expect("source must be accepted")
}

// ---- values -------------------------------------------------------------------------------

#[test]
fn every_field_is_read_from_its_own_key() {
    let env = parse_ok(&map(&[
        ("NODE_ENV", "production"),
        ("PORT", "8081"),
        ("DATABASE_URL", "postgres://db.test/one"),
        ("REDIS_URL", "redis://cache.test/two"),
        ("JWT_SECRET", "test-jwt-secret"),
        ("JWT_EXPIRY", "15m"),
        ("OPENAI_API_KEY", "test-openai"),
        ("ANTHROPIC_API_KEY", "test-anthropic"),
        ("MISTRAL_API_KEY", "test-mistral"),
        ("OTEL_ENDPOINT", "http://otel.test:4318"),
        ("LOG_LEVEL", "error"),
    ]));

    assert_eq!(env.node_env, NodeEnv::Production);
    assert_eq!(env.port, 8081);
    assert_eq!(env.database_url, "postgres://db.test/one");
    assert_eq!(env.redis_url, "redis://cache.test/two");
    assert_eq!(env.jwt_secret, "test-jwt-secret");
    assert_eq!(env.jwt_expiry, "15m");
    assert_eq!(env.openai_api_key.as_deref(), Some("test-openai"));
    assert_eq!(env.anthropic_api_key.as_deref(), Some("test-anthropic"));
    assert_eq!(env.mistral_api_key.as_deref(), Some("test-mistral"));
    assert_eq!(env.otel_endpoint.as_deref(), Some("http://otel.test:4318"));
    assert_eq!(env.log_level, LogLevel::Error);
}

#[test]
fn each_node_env_value_maps_to_its_variant() {
    for (raw, expected) in [
        ("local", NodeEnv::Local),
        ("staging", NodeEnv::Staging),
        ("production", NodeEnv::Production),
    ] {
        assert_eq!(parse_ok(&with("NODE_ENV", raw)).node_env, expected, "{raw}");
    }
}

#[test]
fn each_log_level_value_maps_to_its_variant() {
    for (raw, expected) in [
        ("debug", LogLevel::Debug),
        ("info", LogLevel::Info),
        ("warn", LogLevel::Warn),
        ("error", LogLevel::Error),
    ] {
        assert_eq!(
            parse_ok(&with("LOG_LEVEL", raw)).log_level,
            expected,
            "{raw}"
        );
    }
}

#[test]
fn enum_values_are_case_sensitive() {
    assert_eq!(
        parse_err(&with("NODE_ENV", "Local")),
        [("NODE_ENV".to_owned(), ConfigIssueKind::InvalidEnum)]
    );
    assert_eq!(
        parse_err(&with("LOG_LEVEL", "INFO")),
        [("LOG_LEVEL".to_owned(), ConfigIssueKind::InvalidEnum)]
    );
}

#[test]
fn an_invalid_log_level_is_rejected_with_the_allowed_values() {
    let err = parse_env(&with("LOG_LEVEL", "loud")).expect_err("invalid LOG_LEVEL");
    assert_eq!(
        err.issues(),
        [ConfigIssue::invalid_enum(
            "LOG_LEVEL",
            "loud",
            &["debug", "info", "warn", "error"]
        )]
    );
}

#[test]
fn an_invalid_node_env_names_the_value_and_the_allowed_values() {
    let err = parse_env(&with("NODE_ENV", "dev")).expect_err("invalid NODE_ENV");
    assert_eq!(
        err.issues()[0].message,
        "Invalid value `dev` for `NODE_ENV`; expected one of: local, staging, production."
    );
}

#[test]
fn port_accepts_the_whole_valid_range_and_trims_whitespace() {
    for (raw, expected) in [
        ("1", 1),
        ("65535", 65535),
        (" 8080 ", 8080),
        ("+4000", 4000),
    ] {
        assert_eq!(parse_ok(&with("PORT", raw)).port, expected, "PORT={raw:?}");
    }
}

#[test]
fn port_rejects_values_outside_the_tcp_range() {
    for raw in ["65536", "99999", "4294967296", "-1", "0", "", "3000.5"] {
        assert_eq!(
            parse_err(&with("PORT", raw)),
            [("PORT".to_owned(), ConfigIssueKind::InvalidNumber)],
            "PORT={raw:?}"
        );
    }
}

#[test]
fn defaults_apply_only_to_absent_keys() {
    let env = parse_ok(&map(&base()));
    assert_eq!(env.port, 3000);
    assert_eq!(env.jwt_expiry, "1h");
    assert_eq!(env.log_level, LogLevel::Info);

    // A present key is never replaced by its default.
    let env = parse_ok(&with("JWT_EXPIRY", "7d"));
    assert_eq!(env.jwt_expiry, "7d");
}

// ---- required and optional keys -----------------------------------------------------------

#[test]
fn an_empty_required_value_is_an_empty_string_issue_not_a_missing_one() {
    for key in ["DATABASE_URL", "JWT_SECRET", "JWT_EXPIRY"] {
        assert_eq!(
            parse_err(&with(key, "")),
            [(key.to_owned(), ConfigIssueKind::EmptyString)],
            "{key}"
        );
    }
}

#[test]
fn each_required_key_missing_is_reported_under_its_own_name() {
    for key in ["NODE_ENV", "DATABASE_URL", "JWT_SECRET"] {
        let pairs: Vec<_> = base().into_iter().filter(|(k, _)| *k != key).collect();
        assert_eq!(
            parse_err(&map(&pairs)),
            [(key.to_owned(), ConfigIssueKind::MissingRequired)],
            "{key}"
        );
    }
}

#[test]
fn an_empty_optional_value_is_rejected_for_every_optional_key() {
    for key in [
        "REDIS_URL",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "MISTRAL_API_KEY",
        "OTEL_ENDPOINT",
    ] {
        assert_eq!(
            parse_err(&with(key, "")),
            [(key.to_owned(), ConfigIssueKind::EmptyString)],
            "{key}"
        );
    }
}

#[test]
fn redis_url_preserves_non_empty_values_without_url_validation() {
    for raw in ["cache.test:6379", "   "] {
        assert_eq!(parse_ok(&with("REDIS_URL", raw)).redis_url, raw);
    }
}

#[test]
fn each_optional_key_sets_only_its_own_field() {
    let env = parse_ok(&with("MISTRAL_API_KEY", "test-mistral"));
    assert_eq!(env.mistral_api_key.as_deref(), Some("test-mistral"));
    assert_eq!(env.openai_api_key, None);
    assert_eq!(env.anthropic_api_key, None);
    assert_eq!(env.otel_endpoint, None);

    let env = parse_ok(&with("OTEL_ENDPOINT", "http://otel.test"));
    assert_eq!(env.otel_endpoint.as_deref(), Some("http://otel.test"));
    assert_eq!(env.mistral_api_key, None);
}

#[test]
fn issues_are_listed_in_schema_order() {
    let err = parse_env(&map(&[
        ("NODE_ENV", "dev"),
        ("PORT", "abc"),
        ("DATABASE_URL", ""),
        ("REDIS_URL", ""),
        ("JWT_SECRET", ""),
        ("JWT_EXPIRY", ""),
        ("OPENAI_API_KEY", ""),
        ("ANTHROPIC_API_KEY", ""),
        ("MISTRAL_API_KEY", ""),
        ("OTEL_ENDPOINT", ""),
        ("LOG_LEVEL", "loud"),
    ]))
    .expect_err("every key is invalid");

    let seen: Vec<_> = err
        .issues()
        .iter()
        .map(|i| (i.key.as_str(), i.kind))
        .collect();
    assert_eq!(
        seen,
        [
            ("NODE_ENV", ConfigIssueKind::InvalidEnum),
            ("PORT", ConfigIssueKind::InvalidNumber),
            ("DATABASE_URL", ConfigIssueKind::EmptyString),
            ("REDIS_URL", ConfigIssueKind::EmptyString),
            ("JWT_SECRET", ConfigIssueKind::EmptyString),
            ("JWT_EXPIRY", ConfigIssueKind::EmptyString),
            ("OPENAI_API_KEY", ConfigIssueKind::EmptyString),
            ("ANTHROPIC_API_KEY", ConfigIssueKind::EmptyString),
            ("MISTRAL_API_KEY", ConfigIssueKind::EmptyString),
            ("OTEL_ENDPOINT", ConfigIssueKind::EmptyString),
            ("LOG_LEVEL", ConfigIssueKind::InvalidEnum),
        ]
    );
}

// ---- Debug redaction ----------------------------------------------------------------------

#[test]
fn debug_redacts_every_secret_and_url_but_keeps_plain_settings() {
    let env = parse_ok(&map(&[
        ("NODE_ENV", "local"),
        ("DATABASE_URL", "postgres://app:db-pass@db.test/ailu"),
        ("REDIS_URL", "redis://:redis-pass@cache.test"),
        ("JWT_SECRET", "jwt-pass"),
        ("JWT_EXPIRY", "45m"),
        ("OPENAI_API_KEY", "openai-pass"),
        ("ANTHROPIC_API_KEY", "anthropic-pass"),
        ("MISTRAL_API_KEY", "mistral-pass"),
        ("OTEL_ENDPOINT", "http://otel.test:4318"),
    ]));
    let rendered = format!("{env:?}");

    for secret in [
        "db-pass",
        "redis-pass",
        "jwt-pass",
        "openai-pass",
        "anthropic-pass",
        "mistral-pass",
    ] {
        assert!(!rendered.contains(secret), "{secret} leaked: {rendered}");
    }
    // Plain settings stay readable, so a log line is still useful.
    assert!(rendered.contains("jwt_expiry: \"45m\""), "{rendered}");
    assert!(
        rendered.contains("otel_endpoint: Some(\"http://otel.test:4318\")"),
        "{rendered}"
    );
    assert!(
        rendered.contains("openai_api_key: Some(\"<redacted>\")"),
        "{rendered}"
    );
}

#[test]
fn debug_shows_absent_optional_keys_as_none() {
    let rendered = format!("{:?}", parse_ok(&map(&base())));
    for field in [
        "redis_url",
        "openai_api_key",
        "anthropic_api_key",
        "mistral_api_key",
        "otel_endpoint",
    ] {
        assert!(
            rendered.contains(&format!("{field}: None")),
            "{field}: {rendered}"
        );
    }
}

// ---- typed errors -------------------------------------------------------------------------

#[test]
fn issue_constructors_carry_key_kind_and_message() {
    assert_eq!(
        ConfigIssue::missing("JWT_SECRET"),
        ConfigIssue {
            key: "JWT_SECRET".to_owned(),
            kind: ConfigIssueKind::MissingRequired,
            message: "Required environment variable `JWT_SECRET` is missing.".to_owned(),
        }
    );
    assert_eq!(
        ConfigIssue::invalid_enum("LOG_LEVEL", "loud", &["debug", "info"]),
        ConfigIssue {
            key: "LOG_LEVEL".to_owned(),
            kind: ConfigIssueKind::InvalidEnum,
            message: "Invalid value `loud` for `LOG_LEVEL`; expected one of: debug, info."
                .to_owned(),
        }
    );
    assert_eq!(
        ConfigIssue::invalid_number("PORT", "abc"),
        ConfigIssue {
            key: "PORT".to_owned(),
            kind: ConfigIssueKind::InvalidNumber,
            message: "Invalid value `abc` for `PORT`; expected a positive integer.".to_owned(),
        }
    );
    assert_eq!(
        ConfigIssue::empty_string("REDIS_URL"),
        ConfigIssue {
            key: "REDIS_URL".to_owned(),
            kind: ConfigIssueKind::EmptyString,
            message: "Environment variable `REDIS_URL` must not be empty.".to_owned(),
        }
    );
}

#[test]
fn a_validation_error_displays_a_fixed_message_and_exposes_its_issues() {
    let issues = vec![
        ConfigIssue::missing("NODE_ENV"),
        ConfigIssue::empty_string("PORT"),
    ];
    let err = ConfigError::validation(issues.clone());

    assert_eq!(err.to_string(), "Invalid environment configuration.");
    assert_eq!(err.issues(), issues.as_slice());
    assert_eq!(err, ConfigError::Validation { issues });
}

// ---- feature flags ------------------------------------------------------------------------

#[test]
fn feature_flags_are_listed_in_declaration_order_with_their_wire_names() {
    let names: Vec<_> = FEATURE_FLAGS.iter().map(|f| f.name()).collect();
    assert_eq!(
        names,
        ["streaming", "subgraphs", "multi-agent", "eval", "fleet"]
    );

    let keys: Vec<_> = FEATURE_FLAGS.iter().map(|f| f.env_key()).collect();
    assert_eq!(
        keys,
        [
            "FEATURE_STREAMING",
            "FEATURE_SUBGRAPHS",
            "FEATURE_MULTI_AGENT",
            "FEATURE_EVAL",
            "FEATURE_FLEET",
        ]
    );
}

#[test]
fn only_the_exact_word_true_enables_a_flag() {
    for value in [
        "truex",
        "xtrue",
        "tru",
        "",
        "false",
        "1",
        "yes",
        "on",
        "true false",
    ] {
        assert!(
            !is_enabled(FeatureFlag::Eval, &map(&[("FEATURE_EVAL", value)])),
            "{value:?}"
        );
    }
    for value in ["true", "TRUE", " True\n", "\ttrue "] {
        assert!(
            is_enabled(FeatureFlag::Eval, &map(&[("FEATURE_EVAL", value)])),
            "{value:?}"
        );
    }
}

#[test]
fn a_flag_reads_only_its_own_key() {
    let source = map(&[("FEATURE_FLEET", "true"), ("STREAMING", "true")]);
    for flag in FEATURE_FLAGS {
        assert_eq!(
            is_enabled(flag, &source),
            flag == FeatureFlag::Fleet,
            "{}",
            flag.name()
        );
    }
}

#[test]
fn all_flags_default_to_disabled_on_an_empty_source() {
    let flags = get_all_flags(&HashMap::new());
    assert_eq!(flags.len(), FEATURE_FLAGS.len());
    assert!(flags.values().all(|enabled| !enabled), "{flags:?}");
}
