//! `get_env` reads the real process environment once and caches a successful parse.
//!
//! The cache is process-wide, so everything lives in one test: a second test in this binary
//! would race on the same environment variables and on the same cache. All values are synthetic
//! and the variables are restored when the test ends, even on failure.

use ailu_config::{get_env, ConfigIssueKind, LogLevel, NodeEnv};

const KEYS: [&str; 11] = [
    "NODE_ENV",
    "PORT",
    "DATABASE_URL",
    "REDIS_URL",
    "JWT_SECRET",
    "JWT_EXPIRY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "MISTRAL_API_KEY",
    "OTEL_ENDPOINT",
    "LOG_LEVEL",
];

/// Clears every key the config reads, and puts the original values back on drop.
struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl EnvGuard {
    fn clear() -> Self {
        let saved = KEYS.iter().map(|k| (*k, std::env::var_os(k))).collect();
        for key in KEYS {
            std::env::remove_var(key);
        }
        EnvGuard(saved)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.0 {
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[test]
fn a_failed_parse_is_not_cached_and_a_successful_one_is() {
    let _guard = EnvGuard::clear();

    // 1. Nothing set: the four required keys are reported, and nothing is cached.
    let err = get_env().expect_err("empty environment must be rejected");
    let missing: Vec<_> = err
        .issues()
        .iter()
        .map(|i| (i.key.as_str(), i.kind))
        .collect();
    assert_eq!(
        missing,
        [
            ("NODE_ENV", ConfigIssueKind::MissingRequired),
            ("DATABASE_URL", ConfigIssueKind::MissingRequired),
            ("REDIS_URL", ConfigIssueKind::MissingRequired),
            ("JWT_SECRET", ConfigIssueKind::MissingRequired),
        ]
    );

    // 2. Fixing the environment makes the next call succeed, from the real process variables.
    std::env::set_var("NODE_ENV", "staging");
    std::env::set_var("PORT", "4100");
    std::env::set_var("DATABASE_URL", "postgres://db.test/ailu");
    std::env::set_var("REDIS_URL", "redis://cache.test");
    std::env::set_var("JWT_SECRET", "test-jwt-secret");
    std::env::set_var("LOG_LEVEL", "warn");
    let first = get_env().expect("fixed environment must parse");
    assert_eq!(first.node_env, NodeEnv::Staging);
    assert_eq!(first.port, 4100);
    assert_eq!(first.database_url, "postgres://db.test/ailu");
    assert_eq!(first.log_level, LogLevel::Warn);

    // 3. The success is cached: later changes, even invalid ones, are not seen.
    std::env::set_var("PORT", "4200");
    std::env::set_var("NODE_ENV", "production");
    let second = get_env().expect("cached environment must be returned");
    assert_eq!(second, first);
    std::env::remove_var("JWT_SECRET");
    assert_eq!(get_env().expect("still cached"), first);
}
