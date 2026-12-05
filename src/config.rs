//! Configuration types for download operations.

use std::fmt;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize, de};
use thiserror::Error;

use crate::download::SpeedScheduleRule;

const fn default_mega_chunks_per_request() -> NonZeroUsize {
    NonZeroUsize::new(2).expect("two is non-zero")
}

const fn default_chunks_per_file() -> NonZeroUsize {
    NonZeroUsize::new(2).expect("two is non-zero")
}

const fn default_concurrent_files() -> NonZeroUsize {
    NonZeroUsize::new(4).expect("four is non-zero")
}

/// Random per-config key used to encrypt persisted MEGA credentials and sessions.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CredentialKey([u8; 16]);

impl CredentialKey {
    /// Creates a fresh random credential key.
    #[must_use]
    pub fn generate() -> Self {
        use aes_gcm::aead::rand_core::RngCore as _;

        let mut bytes = [0_u8; 16];
        aes_gcm::aead::OsRng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    /// Decodes a persisted credential key.
    #[must_use]
    pub fn decode(encoded: &str) -> Option<Self> {
        let bytes: [u8; 16] = BASE64.decode(encoded).ok()?.try_into().ok()?;
        Some(Self(bytes))
    }

    /// Encodes this key for the existing config sidecar format.
    #[must_use]
    pub fn encode(self) -> String {
        BASE64.encode(self.0)
    }

    /// Returns the key bytes for authenticated encryption.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl std::fmt::Debug for CredentialKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CredentialKey([REDACTED])")
    }
}

/// Validated non-empty filesystem path string used for configured download roots.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct NonEmptyPath(String);

