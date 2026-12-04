//! Shared CLI flag definitions across the binary entrypoint and CLI subcommand.

/// Flags consumed by the top-level binary that expect a following value.
pub const GLOBAL_VALUE_FLAGS: &[&str] = &[
    "--host",
    "--ui",
    "--tui-listen",
    "--tui-attach",
    "--api-key",
    "--config",
];

/// Bare flags consumed by the top-level binary without a trailing value.
pub const GLOBAL_BARE_FLAGS: &[&str] = &["--tui", "--headless"];

/// CLI downloader flags that expect a following numeric value.
pub const CLI_VALUE_FLAGS: &[&str] = &["-j", "--chunks", "-p", "--parallel"];

/// Bare CLI downloader flags without a trailing value.
pub const CLI_BARE_FLAGS: &[&str] = &["-f", "--force", "-r", "--resume"];

/// Returns `true` if `flag` consumes the next argv token as its value.
#[must_use]
pub fn takes_value(flag: &str) -> bool {
    GLOBAL_VALUE_FLAGS.contains(&flag) || CLI_VALUE_FLAGS.contains(&flag)
}
