use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use blake3::Hasher;
use chacha20poly1305::{
    ChaCha20Poly1305, Key, KeyInit, Nonce,
    aead::{Aead, Generate},
};
use indexmap::IndexMap;
use jdx_err::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::env_directive::venv::{SeenVenvs, reuse_venvs};
use crate::config::{Settings, SettingsExt};
use crate::dirs;
use crate::env;
use crate::env_diff::EnvMap;
use crate::file;
use mise_util::env::env_key_eq;

/// A hash of what the caller's environment held, or `None` if unset, for each variable a
/// cache entry decides. A template or `default` can render the caller's own value, so an
/// entry only applies to a caller holding the same ones.
pub(crate) type CallerValues = BTreeMap<String, Option<String>>;

/// PATH is left out: it is part of the cache key and rebuilt on every load.
pub(crate) fn caller_values<'a>(
    keys: impl IntoIterator<Item = &'a String>,
    caller: &EnvMap,
) -> CallerValues {
    keys.into_iter()
        .filter(|key| key.as_str() != env::PATH_KEY.as_str())
        .map(|key| {
            let value = caller
                .iter()
                .find(|(name, _)| env_key_eq(name, key))
                .map(|(_, value)| blake3::hash(value.as_bytes()).to_hex().to_string());
            (key.clone(), value)
        })
        .collect()
}

fn caller_values_match(saved: &CallerValues, caller: &EnvMap) -> bool {
    caller_values(saved.keys(), caller) == *saved
}

fn get_encryption_key() -> Option<[u8; 32]> {
    std::env::var("__MISE_ENV_CACHE_KEY").ok().and_then(|s| {
        let bytes = BASE64_STANDARD.decode(&s).ok()?;
        bytes.try_into().ok()
    })
}

fn encrypt_data(data: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    let cipher = ChaCha20Poly1305::new_from_slice(key)
        .map_err(|e| jdx_err::err!("failed to create cipher: {}", e))?;
    let nonce = Nonce::generate();
    let ciphertext = cipher
        .encrypt(&nonce, data)
        .map_err(|e| jdx_err::err!("encryption failed: {}", e))?;

    // Format: nonce || ciphertext
    let mut result = nonce.to_vec();
    result.extend(ciphertext);
    Ok(result)
}

fn decrypt_data(data: &[u8], key: &[u8; 32]) -> Result<Vec<u8>> {
    if data.len() < 12 {
        bail!("data too short to contain nonce");
    }

    let nonce =
        Nonce::try_from(&data[..12]).map_err(|e| jdx_err::err!("failed to read nonce: {}", e))?;
    let ciphertext = &data[12..];

    let cipher = ChaCha20Poly1305::new_from_slice(key)
        .map_err(|e| jdx_err::err!("failed to create cipher: {}", e))?;

    let plaintext = cipher
        .decrypt(&nonce, ciphertext)
        .map_err(|e| jdx_err::err!("decryption failed: {}", e))?;
    Ok(plaintext)
}

fn validate_watch_files(watch_files: &[PathBuf], expected_mtimes: &[u64]) -> Result<()> {
    if watch_files.len() != expected_mtimes.len() {
        bail!("watch file count mismatch");
    }
    for (path, expected_mtime) in watch_files.iter().zip(expected_mtimes.iter()) {
        if !path.exists() {
            // mtime=0 means file didn't exist when cached - skip if still doesn't exist
            if *expected_mtime == 0 {
                continue;
            }
            bail!("watch file no longer exists: {}", path.display());
        }
        if let Some(current_mtime) = get_file_mtime(path) {
            if current_mtime != *expected_mtime {
                bail!(
                    "watch file mtime changed: {} (expected: {}, current: {})",
                    path.display(),
                    expected_mtime,
                    current_mtime
                );
            }
        } else {
            bail!("could not get mtime for watch file: {}", path.display());
        }
    }
    Ok(())
}