impl NonEmptyPath {
    /// Creates a validated non-empty path string.
    ///
    /// # Errors
    ///
    /// Returns [`DownloadConfigError::EmptyPath`] when `path` is empty.
    pub fn new(path: impl Into<String>) -> Result<Self, DownloadConfigError> {
        let path = path.into();
        if path.is_empty() {
            return Err(DownloadConfigError::EmptyPath);
        }
        Ok(Self(path))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for NonEmptyPath {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for NonEmptyPath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl AsRef<Path> for NonEmptyPath {
    fn as_ref(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl AsRef<std::ffi::OsStr> for NonEmptyPath {
    fn as_ref(&self) -> &std::ffi::OsStr {
        std::ffi::OsStr::new(&self.0)
    }
}

impl fmt::Display for NonEmptyPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl TryFrom<String> for NonEmptyPath {
    type Error = DownloadConfigError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for NonEmptyPath {
    type Error = DownloadConfigError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl<'de> Deserialize<'de> for NonEmptyPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

/// How to handle an existing file at a resolved download destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplicatePolicy {
    /// Reuse or skip an already-complete matching file (default).
    #[default]
    Skip,
    /// Save the incoming download under a disambiguated name (`file (1).ext`).
    Rename,
    /// Overwrite any existing file at the destination path.
    Overwrite,
}

/// Configuration for download operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadConfig {
    /// Download directory path (used in service mode).
    #[serde(default)]
    pub path: Option<NonEmptyPath>,
    /// Number of parallel chunks per file download.
    #[serde(default = "default_chunks_per_file")]
    pub chunks_per_file: NonZeroUsize,
    /// Maximum adjacent MEGA chunks fetched per HTTP request.
    #[serde(default = "default_mega_chunks_per_request")]
    pub mega_chunks_per_request: NonZeroUsize,
    /// Number of concurrent file downloads.
    #[serde(default = "default_concurrent_files")]
    pub concurrent_files: NonZeroUsize,
    /// Whether to overwrite existing files (legacy alias for `duplicate_policy = "overwrite"`).
    #[serde(default)]
    pub force_overwrite: bool,
    /// Policy when a destination file already exists (`skip`, `rename`, or `overwrite`).
    #[serde(default)]
    pub duplicate_policy: DuplicatePolicy,
    /// Whether to clean up `.part` files on recoverable download errors.
    #[serde(default)]
    pub cleanup_on_error: bool,
    /// Minimum free bytes required on the download filesystem (`0` disables the guard).
    #[serde(default)]
    pub min_free_bytes: u64,
    /// Global download bandwidth ceiling in bytes/sec (`None` = unlimited).
    #[serde(default)]
    pub max_download_bytes_per_sec: Option<NonZeroU64>,
    /// Maximum concurrent transfers allowed per destination host (`None` = unlimited).
    #[serde(default)]
    pub max_connections_per_host: Option<NonZeroUsize>,
    /// Optional time-of-day speed schedule rules overriding `max_download_bytes_per_sec`.
    #[serde(default)]
    pub speed_schedule: Vec<SpeedScheduleRule>,
    /// Stage newly resolved links for review instead of auto-starting downloads.
    #[serde(default)]
    pub start_staged: bool,
}

/// Validation failures for the configured download output location.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DownloadConfigError {
    /// The configured download root is ambiguous.
    #[error("download path must not be empty")]
    EmptyPath,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            path: None,
            chunks_per_file: default_chunks_per_file(),
            mega_chunks_per_request: default_mega_chunks_per_request(),
            concurrent_files: default_concurrent_files(),
            force_overwrite: false,
            duplicate_policy: DuplicatePolicy::Skip,
            cleanup_on_error: false,
            min_free_bytes: 0,
            max_download_bytes_per_sec: None,
            max_connections_per_host: None,
            speed_schedule: Vec::new(),
            start_staged: false,
        }
    }
}

impl DownloadConfig {
    /// Returns the effective duplicate-file policy, honoring legacy `force_overwrite`.
    #[must_use]
    pub const fn effective_duplicate_policy(&self) -> DuplicatePolicy {
        if self.force_overwrite {
            DuplicatePolicy::Overwrite
        } else {
            self.duplicate_policy
        }
    }

    /// Returns whether existing destination files should be overwritten.
    #[must_use]
    pub const fn should_overwrite_existing(&self) -> bool {
        match self.effective_duplicate_policy() {
            DuplicatePolicy::Overwrite => true,
            DuplicatePolicy::Skip | DuplicatePolicy::Rename => false,
        }
    }
    /// Sets the number of chunks per file.
    #[must_use]
    pub const fn with_chunks_per_file(mut self, chunks: NonZeroUsize) -> Self {
        self.chunks_per_file = chunks;
        self
    }

    /// Sets the number of concurrent file downloads.
    #[must_use]
    pub const fn with_concurrent_files(mut self, concurrent: NonZeroUsize) -> Self {
        self.concurrent_files = concurrent;
        self
    }

    /// Sets whether to force overwrite existing files.
    #[must_use]
    pub const fn with_force_overwrite(mut self, force: bool) -> Self {
        self.force_overwrite = force;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_credential_material() {
        let credentials = ServiceCredentials::plaintext(
            "private-email",
            "private-password",
            "private-mfa",
            Some(crate::core::SavedMegaSession {
                email: "private-session-email".into(),
                session: "private-session".into(),
            }),
        );
        let credential_debug = format!("{credentials:?}");
        for secret in [
            "private-email",
            "private-password",
            "private-mfa",
            "private-session-email",
            "private-session",
        ] {
            assert!(!credential_debug.contains(secret));
        }
        assert!(credential_debug.contains("[REDACTED]"));

        let config = ServiceConfig {
            credential_key: Some(CredentialKey::generate()),
            credentials,
            api: ApiConfig::default(),
            download: DownloadConfig::default(),
            ..ServiceConfig::default()
        };
        let config_debug = format!("{config:?}");
        assert!(!config_debug.contains("private-key"));
        assert!(!config_debug.contains("private-password"));

        let key = CredentialKey::generate();
        let mut archives = ArchiveConfig {
            passwords: vec!["archive-secret-1".into(), "archive-secret-2".into()],
            ..ArchiveConfig::default()
        };
        let archive_debug = format!("{archives:?}");
        assert!(!archive_debug.contains("archive-secret-1"));
        assert!(archive_debug.contains("[REDACTED; 2]"));
        assert!(archives.encrypt_passwords_in_place_with_key(&key));
        assert!(archives.passwords_encrypted);
        assert!(!archives.passwords[0].contains("archive-secret-1"));
        assert_eq!(
            archives.decrypt_passwords_with_key(Some(&key)),
            vec![
                "archive-secret-1".to_string(),
                "archive-secret-2".to_string()
            ]
        );
    }
    use proptest::{option, prelude::*, string::string_regex};

    fn optional_path() -> impl Strategy<Value = Option<NonEmptyPath>> {
        option::of(
            string_regex("[A-Za-z0-9_./-]{1,32}")
                .expect("valid path regex")
                .prop_map(|s| NonEmptyPath::new(s).expect("non-empty regex output")),
        )
    }

    fn download_config_strategy() -> impl Strategy<Value = DownloadConfig> {
        (
            optional_path(),
            1..=u16::MAX,
            1..=u16::MAX,
            1..=u16::MAX,
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(
                |(
                    path,
                    chunks_per_file,
                    mega_chunks_per_request,
                    concurrent_files,
                    force_overwrite,
                    cleanup_on_error,
                )| DownloadConfig {
                    path,
                    chunks_per_file: NonZeroUsize::new(usize::from(chunks_per_file)).unwrap(),
                    mega_chunks_per_request: NonZeroUsize::new(usize::from(
                        mega_chunks_per_request,
                    ))
                    .unwrap(),
                    concurrent_files: NonZeroUsize::new(usize::from(concurrent_files)).unwrap(),
                    force_overwrite,
                    cleanup_on_error,
                    ..DownloadConfig::default()
                },
            )
    }

    #[test]
    fn default_config() {
        let config = DownloadConfig::default();
        assert_eq!(config.chunks_per_file.get(), 2);
        assert_eq!(config.mega_chunks_per_request.get(), 2);
        assert_eq!(config.concurrent_files.get(), 4);
        assert!(!config.force_overwrite);
        assert!(!config.cleanup_on_error);
    }

    #[test]
    fn deserialization_rejects_zero_chunk_and_concurrency_limits() {
        for field in [
            "chunks_per_file",
            "mega_chunks_per_request",
            "concurrent_files",
        ] {
            let toml = format!("{field} = 0\n");
            assert!(toml::from_str::<DownloadConfig>(&toml).is_err());
        }
    }

    #[test]
    fn validation_rejects_an_empty_download_root() {
        assert_eq!(NonEmptyPath::new(""), Err(DownloadConfigError::EmptyPath));
        assert!(toml::from_str::<DownloadConfig>("path = \"\"\n").is_err());
    }

    #[test]
    fn builder_pattern() {
        let config = DownloadConfig::default()
            .with_chunks_per_file(NonZeroUsize::new(8).unwrap())
            .with_concurrent_files(NonZeroUsize::new(2).unwrap())
            .with_force_overwrite(true);

        assert_eq!(config.chunks_per_file.get(), 8);
        assert_eq!(config.mega_chunks_per_request.get(), 2);
        assert_eq!(config.concurrent_files.get(), 2);
        assert!(config.force_overwrite);
        assert!(!config.cleanup_on_error);
    }

    #[test]
    fn config_serializes_to_toml() {
        let config = DownloadConfig::default();
        let toml_str = toml::to_string(&config).unwrap();
        let deserialized: DownloadConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(deserialized.chunks_per_file, config.chunks_per_file);
        assert_eq!(
            deserialized.mega_chunks_per_request,
            config.mega_chunks_per_request
        );
        assert_eq!(deserialized.concurrent_files, config.concurrent_files);
        assert_eq!(deserialized.force_overwrite, config.force_overwrite);
        assert_eq!(deserialized.cleanup_on_error, config.cleanup_on_error);
    }

    proptest! {
        #[test]
        fn builder_methods_set_exact_fields(
            path in optional_path(),
            chunks_per_file in 1..=u16::MAX,
            concurrent_files in 1..=u16::MAX,
            force_overwrite in any::<bool>(),
        ) {
            let config = DownloadConfig {
                path: path.clone(),
                ..DownloadConfig::default()
            }
            .with_chunks_per_file(NonZeroUsize::new(usize::from(chunks_per_file)).unwrap())
            .with_concurrent_files(NonZeroUsize::new(usize::from(concurrent_files)).unwrap())
            .with_force_overwrite(force_overwrite);

            prop_assert_eq!(config.path, path);
            prop_assert_eq!(config.chunks_per_file.get(), usize::from(chunks_per_file));
            prop_assert_eq!(config.concurrent_files.get(), usize::from(concurrent_files));
            prop_assert_eq!(config.force_overwrite, force_overwrite);
        }

        #[test]
        fn download_config_toml_round_trips(config in download_config_strategy()) {
            let toml_str = toml::to_string(&config).unwrap();
            let deserialized: DownloadConfig = toml::from_str(&toml_str).unwrap();
            prop_assert_eq!(deserialized, config);
        }
    }
}

// ============================================================================
// Service configuration (headless / systemd mode)
// ============================================================================

/// Default API host.
///
/// Binds to loopback only by default so the unauthenticated API is not
/// exposed on external interfaces. To expose externally, configure a
/// non-loopback address and place behind an auth-protecting proxy or VPN.
fn default_api_host() -> String {
    "127.0.0.1".to_string()
}

const fn default_api_port() -> u16 {
    9723
}

/// Login fields persisted inside [`StoredAuth`].
#[derive(Clone, PartialEq, Eq)]
pub struct LoginFields {
    pub email: String,
    pub password: String,
    pub mfa: String,
}

/// Login credential storage state inside [`ServiceCredentials`].
#[derive(Clone, PartialEq, Eq, Default)]
pub enum StoredAuth {
    #[default]
    Unconfigured,
    Plaintext(LoginFields),
    Encrypted(LoginFields),
}

/// Credentials section of the service config file.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct ServiceCredentials {
    pub auth: StoredAuth,
    pub saved_session: Option<crate::core::SavedMegaSession>,
}

#[derive(Deserialize)]
struct RawServiceCredentials {
    #[serde(default)]
    encrypted: bool,
    email: String,
    password: String,
    #[serde(default)]
    mfa: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    saved_session: Option<crate::core::SavedMegaSession>,
}

#[derive(Serialize)]
struct RawServiceCredentialsRef<'a> {
    encrypted: bool,
    email: &'a str,
    password: &'a str,
    mfa: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    saved_session: Option<&'a crate::core::SavedMegaSession>,
}

impl Serialize for ServiceCredentials {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        RawServiceCredentialsRef {
            encrypted: self.is_encrypted(),
            email: self.raw_email(),
            password: self.raw_password(),
            mfa: self.raw_mfa(),
            saved_session: self.saved_session(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ServiceCredentials {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawServiceCredentials::deserialize(deserializer)?;
        let auth = if raw.encrypted {
            if raw.email.is_empty() || raw.password.is_empty() {
                return Err(serde::de::Error::custom(
                    "encrypted service credentials must include email and password",
                ));
            }
            StoredAuth::Encrypted(LoginFields {
                email: raw.email,
                password: raw.password,
                mfa: raw.mfa,
            })
        } else if raw.email.is_empty() && raw.password.is_empty() && raw.mfa.is_empty() {
            StoredAuth::Unconfigured
        } else {
            StoredAuth::Plaintext(LoginFields {
                email: raw.email,
                password: raw.password,
                mfa: raw.mfa,
            })
        };
        Ok(Self {
            auth,
            saved_session: raw.saved_session,
        })
    }
}

impl fmt::Debug for ServiceCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let variant = match &self.auth {
            StoredAuth::Unconfigured if self.saved_session.is_none() => {
                return formatter.write_str("ServiceCredentials::Unconfigured");
            }
            StoredAuth::Unconfigured => "ServiceCredentials::Unconfigured",
            StoredAuth::Plaintext(_) => "ServiceCredentials::Plaintext",
            StoredAuth::Encrypted(_) => "ServiceCredentials::Encrypted",
        };
        formatter
            .debug_struct(variant)
            .field("email", &"[REDACTED]")
            .field("password", &"[REDACTED]")
            .field("mfa", &"[REDACTED]")
            .field(
                "saved_session",
                &self.saved_session.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl ServiceCredentials {
    /// Builds credentials in plaintext, collapsing empty login fields to [`StoredAuth::Unconfigured`].
    #[must_use]
    pub fn plaintext(
        email: impl Into<String>,
        password: impl Into<String>,
        mfa: impl Into<String>,
        saved_session: Option<crate::core::SavedMegaSession>,
    ) -> Self {
        let email = email.into();
        let password = password.into();
        let mfa = mfa.into();
        let auth = if email.is_empty() && password.is_empty() && mfa.is_empty() {
            StoredAuth::Unconfigured
        } else {
            StoredAuth::Plaintext(LoginFields {
                email,
                password,
                mfa,
            })
        };
        Self {
            auth,
            saved_session,
        }
    }

    /// Returns `true` when credentials are encrypted at rest.
    #[must_use]
    pub const fn is_encrypted(&self) -> bool {
        match &self.auth {
            StoredAuth::Encrypted(_) => true,
            StoredAuth::Unconfigured | StoredAuth::Plaintext(_) => false,
        }
    }

    const fn fields(&self) -> Option<&LoginFields> {
        match &self.auth {
            StoredAuth::Unconfigured => None,
            StoredAuth::Plaintext(fields) | StoredAuth::Encrypted(fields) => Some(fields),
        }
    }

    /// Returns the stored email field (plaintext or encrypted ciphertext).
    #[must_use]
    pub fn raw_email(&self) -> &str {
        self.fields().map_or("", |fields| fields.email.as_str())
    }

    /// Returns the stored password field (plaintext or encrypted ciphertext).
    #[must_use]
    pub fn raw_password(&self) -> &str {
        self.fields().map_or("", |fields| fields.password.as_str())
    }

    /// Returns the stored MFA field (plaintext or encrypted ciphertext).
    #[must_use]
    pub fn raw_mfa(&self) -> &str {
        self.fields().map_or("", |fields| fields.mfa.as_str())
    }

    /// Returns the cached MEGA session token if any.
    #[must_use]
    pub const fn saved_session(&self) -> Option<&crate::core::SavedMegaSession> {
        self.saved_session.as_ref()
    }

    /// Replaces the cached MEGA session token.
    pub fn set_saved_session(&mut self, next: Option<crate::core::SavedMegaSession>) {
        self.saved_session = next;
    }

    /// Returns `true` if both email and password are non-empty.
    #[must_use]
    pub const fn has_credentials(&self) -> bool {
        match self.fields() {
            Some(fields) => !fields.email.is_empty() && !fields.password.is_empty(),
            None => false,
        }
    }

    /// Decrypts credentials using the random key persisted with the service config.
    #[must_use]
    pub fn decrypt_if_needed_with_key(
        &self,
        key: &CredentialKey,
    ) -> Option<(String, String, String)> {
        match &self.auth {
            StoredAuth::Unconfigured => Some((String::new(), String::new(), String::new())),
            StoredAuth::Plaintext(fields) => Some((
                fields.email.clone(),
                fields.password.clone(),
                fields.mfa.clone(),
            )),
            StoredAuth::Encrypted(fields) => {
                let email = key.decrypt(&fields.email)?;
                let password = key.decrypt(&fields.password)?;
                let mfa = if fields.mfa.is_empty() {
                    String::new()
                } else {
                    key.decrypt(&fields.mfa)?
                };
                Some((email, password, mfa))
            }
        }
    }

    /// Encrypts plaintext credentials with the service config's random key.
    pub fn encrypt_in_place_with_key(&mut self, key: &CredentialKey) {
        if let StoredAuth::Plaintext(fields) = &self.auth
            && !fields.email.is_empty()
            && !fields.password.is_empty()
        {
            let encrypted_mfa = if fields.mfa.is_empty() {
                String::new()
            } else {
                key.encrypt(&fields.mfa)
            };
            self.auth = StoredAuth::Encrypted(LoginFields {
                email: key.encrypt(&fields.email),
                password: key.encrypt(&fields.password),
                mfa: encrypted_mfa,
            });
        }
    }
}

/// API server bind configuration.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ApiKey(String);

impl ApiKey {
    /// Constructs an API key, rejecting values that cannot authenticate a request.
    ///
    /// # Errors
    ///
    /// Returns [`ApiKeyError`] when the supplied value is empty, has leading
    /// or trailing whitespace, or contains non-printable / non-ASCII bytes.
    pub fn new(value: impl Into<String>) -> Result<Self, ApiKeyError> {
        let value = value.into();
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(ApiKeyError::Empty);
        }
        if value != trimmed {
            return Err(ApiKeyError::OuterWhitespace);
        }
        if !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
            return Err(ApiKeyError::InvalidCharacters);
        }
        Ok(Self(value))
    }

    /// Exposes the key at a protocol boundary that must send it to a peer.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("ApiKey")
            .field(&"<redacted>")
            .finish()
    }
}

impl<'de> Deserialize<'de> for ApiKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        Self::new(String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

impl TryFrom<String> for ApiKey {
    type Error = ApiKeyError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl TryFrom<&str> for ApiKey {
    type Error = ApiKeyError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ApiKeyError {
    #[error("API key must not be empty")]
    Empty,
    #[error("API key must not have leading or trailing whitespace")]
    OuterWhitespace,
    #[error("API key must contain only printable ASCII characters")]
    InvalidCharacters,
}

fn deserialize_optional_api_key<'de, D>(deserializer: D) -> Result<Option<ApiKey>, D::Error>
where
    D: de::Deserializer<'de>,
{
    match Option::<String>::deserialize(deserializer)? {
        None => Ok(None),
        Some(value) if value.trim().is_empty() => Ok(None),
        Some(value) => ApiKey::new(value).map(Some).map_err(de::Error::custom),
    }
}

/// API server bind configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiConfig {
    #[serde(default = "default_api_host")]
    pub host: String,
    #[serde(default = "default_api_port")]
    pub port: u16,
    /// Optional API key for authenticating API and remote-TUI requests.
    #[serde(default, deserialize_with = "deserialize_optional_api_key")]
    pub api_key: Option<ApiKey>,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            host: default_api_host(),
            port: default_api_port(),
            api_key: None,
        }
    }
}

const fn default_watch_poll_interval_secs() -> u64 {
    2
}

/// Watch folder daemon configuration for auto-importing `.dlc` and `.urls`/`.txt` files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchConfig {
    /// Directory to watch for dropped `.dlc` or `.urls`/`.txt` files (`None` disables watching).
    #[serde(default)]
    pub dir: Option<NonEmptyPath>,
    /// Polling interval in seconds (also provides two-tick write-stability debouncing).
    #[serde(default = "default_watch_poll_interval_secs")]
    pub poll_interval_secs: u64,
    /// Stage imported links in the Link Grabber instead of starting downloads immediately.
    #[serde(default)]
    pub start_staged: bool,
    /// Delete successfully ingested files instead of moving them to `processed/`.
    #[serde(default)]
    pub delete_processed: bool,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            dir: None,
            poll_interval_secs: default_watch_poll_interval_secs(),
            start_staged: false,
            delete_processed: false,
        }
    }
}

