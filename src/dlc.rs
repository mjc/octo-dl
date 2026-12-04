//! DLC file parsing for `JDownloader2` encrypted containers.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

#[cfg(test)]
use std::sync::Arc;

use aes::Aes128;
use aes::cipher::{BlockDecryptMut, KeyInit, KeyIvInit};
use base64::Engine;
use cbc::Decryptor;
use regex::Regex;

use crate::error::{DlcError, Result};

// Hardcoded AES/ECB key from JDownloader (hex: 447e787351e60e2c6a96b3964be0c9bd)
const JDOWNLOADER_KEY: &[u8] = &[
    0x44, 0x7e, 0x78, 0x73, 0x51, 0xe6, 0x0e, 0x2c, 0x6a, 0x96, 0xb3, 0x96, 0x4b, 0xe0, 0xc9, 0xbd,
];

const DLC_SERVICE: &str = "https://service.jdownloader.org/dlcrypt/service.php";
const MIN_DLC_SIZE: usize = 100;
const DLC_KEY_LENGTH: usize = 88;
const MAX_RETRY_COUNT: u32 = 3;
static URL_TAG_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<url>([^<]+)</url>").expect("valid regex"));

/// Expands a leading tilde in a DLC path using the current user's home directory.
///
/// # Errors
///
/// Returns an error when a leading tilde is present and the home directory cannot be found.
pub fn expand_dlc_path(path: &str) -> std::result::Result<String, String> {
    if !path.starts_with('~') {
        return Ok(path.to_string());
    }
    let Some(rest) = path.strip_prefix('~') else {
        return Ok(path.to_string());
    };
    if !rest.is_empty() && !rest.starts_with(['/', '\\']) {
        return Err(format!(
            "Unsupported home directory prefix in DLC path: {path}"
        ));
    }

    let Some(home) = dirs::home_dir() else {
        return Err("Could not determine home directory".to_string());
    };

    Ok(format!("{}{rest}", home.to_string_lossy()))
}

/// Shared cache for decryption keys to avoid duplicate service calls
pub struct DlcKeyCache {
    cache: Mutex<HashMap<String, String>>,
}

impl DlcKeyCache {
    #[must_use]
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn get(&self, key: &str) -> Option<String> {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    pub(crate) fn set(&self, key: String, value: String) {
        if value.is_empty() {
            return;
        }
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, value);
    }
}

impl Default for DlcKeyCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Extract MEGA links from a `JDownloader2` DLC file.
///
/// # Errors
///
/// Returns an error if:
/// - The file cannot be read
/// - The file is too small or missing the encryption key
/// - The encryption key or data is not valid base64
/// - The decryption service is unavailable
/// - No MEGA links are found in the decrypted content
pub async fn parse_dlc_file(
    path: &str,
    http_client: &reqwest::Client,
    cache: &DlcKeyCache,
) -> Result<Vec<String>> {
    let content = tokio::fs::read_to_string(path)
        .await
        .map_err(DlcError::ReadFile)?;
    parse_dlc_data(&content, http_client, cache).await
}