/// Represents the cached environment data
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedEnv {
    /// Cached environment variables
    pub env: BTreeMap<String, String>,
    /// Variables explicitly removed by env directives
    #[serde(default)]
    pub env_remove: BTreeSet<String>,
    /// User-configured paths from env._.path directives
    pub user_paths: Vec<PathBuf>,
    /// Tool paths from installations
    pub tool_paths: Vec<PathBuf>,
    /// Keys of the tool-aware env (`tools = true`) to mask on a cache hit. Names only.
    #[serde(default)]
    pub redactions: Vec<String>,
    /// Keys excluded from `redactions`
    #[serde(default)]
    pub redaction_exclusions: BTreeSet<String>,
    /// Keys whose value the tool-aware env (`tools = true`) leaves to the caller. Names only.
    #[serde(default)]
    pub caller_env_keys: BTreeSet<String>,
    /// What the caller held for the variables above and in `env`
    pub(crate) caller_values: CallerValues,
    /// Time when the cache was created
    pub created_at: u64,
    /// Files to watch for changes (from modules and _.source directives)
    pub watch_files: Vec<PathBuf>,
    /// mtimes of watch files at cache creation time
    pub watch_file_mtimes: Vec<u64>,
    /// The virtualenvs looked for, any of which can appear or go away
    pub(crate) venvs: SeenVenvs,
    /// mise version when cache was created
    pub mise_version: String,
    /// SHA256 of the original cache key inputs (for debugging)
    pub cache_key_debug: String,
}

/// Cached environment data for non-tool env results (config-time env resolution)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CachedNonToolEnv {
    /// Environment variables resolved from non-tool directives
    pub env: IndexMap<String, (String, PathBuf)>,
    /// Variables removed by env directives
    pub env_remove: BTreeSet<String>,
    /// dotenv files used
    pub env_files: Vec<PathBuf>,
    /// paths added by env directives
    pub env_paths: Vec<PathBuf>,
    /// paths added after tool paths by env directives
    #[serde(default)]
    pub env_paths_append: Vec<PathBuf>,
    /// scripts sourced by env directives
    pub env_scripts: Vec<PathBuf>,
    /// redaction patterns contributed by env directives
    pub redactions: Vec<String>,
    /// environment keys explicitly excluded from redaction
    #[serde(default)]
    pub redaction_exclusions: BTreeSet<String>,
    /// keys whose value comes from the caller environment (`required`/`default` directives).
    /// Names only — caller-supplied values are never cached.
    #[serde(default)]
    pub caller_env_keys: BTreeSet<String>,
    /// hashes of what the caller held for `env` and `caller_env_keys`
    pub caller_values: CallerValues,
    /// Files to watch for changes (from modules and _.source directives)
    pub watch_files: Vec<PathBuf>,
    /// mtimes of watch files at cache creation time
    pub watch_file_mtimes: Vec<u64>,
    /// The virtualenvs looked for, any of which can appear or go away
    pub(crate) venvs: SeenVenvs,
    /// Time when the cache was created
    pub created_at: u64,
    /// mise version when cache was created
    pub mise_version: String,
    /// SHA256 of the original cache key inputs (for debugging)
    pub cache_key_debug: String,
}

impl CachedEnv {
    /// Returns the directory where env cache files are stored
    pub fn cache_dir() -> PathBuf {
        dirs::STATE.join("env-cache")
    }