const fn default_hook_timeout_secs() -> u64 {
    60
}

const fn default_hook_max_concurrent() -> NonZeroUsize {
    NonZeroUsize::new(2).expect("two is non-zero")
}

const fn default_webhook_timeout_secs() -> u64 {
    10
}

/// Safe argv-array executable specification for post-download hooks (never passed through a shell).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookCommand {
    /// Executable path or binary name resolved via `PATH`.
    pub program: NonEmptyPath,
    /// Explicit positional arguments passed directly to `execve` without shell expansion.
    #[serde(default)]
    pub args: Vec<String>,
}

/// Post-download hook configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HooksConfig {
    /// Command invoked once when a package transitions to `Complete`.
    #[serde(default)]
    pub on_package_complete: Option<HookCommand>,
    /// Command invoked once when a package transitions to `Failed`.
    #[serde(default)]
    pub on_package_failed: Option<HookCommand>,
    /// Maximum runtime in seconds before a hook process is killed.
    #[serde(default = "default_hook_timeout_secs")]
    pub timeout_secs: u64,
    /// Maximum number of hook/webhook jobs allowed to run concurrently.
    #[serde(default = "default_hook_max_concurrent")]
    pub max_concurrent: NonZeroUsize,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            on_package_complete: None,
            on_package_failed: None,
            timeout_secs: default_hook_timeout_secs(),
            max_concurrent: default_hook_max_concurrent(),
        }
    }
}