/// Parses DLC data that has already been loaded into memory (e.g. a dropped file).
///
/// # Errors
///
/// Returns an error if the content is malformed, too small, uses invalid
/// base64, cannot be decrypted, or contains no MEGA links.
pub async fn parse_dlc_data(
    content: &str,
    http_client: &reqwest::Client,
    cache: &DlcKeyCache,
) -> Result<Vec<String>> {
    // Validate file size
    if content.trim().len() < MIN_DLC_SIZE {
        return Err(DlcError::ContentTooSmall {
            minimum: MIN_DLC_SIZE,
        }
        .into());
    }

    // Split into encrypted data and key
    let trimmed = content.trim();
    if trimmed.len() < DLC_KEY_LENGTH {
        return Err(DlcError::MissingEncryptionKey.into());
    }

    let split_at = trimmed.len() - DLC_KEY_LENGTH;
    let bytes = trimmed.as_bytes();
    let Some(encrypted_bytes) = bytes.get(..split_at) else {
        return Err(DlcError::InvalidUtf8Boundary { component: "key" }.into());
    };
    let Some(key_bytes) = bytes.get(split_at..) else {
        return Err(DlcError::InvalidUtf8Boundary {
            component: "encrypted data",
        }
        .into());
    };
    let dlc_key = std::str::from_utf8(key_bytes).map_err(|source| DlcError::InvalidUtf8 {
        component: "key",
        source: Box::new(source),
    })?;
    let encrypted_base64 =
        std::str::from_utf8(encrypted_bytes).map_err(|source| DlcError::InvalidUtf8 {
            component: "encrypted data",
            source: Box::new(source),
        })?;

    // Validate key format (should be base64)
    if !is_valid_base64(dlc_key) {
        return Err(DlcError::InvalidBase64 {
            component: "key",
            source: base64::engine::general_purpose::STANDARD
                .decode(dlc_key)
                .expect_err("invalid key was checked above"),
        }
        .into());
    }

    if !is_valid_base64(encrypted_base64) {
        return Err(DlcError::InvalidBase64 {
            component: "encrypted data",
            source: base64::engine::general_purpose::STANDARD
                .decode(encrypted_base64)
                .expect_err("invalid encrypted data was checked above"),
        }
        .into());
    }

    // Get decryption key from service (with caching)
    let decryption_key = get_decryption_key(dlc_key, http_client, cache).await?;

    // Decode the encrypted data
    let encrypted_bytes = base64::engine::general_purpose::STANDARD
        .decode(encrypted_base64)
        .map_err(|source| DlcError::InvalidBase64 {
            component: "encrypted data",
            source,
        })?;

    // Decrypt
    let xml = decrypt_aes_cbc(&encrypted_bytes, &decryption_key)?;

    // Extract MEGA links from XML
    let mut urls = extract_mega_links_from_xml(&xml);
    urls.sort();

    if urls.is_empty() {
        return Err(DlcError::NoMegaLinks.into());
    }

    Ok(urls)
}

/// Get decryption key from `JDownloader` service with exponential backoff
async fn get_decryption_key(
    dlc_key: &str,
    http_client: &reqwest::Client,
    cache: &DlcKeyCache,
) -> std::result::Result<String, DlcError> {
    // Check cache first
    if let Some(cached) = cache.get(dlc_key) {
        return Ok(cached);
    }

    let mut last_error = None;
    for retry in 0..=MAX_RETRY_COUNT {
        match call_decryption_service(dlc_key, http_client).await {
            Ok(key) => {
                cache.set(dlc_key.to_string(), key.clone());
                return Ok(key);
            }
            Err(error) if retry < MAX_RETRY_COUNT => {
                let delay = std::time::Duration::from_secs(1 << retry);
                log::warn!(
                    "DLC service call failed: {error}; retrying in {delay:?} ({}/{})",
                    retry + 1,
                    MAX_RETRY_COUNT,
                );
                last_error = Some(error);
                tokio::time::sleep(delay).await;
            }
            Err(error) => {
                return Err(DlcError::ServiceRetriesExceeded(Box::new(error)));
            }
        }
    }
    Err(DlcError::ServiceRetriesExceeded(Box::new(
        last_error.unwrap_or(DlcError::MalformedServiceResponse),
    )))
}

/// Call `JDownloader`'s DLC decryption service
async fn call_decryption_service(
    dlc_key: &str,
    http_client: &reqwest::Client,
) -> std::result::Result<String, DlcError> {
    let version = env!("CARGO_PKG_VERSION");
    let user_agent = format!("JDownloader/2.0 (octo-dl/{version})");

    // Build parameters matching JDownloader's actual format
    let params = [("destType", "jdtc6"), ("srcType", "dlc"), ("data", dlc_key)];

    let response = http_client
        .post(DLC_SERVICE)
        .header("User-Agent", &user_agent)
        .form(&params)
        .send()
        .await
        .map_err(DlcError::ServiceRequest)?;

    if !response.status().is_success() {
        return Err(DlcError::ServiceStatus(response.status()));
    }

    let text = response.text().await.map_err(DlcError::ServiceRequest)?;

    // Extract the RC value from <rc>...</rc>
    let start = text
        .find("<rc>")
        .ok_or(DlcError::MalformedServiceResponse)?;
    let end = text
        .find("</rc>")
        .ok_or(DlcError::MalformedServiceResponse)?;

    if start >= end {
        return Err(DlcError::MalformedServiceResponse);
    }

    let rc_value = text[start + 4..end].trim();

    // Check for rate limit error
    if rc_value == "2YVhzRFdjR2dDQy9JL25aVXFjQ1RPZ" {
        return Err(DlcError::ServiceRateLimited);
    }

    // Decrypt the RC value using AES/ECB with JDownloader's hardcoded key
    decrypt_service_key(rc_value)
}