    /// Computes the cache key based on config files, settings, tool versions, etc.
    pub(crate) fn compute_cache_key(
        config_files: &[(PathBuf, u64)],    // (path, mtime)
        tool_versions: &[(String, String)], // (tool, version)
        settings_hash: &str,
        base_path: &str,
        base_manpath: Option<&str>,
    ) -> String {
        let mut hasher = Hasher::new();

        // Bump when CachedEnv gains fields whose absence changes behavior.
        hasher.update(b"env-cache-v3");

        // mise version
        hasher.update(env!("CARGO_PKG_VERSION").as_bytes());

        // config files and their mtimes
        for (path, mtime) in config_files {
            hasher.update(path.to_string_lossy().as_bytes());
            hasher.update(&mtime.to_le_bytes());
        }

        // tool versions
        for (tool, version) in tool_versions {
            hasher.update(tool.as_bytes());
            hasher.update(version.as_bytes());
        }

        // settings hash
        hasher.update(settings_hash.as_bytes());

        // base PATH
        hasher.update(base_path.as_bytes());

        // Packslip man roots are composed with the caller's MANPATH. Keep
        // cache entries from capturing a value supplied by another process.
        hasher.update(b"base-manpath");
        hasher.update(&[base_manpath.is_some() as u8]);
        if let Some(base_manpath) = base_manpath {
            hasher.update(base_manpath.as_bytes());
        }

        let hash = hasher.finalize();
        hex::encode(hash.as_bytes())
    }

    /// Generates a new encryption key and returns it as a base64 string
    pub(crate) fn generate_encryption_key() -> String {
        let key = Key::generate();
        BASE64_STANDARD.encode(key)
    }

    /// Ensures an encryption key exists, returns one if not set
    pub fn ensure_encryption_key() -> String {
        std::env::var("__MISE_ENV_CACHE_KEY").unwrap_or_else(|_| Self::generate_encryption_key())
    }

    /// Loads a cached environment from disk
    pub(crate) fn load(cache_key: &str) -> Result<Option<Self>> {
        let key = match get_encryption_key() {
            Some(k) => k,
            None => {
                trace!("env_cache: no encryption key set, skipping cache load");
                return Ok(None);
            }
        };

        let cache_file = Self::cache_dir().join(cache_key);
        if !cache_file.exists() {
            trace!(
                "env_cache: cache file does not exist: {}",
                cache_file.display()
            );
            return Ok(None);
        }

        let encrypted_data = file::read(&cache_file)?;
        let decrypted_data = match decrypt_data(&encrypted_data, &key) {
            Ok(data) => data,
            Err(e) => {
                debug!("env_cache: decryption failed (key changed?): {}", e);
                // Remove stale cache file
                let _ = file::remove_file(&cache_file);
                return Ok(None);
            }
        };

        let mut cached: CachedEnv = match rmp_serde::from_slice(&decrypted_data) {
            Ok(c) => c,
            Err(e) => {
                debug!("env_cache: deserialization failed: {}", e);
                let _ = file::remove_file(&cache_file);
                return Ok(None);
            }
        };

        // Validate mise version
        if cached.mise_version != env!("CARGO_PKG_VERSION") {
            debug!(
                "env_cache: mise version mismatch (cached: {}, current: {})",
                cached.mise_version,
                env!("CARGO_PKG_VERSION")
            );
            let _ = file::remove_file(&cache_file);
            return Ok(None);
        }

        // Check TTL
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let ttl = Settings::get().env_cache_ttl().as_secs();
        let age = now.saturating_sub(cached.created_at);
        if age > ttl {
            debug!("env_cache: cache expired (age: {}s, ttl: {}s)", age, ttl);
            let _ = file::remove_file(&cache_file);
            return Ok(None);
        }

        // Check watch files mtimes
        if let Err(e) = validate_watch_files(&cached.watch_files, &cached.watch_file_mtimes) {
            debug!("env_cache: watch file validation failed: {}", e);
            let _ = file::remove_file(&cache_file);
            return Ok(None);
        }

        if !reuse_venvs(&cached.venvs) {
            debug!("env_cache: a virtualenv was created or removed");
            return Ok(None);
        }

        if !caller_values_match(&cached.caller_values, &env::PRISTINE_ENV) {
            debug!("env_cache: the caller environment changed");
            return Ok(None);
        }

        crate::config::env_directive::add_removal_spellings(
            &mut cached.env_remove,
            &env::PRISTINE_ENV,
        );
        trace!("env_cache: loaded cache for key {}", cache_key);
        Ok(Some(cached))
    }