/// Event types emitted to HTTP webhooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookEventKind {
    PackageComplete,
    PackageFailed,
}

/// HTTP webhook notification endpoint.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookConfig {
    /// Target HTTP/HTTPS URL receiving JSON event payloads.
    pub url: String,
    /// Event filter; empty means subscribe to all events.
    #[serde(default)]
    pub events: Vec<WebhookEventKind>,
    /// Optional `Authorization` header value (e.g. `"Bearer ..."`), redacted in Debug output.
    #[serde(default)]
    pub auth_header: Option<String>,
    /// Per-attempt HTTP request timeout in seconds.
    #[serde(default = "default_webhook_timeout_secs")]
    pub timeout_secs: u64,
}

impl WebhookConfig {
    /// Returns whether this webhook subscribes to `event`.
    #[must_use]
    pub fn subscribes_to(&self, event: WebhookEventKind) -> bool {
        self.events.is_empty() || self.events.contains(&event)
    }
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WebhookConfig")
            .field("url", &self.url)
            .field("events", &self.events)
            .field(
                "auth_header",
                &self.auth_header.as_ref().map(|_| "[REDACTED]"),
            )
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

/// Default cumulative extracted byte cap per archive (16 GiB).
pub const DEFAULT_ARCHIVE_MAX_EXTRACTED_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// Default compression-ratio cap per archive (100x).
pub const DEFAULT_ARCHIVE_MAX_COMPRESSION_RATIO: u32 = 100;

const fn default_extract_into_subfolder() -> bool {
    true
}

const fn default_archive_max_extracted_bytes() -> u64 {
    DEFAULT_ARCHIVE_MAX_EXTRACTED_BYTES
}

const fn default_archive_max_compression_ratio() -> u32 {
    DEFAULT_ARCHIVE_MAX_COMPRESSION_RATIO
}

/// Pure-Rust post-download archive extraction settings and password bank.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent archive extraction and password-storage flags serialized in TOML"
)]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveConfig {
    /// Automatically extract recognized archives when a package completes.
    #[serde(default)]
    pub auto_extract: bool,
    /// Opt-in deletion of source archive volumes after extraction succeeds.
    #[serde(default)]
    pub delete_after_extract: bool,
    /// Extract each archive into a sibling subfolder named after its stem.
    #[serde(default = "default_extract_into_subfolder")]
    pub extract_into_subfolder: bool,
    /// Cumulative byte limit per archive extraction (`0` disables the limit).
    #[serde(default = "default_archive_max_extracted_bytes")]
    pub max_extracted_bytes: u64,
    /// Compression-ratio zip-bomb guard (`0` disables the limit).
    #[serde(default = "default_archive_max_compression_ratio")]
    pub max_compression_ratio: u32,
    /// Whether `passwords` are encrypted at rest with the config `CredentialKey`.
    #[serde(default)]
    pub passwords_encrypted: bool,
    /// Candidate passwords tried in order when decrypting encrypted archives.
    #[serde(default)]
    pub passwords: Vec<String>,
}

