use std::time::Duration;

/// How long a new release has to say it is up before we roll back.
pub const READY_SECS: u64 = 20;

/// Test-only environment variable that overrides [`READY_SECS`] when built
/// with the `test-hooks` feature.
#[cfg(feature = "test-hooks")]
pub const TEST_READY_MS_ENV: &str = "SPRITE_TEST_READY_MS";

/// Readiness timeout for a newly swapped release.
///
/// Without `test-hooks`, `SPRITE_TEST_READY_MS` is not read at all.
pub fn ready_timeout() -> Duration {
    #[cfg(feature = "test-hooks")]
    if let Some(ms) = std::env::var(TEST_READY_MS_ENV)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&ms| ms >= 100)
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(READY_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "test-hooks"))]
    #[test]
    fn default_build_ignores_test_ready_ms() {
        // SAFETY: single-threaded unit test checking that default-feature builds ignore SPRITE_TEST_READY_MS.
        unsafe { std::env::set_var("SPRITE_TEST_READY_MS", "100") };
        let got = ready_timeout();
        unsafe { std::env::remove_var("SPRITE_TEST_READY_MS") };
        assert_eq!(got, Duration::from_secs(READY_SECS));
    }

    #[cfg(feature = "test-hooks")]
    #[test]
    fn test_hooks_build_honours_test_ready_ms() {
        // SAFETY: single-threaded unit test checking that test-hooks builds honour SPRITE_TEST_READY_MS.
        unsafe { std::env::set_var("SPRITE_TEST_READY_MS", "250") };
        let got = ready_timeout();
        unsafe { std::env::remove_var("SPRITE_TEST_READY_MS") };
        assert_eq!(got, Duration::from_millis(250));
    }
}