    /// Saves a cached environment to disk
    pub(crate) fn save(&self, cache_key: &str) -> Result<()> {
        let key = match get_encryption_key() {
            Some(k) => k,
            None => {
                trace!("env_cache: no encryption key set, skipping cache save");
                return Ok(());
            }
        };

        let cache_dir = Self::cache_dir();
        file::create_dir_all(&cache_dir)?;

        let serialized = rmp_serde::to_vec(self)?;
        let encrypted = encrypt_data(&serialized, &key)?;

        let cache_file = cache_dir.join(cache_key);
        file::write(&cache_file, &encrypted)?;

        trace!("env_cache: saved cache for key {}", cache_key);
        Ok(())
    }

    /// Returns true if env caching is enabled and we have an encryption key
    pub(crate) fn is_enabled() -> bool {
        caching_allowed(
            Settings::get().env_cache && get_encryption_key().is_some(),
            &mise_util::env::INHERITED_SECRET_KEYS,
        )
    }

    /// Clears all env cache files
    pub fn clear() -> Result<()> {
        let cache_dir = Self::cache_dir();
        if cache_dir.exists() {
            file::remove_all(&cache_dir)?;
        }
        Ok(())
    }
}

impl CachedNonToolEnv {
    /// Returns the directory where env cache files are stored
    pub(crate) fn cache_dir() -> PathBuf {
        CachedEnv::cache_dir()
    }

    /// Computes the cache key based on config files and settings
    pub(crate) fn compute_cache_key(
        config_files: &[(PathBuf, u64)], // (path, mtime)
        settings_hash: &str,
        base_path: &str,
    ) -> String {
        let mut hasher = Hasher::new();

        // scope to non-tool env cache
        hasher.update(b"non-tool-env-v2");

        // mise version
        hasher.update(env!("CARGO_PKG_VERSION").as_bytes());

        // config files and their mtimes
        for (path, mtime) in config_files {
            hasher.update(path.to_string_lossy().as_bytes());
            hasher.update(&mtime.to_le_bytes());
        }

        // settings hash
        hasher.update(settings_hash.as_bytes());

        // base PATH
        hasher.update(base_path.as_bytes());

        let hash = hasher.finalize();
        hex::encode(hash.as_bytes())
    }

    /// Loads cached non-tool env data if it exists and is valid
    pub(crate) fn load(cache_key: &str) -> Result<Option<Self>> {
        let key = match get_encryption_key() {
            Some(k) => k,
            None => {
                trace!("env_cache: no encryption key set, skipping cache load");
                return Ok(None);
            }
        };

        let cache_file = Self::cache_dir().join(cache_key);
        if !cache_file.exists() {
            trace!(
                "env_cache: cache file does not exist: {}",
                cache_file.display()
            );
            return Ok(None);
        }

        let encrypted_data = file::read(&cache_file)?;
        let decrypted_data = match decrypt_data(&encrypted_data, &key) {
            Ok(data) => data,
            Err(e) => {
                debug!("env_cache: decryption failed: {}", e);
                let _ = file::remove_file(&cache_file);
                return Ok(None);
            }
        };

        let mut cached: CachedNonToolEnv = match rmp_serde::from_slice(&decrypted_data) {
            Ok(c) => c,
            Err(e) => {
                debug!("env_cache: deserialization failed: {}", e);
                let _ = file::remove_file(&cache_file);
                return Ok(None);
            }
        };

        // Validate mise version
        if cached.mise_version != env!("CARGO_PKG_VERSION") {
            debug!(
                "env_cache: mise version mismatch (cached: {}, current: {})",
                cached.mise_version,
                env!("CARGO_PKG_VERSION")
            );
            let _ = file::remove_file(&cache_file);
            return Ok(None);
        }

        // Check TTL
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let ttl = Settings::get().env_cache_ttl().as_secs();
        let age = now.saturating_sub(cached.created_at);
        if age > ttl {
            debug!("env_cache: cache expired (age: {}s, ttl: {}s)", age, ttl);
            let _ = file::remove_file(&cache_file);
            return Ok(None);
        }

        // Check watch files mtimes
        if let Err(e) = validate_watch_files(&cached.watch_files, &cached.watch_file_mtimes) {
            debug!("env_cache: watch file validation failed: {}", e);
            let _ = file::remove_file(&cache_file);
            return Ok(None);
        }

        if !reuse_venvs(&cached.venvs) {
            debug!("env_cache: a virtualenv was created or removed");
            return Ok(None);
        }

        if !caller_values_match(&cached.caller_values, &env::PRISTINE_ENV) {
            debug!("env_cache: the caller environment changed");
            return Ok(None);
        }

        crate::config::env_directive::add_removal_spellings(
            &mut cached.env_remove,
            &env::PRISTINE_ENV,
        );
        trace!("env_cache: loaded non-tool env cache for key {}", cache_key);
        Ok(Some(cached))
    }