impl Default for ArchiveConfig {
    fn default() -> Self {
        Self {
            auto_extract: false,
            delete_after_extract: false,
            extract_into_subfolder: default_extract_into_subfolder(),
            max_extracted_bytes: default_archive_max_extracted_bytes(),
            max_compression_ratio: default_archive_max_compression_ratio(),
            passwords_encrypted: false,
            passwords: Vec::new(),
        }
    }
}

impl ArchiveConfig {
    /// Encrypts any plaintext archive passwords in place using `key`.
    ///
    /// Returns `true` when the config was modified and should be re-saved.
    pub fn encrypt_passwords_in_place_with_key(&mut self, key: &CredentialKey) -> bool {
        if self.passwords_encrypted || self.passwords.is_empty() {
            return false;
        }
        self.passwords = self
            .passwords
            .iter()
            .filter(|pw| !pw.is_empty())
            .map(|pw| key.encrypt(pw))
            .collect();
        self.passwords_encrypted = true;
        true
    }

    /// Returns plaintext candidate archive passwords using `key` when encrypted.
    #[must_use]
    pub fn decrypt_passwords_with_key(&self, key: Option<&CredentialKey>) -> Vec<String> {
        if !self.passwords_encrypted {
            return self
                .passwords
                .iter()
                .filter(|pw| !pw.is_empty())
                .cloned()
                .collect();
        }
        let Some(key) = key else {
            log::warn!("Encrypted archive passwords configured without a credential key");
            return Vec::new();
        };
        let mut out = Vec::with_capacity(self.passwords.len());
        for raw in &self.passwords {
            if raw.is_empty() {
                continue;
            }
            if let Some(plain) = key.decrypt(raw) {
                out.push(plain);
            } else {
                log::warn!("Failed to decrypt an archive password entry from config");
            }
        }
        out
    }
}

impl fmt::Debug for ArchiveConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ArchiveConfig")
            .field("auto_extract", &self.auto_extract)
            .field("delete_after_extract", &self.delete_after_extract)
            .field("extract_into_subfolder", &self.extract_into_subfolder)
            .field("max_extracted_bytes", &self.max_extracted_bytes)
            .field("max_compression_ratio", &self.max_compression_ratio)
            .field("passwords_encrypted", &self.passwords_encrypted)
            .field(
                "passwords",
                &format!("[REDACTED; {}]", self.passwords.len()),
            )
            .finish()
    }
}

/// Notification channels configured for the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NotificationsConfig {
    #[serde(default)]
    pub webhooks: Vec<WebhookConfig>,
}

/// Top-level service configuration loaded from a TOML file.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct ServiceConfig {
    pub credentials: ServiceCredentials,
    /// Random per-config key used for service credentials.
    #[serde(skip)]
    pub credential_key: Option<CredentialKey>,
    #[serde(default)]
    pub api: ApiConfig,
    #[serde(default)]
    pub download: DownloadConfig,
    #[serde(default)]
    pub watch: WatchConfig,
    #[serde(default)]
    pub hooks: HooksConfig,
    #[serde(default)]
    pub notifications: NotificationsConfig,
    #[serde(default)]
    pub archives: ArchiveConfig,
}

impl fmt::Debug for ServiceConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ServiceConfig")
            .field("credentials", &self.credentials)
            .field(
                "credential_key",
                &self.credential_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("api", &self.api)
            .field("download", &self.download)
            .field("watch", &self.watch)
            .field("hooks", &self.hooks)
            .field("notifications", &self.notifications)
            .field("archives", &self.archives)
            .finish()
    }
}