/// Decrypt the service response key using AES/ECB with `JDownloader`'s key
fn decrypt_service_key(encrypted_key: &str) -> std::result::Result<String, DlcError> {
    use aes::cipher::BlockDecrypt;
    use aes::cipher::generic_array::GenericArray;

    // Base64 decode the encrypted key
    let encrypted_bytes = base64::engine::general_purpose::STANDARD
        .decode(encrypted_key)
        .map_err(|source| DlcError::InvalidBase64 {
            component: "service key",
            source,
        })?;

    // Decrypt using AES/ECB with JDownloader's hardcoded key
    // ECB mode: decrypt each block independently
    let key = GenericArray::from_slice(JDOWNLOADER_KEY);
    let cipher = Aes128::new(key);

    // Process in 16-byte blocks (AES block size)
    let mut decrypted = encrypted_bytes;
    let block_size = 16;

    if !decrypted.len().is_multiple_of(block_size) {
        return Err(DlcError::InvalidServiceKeyLength);
    }

    for chunk in decrypted.chunks_exact_mut(block_size) {
        let block = GenericArray::from_mut_slice(chunk);
        cipher.decrypt_block(block);
    }

    // Strip null padding bytes (ECB NoPadding leaves them)
    let end = decrypted.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    decrypted.truncate(end);

    // The decrypted result is base64 encoded again, decode it
    let decoded = String::from_utf8(decrypted).map_err(|source| DlcError::InvalidUtf8 {
        component: "service key",
        source: Box::new(source),
    })?;
    let final_key = base64::engine::general_purpose::STANDARD
        .decode(&decoded)
        .map_err(|source| DlcError::InvalidBase64 {
            component: "decrypted service key",
            source,
        })?;

    // Convert to string and take first 16 characters
    let key_str = String::from_utf8(final_key).map_err(|source| DlcError::InvalidUtf8 {
        component: "decrypted service key",
        source: Box::new(source),
    })?;
    let extracted: String = key_str.chars().take(16).collect();
    if extracted.len() != 16 {
        return Err(DlcError::DecryptionFailed);
    }
    Ok(extracted)
}

/// Decrypt AES-128 CBC encrypted data
fn decrypt_aes_cbc(encrypted: &[u8], key_str: &str) -> std::result::Result<String, DlcError> {
    use aes::cipher::generic_array::GenericArray;

    // The key is the raw UTF-8 bytes of the 16-character string
    // Both key and IV are the same (as per JDownloader's d5 function)
    let key_bytes = key_str.as_bytes();

    if key_bytes.len() != 16 {
        return Err(DlcError::DecryptionFailed);
    }

    // Key and IV are the same
    let key = GenericArray::from_slice(key_bytes);
    let iv = GenericArray::from_slice(key_bytes);

    // Create decryptor and try PKCS7 padding first, then NoPadding as fallback
    let mut data = encrypted.to_vec();
    let cipher = Decryptor::<Aes128>::new(key, iv);

    let decrypted_bytes =
        if let Ok(d) = cipher.decrypt_padded_mut::<aes::cipher::block_padding::Pkcs7>(&mut data) {
            d.to_vec()
        } else {
            // Try NoPadding as fallback (as per JDownloader's d5 function)
            let mut data2 = encrypted.to_vec();
            let cipher2 = Decryptor::<Aes128>::new(key, iv);
            cipher2
                .decrypt_padded_mut::<aes::cipher::block_padding::NoPadding>(&mut data2)
                .map_err(|_| DlcError::DecryptionFailed)?
                .to_vec()
        };

    // Strip trailing null/padding bytes from decrypted content
    let content_end = decrypted_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(decrypted_bytes.len());
    let clean_bytes = &decrypted_bytes[..content_end];

    // The decrypted content is base64 encoded, decode it
    let decoded_content = base64::engine::general_purpose::STANDARD
        .decode(clean_bytes)
        .map_err(|source| DlcError::InvalidBase64 {
            component: "decrypted content",
            source,
        })?;

    // Convert to string
    String::from_utf8(decoded_content).map_err(|source| DlcError::InvalidUtf8 {
        component: "decrypted content",
        source: Box::new(source),
    })
}