    /// Saves cached non-tool env data to disk
    pub(crate) fn save(&self, cache_key: &str) -> Result<()> {
        let key = match get_encryption_key() {
            Some(k) => k,
            None => {
                trace!("env_cache: no encryption key set, skipping cache save");
                return Ok(());
            }
        };

        let cache_dir = Self::cache_dir();
        file::create_dir_all(&cache_dir)?;

        let serialized = rmp_serde::to_vec(self)?;
        let encrypted = encrypt_data(&serialized, &key)?;

        let cache_file = cache_dir.join(cache_key);
        file::write(&cache_file, &encrypted)?;

        trace!("env_cache: saved non-tool env cache for key {}", cache_key);
        Ok(())
    }

    /// Returns true if env caching is enabled and we have an encryption key
    pub(crate) fn is_enabled() -> bool {
        caching_allowed(
            Settings::get().env_cache && get_encryption_key().is_some(),
            &mise_util::env::INHERITED_SECRET_KEYS,
        )
    }
}

/// A mise that inherited secrets from a parent must not write them to a cache.
fn caching_allowed(enabled: bool, inherited_secrets: &std::collections::BTreeSet<String>) -> bool {
    enabled && inherited_secrets.is_empty()
}

/// Helper to get the mtime of a file as seconds since UNIX epoch
pub(crate) fn get_file_mtime(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
}