impl ServiceConfig {
    /// Loads a `ServiceConfig` from a TOML file at `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or parsed.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        let contents = std::fs::read_to_string(path)
            .map_err(|error| crate::fs::contextualize_io_error("read config file", path, error))?;
        let mut config: Self = toml::from_str(&contents)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let key_path = credential_key_path(path);
        if key_path.exists() {
            let key = std::fs::read_to_string(&key_path).map_err(|error| {
                crate::fs::contextualize_io_error("read credential key", &key_path, error)
            })?;
            let decoded_key = CredentialKey::decode(key.trim()).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid credential key in {}", key_path.display()),
                )
            })?;
            config.credential_key = Some(decoded_key);
        }
        if config.credentials.is_encrypted() && config.credential_key.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "encrypted credentials in {} require {}",
                    path.display(),
                    key_path.display()
                ),
            ));
        }
        Ok(config)
    }

    /// Loads from `path`, or creates a template config file if it doesn't exist.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read/written or parsed.
    pub fn load_or_create(path: &Path) -> std::io::Result<Self> {
        if path.exists() {
            return Self::load(path);
        }

        // Ensure parent directory exists
        let parent = crate::fs::parent_or_current_dir(path);
        std::fs::create_dir_all(parent).map_err(|error| {
            crate::fs::contextualize_io_error("create config directory", parent, error)
        })?;

        let template = Self {
            credentials: ServiceCredentials::default(),
            credential_key: Some(CredentialKey::generate()),
            api: ApiConfig::default(),
            download: DownloadConfig::default(),
            watch: WatchConfig::default(),
            hooks: HooksConfig::default(),
            notifications: NotificationsConfig::default(),
            archives: ArchiveConfig::default(),
        };
        template.save(path)?;
        Ok(template)
    }

    #[cfg(any(feature = "cli", feature = "tui", test))]
    pub(crate) fn load_or_create_credential_key(path: &Path) -> std::io::Result<CredentialKey> {
        let mut config = Self::load_or_create(path)?;
        let had_valid_key = config.credential_key.is_some();
        let key = config.ensure_credential_key();
        if !had_valid_key {
            config.save(path)?;
        }
        key.persist_for_sessions().map(|()| key)
    }

    #[cfg(any(feature = "cli", feature = "tui", test))]
    pub(crate) fn require_credential_key(&self) -> std::io::Result<CredentialKey> {
        self.credential_key.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "original config credential key is missing",
            )
        })
    }

    #[cfg(any(feature = "cli", feature = "tui", test))]
    pub(crate) fn load_resume_key(
        credentials: &crate::core::SavedCredentials,
        path: &Path,
    ) -> std::io::Result<CredentialKey> {
        credentials.resume_key(|| {
            let config = Self::load(path)?;
            config.require_credential_key()
        })
    }

    #[cfg(any(feature = "cli", feature = "tui", test))]
    pub(crate) fn ensure_credential_key(&mut self) -> CredentialKey {
        *self
            .credential_key
            .get_or_insert_with(CredentialKey::generate)
    }

    /// Saves the config back to disk with 0o600 permissions.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be written.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let toml_str = toml::to_string(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        let parent = crate::fs::parent_or_current_dir(path);
        let temporary_path = crate::fs::unique_sibling_temp_path(path, "tmp");
        let Some(key) = self.credential_key else {
            return crate::fs::write_file_atomic(
                path,
                &temporary_path,
                toml_str.as_bytes(),
                "config file",
                crate::fs::DurableTempFileMode::CreateNew,
            );
        };

        let mut temp_guard = crate::fs::TempFileGuard::new(&temporary_path);
        crate::fs::write_durable_temp_file(
            &temporary_path,
            toml_str.as_bytes(),
            "temporary config file",
            crate::fs::DurableTempFileMode::CreateNew,
        )?;
        save_config_with_credential_key(path, parent, &mut temp_guard, &temporary_path, key)
    }
}

fn save_config_with_credential_key(
    path: &Path,
    parent: &Path,
    temp_guard: &mut crate::fs::TempFileGuard<'_>,
    temporary_path: &Path,
    key: CredentialKey,
) -> std::io::Result<()> {
    let key_path = credential_key_path(path);
    let had_key = match std::fs::symlink_metadata(&key_path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("credential key path is not a file: {}", key_path.display()),
                ));
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(crate::fs::contextualize_io_error(
                "inspect credential key",
                &key_path,
                error,
            ));
        }
    };
    let key_temporary_path = crate::fs::unique_sibling_temp_path(&key_path, "tmp");
    let mut key_temp_guard = crate::fs::TempFileGuard::new(&key_temporary_path);
    let key_contents = format!("{}\n", key.encode());
    crate::fs::write_durable_temp_file(
        &key_temporary_path,
        key_contents.as_bytes(),
        "temporary credential key file",
        crate::fs::DurableTempFileMode::CreateNew,
    )?;

    let key_backup_path = crate::fs::unique_sibling_temp_path(&key_path, "bak");
    let _key_backup_guard = crate::fs::TempFileGuard::new(&key_backup_path);
    if had_key {
        std::fs::copy(&key_path, &key_backup_path).map_err(|error| {
            crate::fs::contextualize_io_error("backup credential key", &key_backup_path, error)
        })?;
    }
    std::fs::rename(&key_temporary_path, &key_path).map_err(|error| {
        crate::fs::contextualize_io_error("replace credential key", &key_path, error)
    })?;
    key_temp_guard.disarm();
    if let Err(error) = std::fs::rename(temporary_path, path) {
        let restore_result = if had_key {
            std::fs::remove_file(&key_path)
                .and_then(|()| std::fs::rename(&key_backup_path, &key_path))
        } else {
            std::fs::remove_file(&key_path)
        };
        return Err(match restore_result {
            Ok(()) => crate::fs::contextualize_io_error("replace config file", path, error),
            Err(restore_error) => std::io::Error::new(
                error.kind(),
                format!(
                    "replace config file {}: {error}; failed to restore credential key {}: {restore_error}",
                    path.display(),
                    key_path.display()
                ),
            ),
        });
    }
    temp_guard.disarm();
    crate::fs::sync_directory(parent)
}

/// Parses a socket address and ensures it targets a loopback interface.
///
/// # Errors
///
/// Returns a descriptive message when `value` is not a valid `IP:PORT` or is
/// not a loopback address.
pub fn parse_loopback_addr(value: &str) -> std::result::Result<std::net::SocketAddr, String> {
    let addr = value
        .parse::<std::net::SocketAddr>()
        .map_err(|error| format!("invalid socket address {value:?}: {error}"))?;
    if !addr.ip().is_loopback() {
        return Err(format!(
            "{value:?} is not loopback-only; use 127.0.0.1 or ::1"
        ));
    }
    Ok(addr)
}

#[cfg(any(feature = "cli", feature = "tui", test))]
pub(crate) fn prepare_download_root(root: Option<&Path>) -> std::io::Result<Option<PathBuf>> {
    let Some(root) = root else {
        return Ok(None);
    };
    let absolute = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()?.join(root)
    };
    std::fs::create_dir_all(&absolute)?;
    Ok(Some(absolute))
}

#[cfg(any(feature = "cli", feature = "tui", test))]
pub(crate) const CONFIG_FILE_NAME: &str = "config.toml";

#[cfg(any(feature = "cli", feature = "tui", test))]
pub(crate) fn state_config_path() -> PathBuf {
    crate::core::SessionSnapshot::app_state_dir().join(CONFIG_FILE_NAME)
}

fn credential_key_path(path: &Path) -> PathBuf {
    path.with_added_extension("key")
}

#[cfg(test)]
mod service_config_tests {
    use super::*;
    use proptest::{prelude::*, string::string_regex};