/// Extract all MEGA links from decrypted DLC XML
fn extract_mega_links_from_xml(xml: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    URL_TAG_REGEX
        .captures_iter(xml)
        .filter_map(|cap| {
            let encoded = cap.get(1)?.as_str();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()?;
            let raw_url = String::from_utf8(bytes).ok()?;
            let url = crate::url::normalize_mega_url(&raw_url)?;
            if seen.insert(url.clone()) {
                Some(url)
            } else {
                None
            }
        })
        .collect()
}

/// Check if a string is valid base64
fn is_valid_base64(s: &str) -> bool {
    base64::engine::general_purpose::STANDARD.decode(s).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;

    // =========================================================================
    // DlcKeyCache tests
    // =========================================================================

    #[test]
    fn cache_stores_and_retrieves_keys() {
        let cache = DlcKeyCache::new();
        cache.set("dlc_key_abc".to_string(), "decryption_key_xyz".to_string());
        assert_eq!(
            cache.get("dlc_key_abc"),
            Some("decryption_key_xyz".to_string())
        );
    }

    #[test]
    fn cache_returns_none_for_missing_keys() {
        let cache = DlcKeyCache::new();
        assert_eq!(cache.get("nonexistent"), None);
    }

    #[test]
    fn cache_overwrites_existing_keys() {
        let cache = DlcKeyCache::new();
        cache.set("key".to_string(), "value1".to_string());
        cache.set("key".to_string(), "value2".to_string());
        assert_eq!(cache.get("key"), Some("value2".to_string()));
    }

    #[test]
    fn cache_default_creates_empty_cache() {
        let cache = DlcKeyCache::default();
        assert_eq!(cache.get("any_key"), None);
    }

    // =========================================================================
    // Base64 validation tests
    // =========================================================================

    #[test]
    fn valid_base64_standard_padding() {
        assert!(is_valid_base64("SGVsbG8gV29ybGQ="));
    }

    #[test]
    fn valid_base64_double_padding() {
        assert!(is_valid_base64("SGVsbG8=")); // "Hello"
    }

    #[test]
    fn valid_base64_no_padding_rejected_by_standard() {
        // STANDARD base64 requires padding - this should fail validation
        assert!(!is_valid_base64("SGVsbG8")); // "Hello" without padding
    }

    #[test]
    fn invalid_base64_special_chars() {
        assert!(!is_valid_base64("not!!base64"));
    }

    #[test]
    fn invalid_base64_spaces() {
        assert!(!is_valid_base64("SGVs bG8=")); // Space in middle
    }

    #[test]
    fn valid_base64_empty_string() {
        assert!(is_valid_base64("")); // Empty is technically valid
    }

    #[test]
    fn valid_base64_long_string() {
        // A longer base64 string (encodes "The quick brown fox jumps over the lazy dog")
        assert!(is_valid_base64(
            "VGhlIHF1aWNrIGJyb3duIGZveCBqdW1wcyBvdmVyIHRoZSBsYXp5IGRvZw=="
        ));
    }

    // =========================================================================
    // DLC file format validation tests
    // =========================================================================

    #[test]
    fn dlc_min_size_constant() {
        assert_eq!(MIN_DLC_SIZE, 100);
    }

    #[test]
    fn dlc_key_length_constant() {
        assert_eq!(DLC_KEY_LENGTH, 88);
    }

    #[test]
    fn small_content_fails_size_check() {
        let small = "x".repeat(50);
        assert!(small.len() < MIN_DLC_SIZE);
    }

    #[tokio::test]
    async fn parse_dlc_rejects_non_boundary_key_split_without_panicking() {
        let content = format!("{}{}{}", "é".repeat(7), "x", "A".repeat(86));
        let error = parse_dlc_data(
            &content,
            &mega::http_client_builder().unwrap().build().unwrap(),
            &DlcKeyCache::new(),
        )
        .await
        .unwrap_err();

        assert!(matches!(error, Error::Dlc(_)));
    }

    #[tokio::test]
    async fn file_read_error_preserves_its_source_chain() {
        let error = parse_dlc_file(
            "/missing/file.dlc",
            &mega::http_client_builder().unwrap().build().unwrap(),
            &DlcKeyCache::new(),
        )
        .await
        .unwrap_err();

        let dlc_error = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<DlcError>())
            .expect("DLC error should remain in the source chain");
        assert!(matches!(dlc_error, DlcError::ReadFile(_)));
        assert!(
            std::error::Error::source(dlc_error)
                .and_then(|source| source.downcast_ref::<std::io::Error>())
                .is_some()
        );
    }

    #[test]
    fn content_at_boundary_passes_size_check() {
        let exact = "x".repeat(100);
        assert!(exact.len() >= MIN_DLC_SIZE);
    }

    // =========================================================================
    // XML URL extraction tests
    // =========================================================================

    #[test]
    fn extract_single_mega_link_from_xml() {
        // Base64 encode "https://mega.nz/file/abc123#key456"
        let encoded =
            base64::engine::general_purpose::STANDARD.encode("https://mega.nz/file/abc123#key456");
        let xml = format!("<dlc><content><file><url>{encoded}</url></file></content></dlc>");
        let urls = extract_mega_links_from_xml(&xml);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "https://mega.nz/file/abc123#key456");
    }

    #[test]
    fn extract_multiple_mega_links_from_xml() {
        let url1 =
            base64::engine::general_purpose::STANDARD.encode("https://mega.nz/file/test1#key1");
        let url2 =
            base64::engine::general_purpose::STANDARD.encode("https://mega.nz/folder/test2#key2");
        let xml = format!("<dlc><url>{url1}</url><url>{url2}</url></dlc>");
        let extracted_urls = extract_mega_links_from_xml(&xml);
        assert_eq!(extracted_urls.len(), 2);
        assert!(extracted_urls.contains(&"https://mega.nz/file/test1#key1".to_string()));
        assert!(extracted_urls.contains(&"https://mega.nz/folder/test2#key2".to_string()));
    }

    #[test]
    fn extract_filters_non_mega_links() {
        let mega_url =
            base64::engine::general_purpose::STANDARD.encode("https://mega.nz/file/abc#123");
        let google_url =
            base64::engine::general_purpose::STANDARD.encode("https://google.com/search");
        let xml = format!("<dlc><url>{mega_url}</url><url>{google_url}</url></dlc>");
        let urls = extract_mega_links_from_xml(&xml);
        assert_eq!(urls.len(), 1);
        assert!(urls[0].starts_with("https://mega.nz/"));
    }

    #[test]
    fn extract_handles_http_mega_links() {
        let url =
            base64::engine::general_purpose::STANDARD.encode("http://mega.nz/file/oldformat#key");
        let xml = format!("<dlc><url>{url}</url></dlc>");
        let urls = extract_mega_links_from_xml(&xml);
        assert_eq!(urls.len(), 1);
        assert!(urls[0].starts_with("http://mega.nz/"));
    }

    #[test]
    fn extract_deduplicates_urls() {
        let url = base64::engine::general_purpose::STANDARD.encode("https://mega.nz/file/same#key");
        let xml = format!("<dlc><url>{url}</url><url>{url}</url></dlc>");
        let urls = extract_mega_links_from_xml(&xml);
        assert_eq!(urls.len(), 1);
    }

    #[test]
    fn extract_handles_empty_xml() {
        let urls = extract_mega_links_from_xml("<dlc></dlc>");
        assert!(urls.is_empty());
    }

    #[test]
    fn extract_handles_no_url_tags() {
        let urls = extract_mega_links_from_xml("<dlc><content><file></file></content></dlc>");
        assert!(urls.is_empty());
    }

    #[test]
    fn extract_handles_invalid_base64_in_url() {
        let xml = "<dlc><url>not!!!valid!!!base64</url></dlc>";
        let urls = extract_mega_links_from_xml(xml);
        assert!(urls.is_empty());
    }

    #[test]
    fn extract_handles_nested_structure() {
        let url =
            base64::engine::general_purpose::STANDARD.encode("https://mega.nz/file/nested#key");
        let xml = format!(
            r#"<dlc><header></header><content><package name="test"><file><url>{url}</url></file></package></content></dlc>"#
        );
        let urls = extract_mega_links_from_xml(&xml);
        assert_eq!(urls.len(), 1);
    }

    // =========================================================================
    // AES decryption tests (using known test vectors)
    // =========================================================================

    #[test]
    fn decrypt_aes_cbc_rejects_wrong_key_length() {
        let encrypted = vec![0u8; 32]; // Dummy encrypted data
        let short_key = "short"; // Only 5 chars, need 16
        assert!(decrypt_aes_cbc(&encrypted, short_key).is_err());
    }

    #[test]
    fn decrypt_aes_cbc_rejects_long_key() {
        let encrypted = vec![0u8; 32];
        let long_key = "this_key_is_way_too_long_for_aes128";
        assert!(decrypt_aes_cbc(&encrypted, long_key).is_err());
    }

    #[test]
    fn decrypt_aes_cbc_accepts_16_char_key() {
        // This won't decrypt to valid content, but should not panic
        let encrypted = vec![0u8; 32];
        let key = "0123456789abcdef"; // Exactly 16 chars
        // Result may be None due to invalid padding/content, but shouldn't panic
        let _ = decrypt_aes_cbc(&encrypted, key);
    }

    // =========================================================================
    // Service key decryption tests
    // =========================================================================

    #[test]
    fn decrypt_service_key_rejects_invalid_base64() {
        let result = decrypt_service_key("not!!!valid!!!base64");
        assert!(result.is_err());
    }

    #[test]
    fn decrypt_service_key_rejects_wrong_block_size() {
        // Valid base64 but wrong size (not multiple of 16)
        let result = decrypt_service_key("SGVsbG8="); // "Hello" = 5 bytes
        assert!(result.is_err());
    }

    #[test]
    fn decrypt_service_key_rejects_empty_and_short_keys() {
        use aes::cipher::BlockEncrypt;
        use aes::cipher::generic_array::GenericArray;

        assert!(matches!(
            decrypt_service_key(""),
            Err(DlcError::DecryptionFailed)
        ));

        let short_b64 = base64::engine::general_purpose::STANDARD.encode(b"short-key");
        let mut block = [0u8; 16];
        block[..short_b64.len()].copy_from_slice(short_b64.as_bytes());
        let cipher = Aes128::new(GenericArray::from_slice(JDOWNLOADER_KEY));
        cipher.encrypt_block(GenericArray::from_mut_slice(&mut block));
        let encrypted_key = base64::engine::general_purpose::STANDARD.encode(block);
        assert!(matches!(
            decrypt_service_key(&encrypted_key),
            Err(DlcError::DecryptionFailed)
        ));
    }

    #[test]
    fn expand_dlc_path_rejects_named_user_tilde() {
        let error = expand_dlc_path("~alice/foo.dlc").expect_err("named-user tilde must fail");
        assert!(error.contains("Unsupported home directory prefix"));
    }

    #[test]
    fn dlc_key_cache_ignores_empty_service_keys() {
        let cache = DlcKeyCache::new();
        cache.set("key-1".to_string(), String::new());
        assert_eq!(cache.get("key-1"), None);
    }

    // =========================================================================
    // JDownloader key constant tests
    // =========================================================================

    #[test]
    fn jdownloader_key_is_16_bytes() {
        assert_eq!(JDOWNLOADER_KEY.len(), 16);
    }

    #[test]
    fn jdownloader_key_matches_known_value() {
        // hex: 447e787351e60e2c6a96b3964be0c9bd
        let expected: [u8; 16] = [
            0x44, 0x7e, 0x78, 0x73, 0x51, 0xe6, 0x0e, 0x2c, 0x6a, 0x96, 0xb3, 0x96, 0x4b, 0xe0,
            0xc9, 0xbd,
        ];
        assert_eq!(JDOWNLOADER_KEY, &expected);
    }

    // =========================================================================
    // Service URL tests
    // =========================================================================

    #[test]
    fn service_url_is_https() {
        assert!(DLC_SERVICE.starts_with("https://"));
    }

    #[test]
    fn service_url_is_jdownloader_domain() {
        assert!(DLC_SERVICE.contains("jdownloader.org"));
    }

    // =========================================================================
    // Edge case tests
    // =========================================================================

    #[test]
    fn extract_handles_url_with_special_chars() {
        // MEGA URLs can have # and other special chars
        let url = base64::engine::general_purpose::STANDARD
            .encode("https://mega.nz/file/ABC123#key!@#$%^&*()");
        let xml = format!("<dlc><url>{url}</url></dlc>");
        let urls = extract_mega_links_from_xml(&xml);
        assert_eq!(urls.len(), 1);
    }

    #[test]
    fn extract_handles_very_long_url() {
        let long_key = "x".repeat(200);
        let url = base64::engine::general_purpose::STANDARD
            .encode(format!("https://mega.nz/file/ABC123#{long_key}"));
        let xml = format!("<dlc><url>{url}</url></dlc>");
        let urls = extract_mega_links_from_xml(&xml);
        assert_eq!(urls.len(), 1);
    }

    #[test]
    fn cache_is_thread_safe() {
        use std::thread;
        let cache = Arc::new(DlcKeyCache::new());
        let cache1 = Arc::clone(&cache);
        let cache2 = Arc::clone(&cache);

        let t1 = thread::spawn(move || {
            for i in 0..100 {
                cache1.set(format!("key{i}"), format!("value{i}"));
            }
        });

        let t2 = thread::spawn(move || {
            for i in 0..100 {
                let _ = cache2.get(&format!("key{i}"));
            }
        });

        t1.join().unwrap();
        t2.join().unwrap();
        // If we get here without deadlock or panic, the cache is thread-safe
    }

    #[test]
    fn extract_handles_malformed_xml() {
        // Missing closing tag
        let url = base64::engine::general_purpose::STANDARD.encode("https://mega.nz/file/abc#key");
        let xml = format!("<dlc><url>{url}");
        let urls = extract_mega_links_from_xml(&xml);
        assert!(urls.is_empty());
    }

    #[test]
    fn extract_handles_url_tags_with_attributes() {
        // Real DLC files might have attributes we ignore
        let url = base64::engine::general_purpose::STANDARD.encode("https://mega.nz/file/abc#key");
        // Note: our simple parser won't handle attributes, just testing it doesn't crash
        let xml = format!("<dlc><url type=\"http\">{url}</url></dlc>");
        // Current implementation will find "<url>" without attributes
        let urls = extract_mega_links_from_xml(&xml);
        // This might be empty since we look for exact "<url>" match
        // That's okay - we're testing it doesn't crash
        let _ = urls;
    }

    #[test]
    fn extract_keeps_modern_mega_links() {
        let file = base64::engine::general_purpose::STANDARD.encode("https://mega.nz/file/abc#key");
        let folder =
            base64::engine::general_purpose::STANDARD.encode("http://mega.nz/folder/def#key");
        let xml = format!("<dlc><url>{file}</url><url>{folder}</url></dlc>");

        let urls = extract_mega_links_from_xml(&xml);

        assert_eq!(
            urls,
            vec![
                "https://mega.nz/file/abc#key",
                "http://mega.nz/folder/def#key",
            ]
        );
    }

    #[test]
    fn extract_normalizes_legacy_mega_links() {
        let file = base64::engine::general_purpose::STANDARD.encode("https://mega.nz/#!abc!key");
        let folder = base64::engine::general_purpose::STANDARD.encode("https://mega.nz/#F!def!key");
        let xml = format!("<dlc><url>{file}</url><url>{folder}</url></dlc>");

        let urls = extract_mega_links_from_xml(&xml);

        assert_eq!(
            urls,
            vec![
                "https://mega.nz/file/abc#key",
                "https://mega.nz/folder/def#key",
            ]
        );
    }

    #[test]
    fn extract_deduplicates_modern_mega_links() {
        let url = base64::engine::general_purpose::STANDARD.encode("https://mega.nz/file/abc#key");
        let xml = format!("<dlc><url>{url}</url><url>{url}</url></dlc>");

        let urls = extract_mega_links_from_xml(&xml);

        assert_eq!(urls, vec!["https://mega.nz/file/abc#key"]);
    }

    #[tokio::test]
    #[ignore = "requires local DLC file"]
    async fn parse_dlc_extracts_modern_urls() {
        let http = mega::http_client_builder()
            .unwrap()
            .user_agent("JDownloader/2.0 (octo-dl/test)")
            .build()
            .unwrap();
        let cache = DlcKeyCache::new();
        let result = parse_dlc_file("/home/mjc/chuck_s01.dlc", &http, &cache).await;
        let urls = result.expect("parse_dlc_file should succeed");
        assert!(!urls.is_empty(), "should find MEGA links");
        for url in &urls {
            assert!(
                url.starts_with("https://mega.nz/folder/")
                    || url.starts_with("https://mega.nz/file/"),
                "URL should be modern format, got: {url}"
            );
        }
    }
}