/// Computes a hash of the current settings that affect env computation
pub(crate) fn compute_settings_hash() -> String {
    let settings = Settings::get();
    let mut hasher = Hasher::new();

    // Add settings that affect env computation
    hasher.update(settings.experimental.to_string().as_bytes());
    hasher.update(settings.all_compile().to_string().as_bytes());
    // Safe mode drops project [env]/_.path directives, so a cache entry built
    // with a different `safe` value must not be reused.
    hasher.update(settings.safe.to_string().as_bytes());
    // Paranoid mode requires trust for each env file, which a cache hit never checks, so an
    // entry built without it must not be reused with it. The selected categories are hashed,
    // so differing selections never share an entry.
    hasher.update(settings.paranoid.fingerprint().as_bytes());
    // Redacted values are cached only on request, so an entry built with it on must not be
    // reused with it off.
    hasher.update(settings.env_cache_redacted.to_string().as_bytes());

    // Where tools are installed: the install layout decides which directory a
    // tool's env (JAVA_HOME, PATH entries) names.
    hasher.update(settings.install_layout.as_deref().unwrap_or("").as_bytes());
    hasher.update(dirs::INSTALLS.to_string_lossy().as_bytes());
    hasher.update(dirs::INSTALL_STORE.to_string_lossy().as_bytes());
    // What `~/` in `[env]` paths expands to: `MISE_TILDE_HOME` can move it.
    hasher.update(dirs::TILDE_HOME.as_os_str().as_encoded_bytes());

    // Add any other relevant settings
    for env_file in settings.env_file.iter().flatten() {
        hasher.update(env_file.to_string_lossy().as_bytes());
        hasher.update(b"\0");
    }

    // Daemon URLs are exported in the environment, and pitchfork's variables
    // decide their scheme, host and port.
    for key in crate::daemons::urls::PROXY_ENV {
        hasher.update(format!("{key}={:?}\0", env::var_os(key)).as_bytes());
    }

    // The working directory is an input too: `env_file` names are searched from it upwards
    // and templates read `cwd`. Without it, directories that load the same config files
    // (only the global one, say) share an entry, and one directory's dotenv is applied in
    // the other.
    hasher.update(b"cwd");
    if let Some(cwd) = &*dirs::CWD {
        hasher.update(cwd.as_os_str().as_encoded_bytes());
    }
    hasher.update(b"\0");

    let hash = hasher.finalize();
    hex::encode(&hash.as_bytes()[..8]) // Short hash for debugging
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cached `default` for `Temp` must not outlive the caller setting `TEMP` on Windows.
    #[test]
    fn test_caller_values_match_names_like_the_environment() {
        let key = "Temp".to_string();
        let saved = caller_values([&key], &EnvMap::new());
        let caller = EnvMap::from_iter([("TEMP".to_string(), "shell".to_string())]);
        assert_eq!(caller_values_match(&saved, &caller), !cfg!(windows));
    }

    #[test]
    fn inherited_secrets_turn_caching_off() {
        let none = std::collections::BTreeSet::new();
        let some = std::collections::BTreeSet::from(["FOO".to_string()]);
        assert!(caching_allowed(true, &none));
        assert!(!caching_allowed(true, &some));
        assert!(!caching_allowed(false, &none));
    }

    #[test]
    fn test_cache_key_computation() {
        let config_files = vec![(PathBuf::from("/home/user/project/mise.toml"), 1234567890u64)];
        let tool_versions = vec![("node".to_string(), "20.0.0".to_string())];
        let settings_hash = "abc123";
        let base_path = "/usr/bin:/bin";

        let key1 = CachedEnv::compute_cache_key(
            &config_files,
            &tool_versions,
            settings_hash,
            base_path,
            None,
        );

        // Same inputs should produce same key
        let key2 = CachedEnv::compute_cache_key(
            &config_files,
            &tool_versions,
            settings_hash,
            base_path,
            None,
        );
        assert_eq!(key1, key2);

        // Different mtime should produce different key
        let config_files_changed =
            vec![(PathBuf::from("/home/user/project/mise.toml"), 1234567891u64)];
        let key3 = CachedEnv::compute_cache_key(
            &config_files_changed,
            &tool_versions,
            settings_hash,
            base_path,
            None,
        );
        assert_ne!(key1, key3);

        let key4 = CachedEnv::compute_cache_key(
            &config_files,
            &tool_versions,
            settings_hash,
            base_path,
            Some("/caller/man"),
        );
        assert_ne!(key1, key4);

        let key5 = CachedEnv::compute_cache_key(
            &config_files,
            &tool_versions,
            settings_hash,
            base_path,
            Some(""),
        );
        assert_ne!(key1, key5);
        assert_ne!(key4, key5);
    }

    #[test]
    fn test_encryption_roundtrip() {
        let key: [u8; 32] = rand::random();
        let data = b"hello world";

        let encrypted = encrypt_data(data, &key).unwrap();
        let decrypted = decrypt_data(&encrypted, &key).unwrap();

        assert_eq!(data.as_slice(), decrypted.as_slice());
    }

    #[test]
    fn test_generate_encryption_key() {
        let key1 = CachedEnv::generate_encryption_key();
        let key2 = CachedEnv::generate_encryption_key();

        // Keys should be different
        assert_ne!(key1, key2);

        // Keys should be valid base64
        assert!(BASE64_STANDARD.decode(&key1).is_ok());
        assert!(BASE64_STANDARD.decode(&key2).is_ok());

        // Decoded keys should be 32 bytes
        assert_eq!(BASE64_STANDARD.decode(&key1).unwrap().len(), 32);
    }
}