    #[test]
    fn api_key_rejects_empty_outer_whitespace_and_invalid_header_bytes() {
        assert_eq!(ApiKey::new(""), Err(ApiKeyError::Empty));
        assert_eq!(ApiKey::new("   "), Err(ApiKeyError::Empty));
        assert_eq!(ApiKey::new(" secret"), Err(ApiKeyError::OuterWhitespace));
        assert_eq!(ApiKey::new("secret\t"), Err(ApiKeyError::OuterWhitespace));
        assert_eq!(ApiKey::new("sec\nret"), Err(ApiKeyError::InvalidCharacters));
        assert_eq!(ApiKey::new("sec\0ret"), Err(ApiKeyError::InvalidCharacters));
        assert_eq!(
            ApiKey::new("sec\x7fret"),
            Err(ApiKeyError::InvalidCharacters)
        );
        assert_eq!(ApiKey::new("secrèt"), Err(ApiKeyError::InvalidCharacters));
        assert!(toml::from_str::<ApiKey>(r#""""#).is_err());

        let key = ApiKey::new("secret").expect("test API key should be valid");
        let debug = format!("{key:?}");
        assert!(debug.contains("redacted"));
        assert!(!debug.contains("secret"));
        assert_eq!(key.expose_secret(), "secret");
        assert!(axum::http::HeaderValue::from_str(key.expose_secret()).is_ok());
    }

    proptest! {
        #[test]
        fn valid_api_keys_always_produce_valid_http_header_values(
            raw in "[ -~]{1,64}"
        ) {
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() {
                prop_assert_eq!(ApiKey::new(raw), Err(ApiKeyError::Empty));
            } else {
                let key = ApiKey::new(trimmed).expect("trimmed printable ASCII must be valid");
                prop_assert!(axum::http::HeaderValue::from_str(key.expose_secret()).is_ok());
            }
        }
    }

    #[test]
    fn empty_legacy_api_key_loads_as_unconfigured() {
        let config: ServiceConfig = toml::from_str(
            r#"
                [credentials]
                email = ""
                password = ""

                [api]
                api_key = ""
            "#,
        )
        .expect("legacy empty API key should remain readable");

        assert!(config.api.api_key.is_none());
    }

    fn credential_field() -> impl Strategy<Value = String> {
        string_regex("[A-Za-z0-9_.:@+/-]{0,32}").expect("valid credential regex")
    }

    #[test]
    fn service_config_round_trip() {
        let config = ServiceConfig {
            credentials: ServiceCredentials::plaintext("user@example.com", "secret", "", None),
            credential_key: None,
            api: ApiConfig::default(),
            download: DownloadConfig::default(),
            ..ServiceConfig::default()
        };

        let toml_str = toml::to_string(&config).unwrap();
        let loaded: ServiceConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(loaded.credentials.raw_email(), "user@example.com");
        assert_eq!(loaded.api.port, 9723);
        assert_eq!(loaded.download.mega_chunks_per_request.get(), 2);
        assert_eq!(loaded.download.concurrent_files.get(), 4);
    }

    #[test]
    fn load_or_create_credential_key_persists_and_reuses_one_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let first = ServiceConfig::load_or_create_credential_key(&path).unwrap();
        let second = ServiceConfig::load_or_create_credential_key(&path).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn require_credential_key_does_not_create_missing_key() {
        let config = ServiceConfig {
            credentials: ServiceCredentials::default(),
            credential_key: None,
            api: ApiConfig::default(),
            download: DownloadConfig::default(),
            ..ServiceConfig::default()
        };

        let error = config
            .require_credential_key()
            .expect_err("missing key lookup must not create a key");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(config.credential_key.is_none());
    }

    #[test]
    fn prepare_download_root_creates_without_changing_current_directory() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = crate::test_support::CurrentDirGuard::set(dir.path());
        let requested = Path::new("nested/downloads");

        let prepared = prepare_download_root(Some(requested)).unwrap();

        assert_eq!(
            std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
        assert_eq!(
            prepared.map(|path| std::fs::canonicalize(path).unwrap()),
            Some(std::fs::canonicalize(dir.path().join(requested)).unwrap())
        );
        assert!(dir.path().join(requested).is_dir());
        drop(cwd);
    }

    #[test]
    fn service_credentials_encrypt_decrypt() {
        let key = CredentialKey::generate();
        let mut creds = ServiceCredentials::plaintext("test@test.com", "hunter2", "", None);

        creds.encrypt_in_place_with_key(&key);
        assert!(creds.is_encrypted());
        assert!(creds.raw_email().starts_with("v3:"));
        assert!(creds.raw_password().starts_with("v3:"));

        let (e2, p2, m2) = creds.decrypt_if_needed_with_key(&key).unwrap();
        assert_eq!(e2, "test@test.com");
        assert_eq!(p2, "hunter2");
        assert!(m2.is_empty());
    }

    #[test]
    fn service_credentials_use_persisted_random_key_format() {
        let key = CredentialKey::generate();
        let mut creds = ServiceCredentials::plaintext("test@test.com", "hunter2", "", None);

        creds.encrypt_in_place_with_key(&key);

        assert!(creds.raw_email().starts_with("v3:"));
        assert!(creds.decrypt_if_needed_with_key(&key).is_some());
        assert!(
            creds
                .decrypt_if_needed_with_key(&CredentialKey::generate())
                .is_none()
        );
    }

    #[test]
    fn service_config_save_load() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");

        let config = ServiceConfig {
            credentials: ServiceCredentials::plaintext("a@b.com", "pass", "", None),
            credential_key: None,
            api: ApiConfig::default(),
            download: DownloadConfig::default(),
            ..ServiceConfig::default()
        };

        config.save(&path).unwrap();
        let loaded = ServiceConfig::load(&path).unwrap();
        assert_eq!(loaded.credentials.raw_email(), "a@b.com");
        assert!(!loaded.credentials.is_encrypted());
    }

    #[test]
    fn service_config_save_load_persists_separate_credential_key() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let credential_key = CredentialKey::generate();
        let config = ServiceConfig {
            credentials: ServiceCredentials::plaintext("a@b.com", "pass", "", None),
            credential_key: Some(credential_key),
            api: ApiConfig::default(),
            download: DownloadConfig::default(),
            ..ServiceConfig::default()
        };

        config.save(&path).unwrap();

        assert_eq!(
            std::fs::read_to_string(credential_key_path(&path))
                .unwrap()
                .trim(),
            credential_key.encode()
        );
        assert_eq!(
            ServiceConfig::load(&path).unwrap().credential_key,
            Some(credential_key)
        );
    }

    #[test]
    fn save_restores_key_when_config_replacement_fails() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let key_path = credential_key_path(&path);
        let old_key = CredentialKey::generate().encode();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(&key_path, format!("{old_key}\n")).unwrap();

        let config = ServiceConfig {
            credentials: ServiceCredentials::plaintext("a@b.com", "pass", "", None),
            credential_key: Some(CredentialKey::generate()),
            api: ApiConfig::default(),
            download: DownloadConfig::default(),
            ..ServiceConfig::default()
        };

        assert!(config.save(&path).is_err());
        assert!(path.is_dir());
        assert_eq!(
            std::fs::read_to_string(key_path).unwrap(),
            format!("{old_key}\n")
        );
    }

    #[test]
    fn save_does_not_replace_config_when_key_path_is_not_a_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let initial = ServiceConfig {
            credentials: ServiceCredentials::plaintext("old@example.com", "old-pass", "", None),
            credential_key: None,
            api: ApiConfig::default(),
            download: DownloadConfig::default(),
            ..ServiceConfig::default()
        };
        initial.save(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        std::fs::create_dir(credential_key_path(&path)).unwrap();

        let replacement = ServiceConfig {
            credentials: initial.credentials,
            credential_key: Some(CredentialKey::generate()),
            api: initial.api,
            download: initial.download,
            ..ServiceConfig::default()
        };
        assert!(replacement.save(&path).is_err());
        assert_eq!(std::fs::read(path).unwrap(), original);
    }

    #[test]
    fn minimal_toml_uses_defaults() {
        let toml_str = r#"
[credentials]
email = "x@y.com"
password = "pw"
"#;
        let config: ServiceConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.api.host, "127.0.0.1");
        assert_eq!(config.api.port, 9723);
        assert_eq!(config.download.mega_chunks_per_request.get(), 2);
        assert_eq!(config.download.concurrent_files.get(), 4);
        assert!(!config.credentials.is_encrypted());
        assert!(config.credentials.raw_mfa().is_empty());
    }

    #[test]
    fn partial_download_table_uses_field_defaults() {
        let toml_str = r#"
[credentials]
email = "x@y.com"
password = "pw"

[download]
path = "/tmp/downloads"
"#;
        let config: ServiceConfig = toml::from_str(toml_str).unwrap();

        assert_eq!(config.download.path.as_deref(), Some("/tmp/downloads"));
        assert_eq!(config.download.chunks_per_file.get(), 2);
        assert_eq!(config.download.mega_chunks_per_request.get(), 2);
        assert_eq!(config.download.concurrent_files.get(), 4);
        assert!(!config.download.force_overwrite);
        assert!(!config.download.cleanup_on_error);
    }

    #[test]
    fn zero_download_limits_are_rejected() {
        for field in [
            "chunks_per_file",
            "mega_chunks_per_request",
            "concurrent_files",
        ] {
            let toml_str = format!(
                "[credentials]\nemail = \"x@y.com\"\npassword = \"pw\"\n\n[download]\n{field} = 0\n"
            );
            let error = toml::from_str::<ServiceConfig>(&toml_str)
                .expect_err("zero download limits should be invalid");
            assert!(error.to_string().contains("nonzero"));
        }
    }

    #[test]
    fn first_run_explicit_config_does_not_assume_nixos_download_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let config = ServiceConfig::load_or_create(&path).unwrap();

        assert_eq!(config.download.path, None);
        assert_eq!(ServiceConfig::load(&path).unwrap().download.path, None);
    }

    #[cfg(unix)]
    #[test]
    fn save_writes_config_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config = ServiceConfig {
            credentials: ServiceCredentials::plaintext("a@b.com", "pass", "", None),
            credential_key: None,
            api: ApiConfig::default(),
            download: DownloadConfig::default(),
            ..ServiceConfig::default()
        };

        config.save(&path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn load_or_create_accepts_a_bare_filename_in_the_current_directory() {
        let dir = tempfile::tempdir().unwrap();
        let _cwd = crate::test_support::CurrentDirGuard::set(dir.path());
        ServiceConfig::load_or_create(Path::new("config.toml")).unwrap();

        assert!(dir.path().join("config.toml").is_file());
        assert!(dir.path().join("config.toml.key").is_file());
    }

    #[test]
    fn encrypt_in_place_with_key_ignores_empty_credentials() {
        let mut creds = ServiceCredentials::default();
        let key = CredentialKey::generate();
        creds.encrypt_in_place_with_key(&key);
        assert!(!creds.is_encrypted());
        assert!(!creds.has_credentials());
    }

    #[test]
    fn service_credentials_rejects_empty_encrypted_fields_on_deserialize() {
        let toml_str = r#"
[credentials]
encrypted = true
email = ""
password = ""
"#;
        assert!(toml::from_str::<ServiceConfig>(toml_str).is_err());
    }

    #[test]
    fn service_config_load_rejects_encrypted_credentials_without_key_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let toml_str = r#"
[credentials]
encrypted = true
email = "v3:abc"
password = "v3:def"
"#;
        std::fs::write(&path, toml_str).unwrap();
        let error =
            ServiceConfig::load(&path).expect_err("encrypted config without .key must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn service_config_load_reports_path_in_io_errors() {
        let path = Path::new("/definitely/missing/octo-dl-config.toml");
        let error = ServiceConfig::load(path).expect_err("missing config should fail");
        let message = error.to_string();

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(message.contains("read config file"));
        assert!(message.contains(&path.display().to_string()));
    }

    proptest! {
        #[test]
        fn service_credentials_encrypt_decrypt_round_trip(
            email in credential_field(),
            password in credential_field(),
            mfa in credential_field(),
        ) {
            let mut creds = ServiceCredentials::plaintext(
                email.clone(),
                password.clone(),
                mfa.clone(),
                None,
            );

            let key = CredentialKey::generate();
            prop_assert_eq!(
                creds.decrypt_if_needed_with_key(&key),
                Some((email.clone(), password.clone(), mfa.clone()))
            );

            creds.encrypt_in_place_with_key(&key);

            prop_assert_eq!(creds.is_encrypted(), creds.has_credentials());
            prop_assert_eq!(
                creds.decrypt_if_needed_with_key(&key),
                Some((email, password, mfa.clone()))
            );
            if mfa.is_empty() || !creds.has_credentials() {
                prop_assert_eq!(creds.raw_mfa(), mfa);
            } else {
                prop_assert_ne!(creds.raw_mfa(), mfa);
            }
        }

        #[test]
        fn encrypt_in_place_is_idempotent(
            email in credential_field(),
            password in credential_field(),
            mfa in credential_field(),
        ) {
            let mut creds = ServiceCredentials::plaintext(email, password, mfa, None);

            let key = CredentialKey::generate();
            creds.encrypt_in_place_with_key(&key);
            let once = creds.clone();
            creds.encrypt_in_place_with_key(&key);

            prop_assert_eq!(creds.is_encrypted(), once.is_encrypted());
            prop_assert_eq!(creds.raw_email(), once.raw_email());
            prop_assert_eq!(creds.raw_password(), once.raw_password());
            prop_assert_eq!(creds.raw_mfa(), once.raw_mfa());
        }
    }
}
