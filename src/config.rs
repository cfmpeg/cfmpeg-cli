use crate::error::{CfmpegError, Result};
use crate::remote::{
    parse_cpu_cores, parse_memory_mb, parse_profile, parse_timeout_seconds, RemoteExecutionOptions,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const DEFAULT_API_BASE: &str = "https://cfmpeg.com/v1";
const DEFAULT_WEB_BASE: &str = "https://cfmpeg.com";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub api_key: Option<String>,
    pub api_base: String,
    /// Run local ffmpeg when remote execution is unavailable. Off by default.
    pub allow_fallback: bool,
    pub remote_profile: Option<String>,
    pub remote_cpu: Option<u16>,
    pub remote_memory_mb: Option<u32>,
    pub remote_timeout_seconds: Option<u32>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_key: None,
            api_base: DEFAULT_API_BASE.to_string(),
            allow_fallback: false,
            remote_profile: None,
            remote_cpu: None,
            remote_memory_mb: None,
            remote_timeout_seconds: None,
        }
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = Self::config_path()?;

        let contents = match std::fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default())
            }
            Err(error) => return Err(error.into()),
        };

        toml::from_str(&contents).map_err(|error| {
            CfmpegError::Config(format!("failed to parse {}: {error}", path.display()))
        })
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path()?;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let contents = toml::to_string_pretty(self)
            .map_err(|error| CfmpegError::Config(format!("failed to serialize config: {error}")))?;

        std::fs::write(path, contents)?;

        Ok(())
    }

    pub fn config_path() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("config.toml"))
    }

    pub fn require_api_key(&self) -> Result<String> {
        self.api_key().ok_or(CfmpegError::NotAuthenticated)
    }

    pub fn api_key(&self) -> Option<String> {
        option_from_env("CFMPEG_API_KEY").or_else(|| {
            self.api_key
                .as_deref()
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(str::to_owned)
        })
    }

    pub fn api_key_from_env() -> bool {
        option_from_env("CFMPEG_API_KEY").is_some()
    }

    pub fn api_base(&self) -> String {
        option_from_env("CFMPEG_API_BASE").unwrap_or_else(|| self.api_base.clone())
    }

    pub fn web_base(&self) -> String {
        option_from_env("CFMPEG_WEB_BASE").unwrap_or_else(|| derive_web_base(&self.api_base()))
    }

    pub fn dashboard_api_keys_url(&self) -> String {
        format!(
            "{}/dashboard/api-keys",
            self.web_base().trim_end_matches('/')
        )
    }

    pub fn dashboard_billing_url(&self) -> String {
        format!(
            "{}/dashboard/billing",
            self.web_base().trim_end_matches('/')
        )
    }

    /// Whether a run may fall back to local ffmpeg when remote execution is
    /// unavailable; `CFMPEG_ALLOW_FALLBACK` overrides the config file.
    pub fn allow_fallback(&self) -> Result<bool> {
        let Some(value) = option_from_env("CFMPEG_ALLOW_FALLBACK") else {
            return Ok(self.allow_fallback);
        };

        match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(CfmpegError::Config(format!(
                "invalid value for CFMPEG_ALLOW_FALLBACK: {value} (expected true or false)"
            ))),
        }
    }

    pub fn remote_execution_defaults(&self) -> Result<RemoteExecutionOptions> {
        let profile = match option_from_env("CFMPEG_REMOTE_PROFILE") {
            Some(value) => Some(parse_profile(&value)?),
            None => self
                .remote_profile
                .as_deref()
                .map(parse_profile)
                .transpose()?,
        };

        let remote = RemoteExecutionOptions {
            profile,
            cpu: option_from_env("CFMPEG_REMOTE_CPU")
                .map(|value| parse_cpu_cores(&value))
                .transpose()?
                .or(self.remote_cpu),
            memory_mb: option_from_env("CFMPEG_REMOTE_MEMORY")
                .map(|value| parse_memory_mb(&value))
                .transpose()?
                .or(self.remote_memory_mb),
            timeout_seconds: option_from_env("CFMPEG_REMOTE_TIMEOUT")
                .map(|value| parse_timeout_seconds(&value))
                .transpose()?
                .or(self.remote_timeout_seconds),
            strict_remote: false,
        };
        remote.validate_resources()?;
        Ok(remote)
    }

    fn config_dir() -> Result<PathBuf> {
        if let Some(override_dir) = option_from_env("CFMPEG_CONFIG_DIR") {
            return Ok(PathBuf::from(override_dir));
        }

        let base = dirs::config_dir().ok_or_else(|| {
            CfmpegError::Config("unable to determine the system config directory".to_string())
        })?;

        Ok(base.join("cfmpeg"))
    }
}

fn derive_web_base(api_base: &str) -> String {
    let trimmed = api_base.trim_end_matches('/');
    let without_version = trimmed
        .strip_suffix("/api/v1")
        .or_else(|| trimmed.strip_suffix("/v1"))
        .unwrap_or(trimmed);

    if let Some(rest) = without_version.strip_prefix("https://api.") {
        return format!("https://{rest}");
    }

    if let Some(rest) = without_version.strip_prefix("http://api.") {
        return format!("http://{rest}");
    }

    if without_version.contains("://") {
        return without_version.to_string();
    }

    DEFAULT_WEB_BASE.to_string()
}

fn option_from_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{derive_web_base, Config};
    use uuid::Uuid;

    fn unique_config_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("cfmpeg-config-{}", Uuid::new_v4()))
    }

    #[test]
    fn api_key_prefers_environment_override() {
        let config = Config {
            api_key: Some("config-key".to_string()),
            ..Config::default()
        };

        unsafe {
            std::env::set_var("CFMPEG_API_KEY", "env-key");
        }

        assert_eq!(config.api_key().as_deref(), Some("env-key"));

        unsafe {
            std::env::remove_var("CFMPEG_API_KEY");
        }
    }

    #[test]
    fn fallback_is_off_by_default_and_ignores_the_retired_local_fallback_key() {
        let config: Config =
            toml::from_str("local_fallback = true\n").expect("old config should still parse");

        assert!(!Config::default().allow_fallback);
        assert!(!config.allow_fallback);
    }

    #[test]
    fn allow_fallback_reads_config_key_and_environment_override() {
        let enabled: Config = toml::from_str("allow_fallback = true\n").expect("config");
        assert!(enabled.allow_fallback().expect("config value"));

        unsafe {
            std::env::set_var("CFMPEG_ALLOW_FALLBACK", "0");
        }
        let overridden = enabled.allow_fallback();
        unsafe {
            std::env::set_var("CFMPEG_ALLOW_FALLBACK", "yes");
        }
        let from_env = Config::default().allow_fallback();
        unsafe {
            std::env::set_var("CFMPEG_ALLOW_FALLBACK", "maybe");
        }
        let invalid = Config::default().allow_fallback();
        unsafe {
            std::env::remove_var("CFMPEG_ALLOW_FALLBACK");
        }

        assert!(!overridden.expect("env override"));
        assert!(from_env.expect("env value"));
        assert!(invalid
            .expect_err("invalid env value")
            .to_string()
            .contains("CFMPEG_ALLOW_FALLBACK"));
    }

    #[test]
    fn config_path_uses_override_directory() {
        let config_dir = unique_config_dir();

        unsafe {
            std::env::set_var("CFMPEG_CONFIG_DIR", &config_dir);
        }

        let path = Config::config_path().expect("config path");

        assert_eq!(path, config_dir.join("config.toml"));

        unsafe {
            std::env::remove_var("CFMPEG_CONFIG_DIR");
        }
    }

    #[test]
    fn web_base_defaults_to_public_site_for_default_api_base() {
        let config = Config::default();

        assert_eq!(config.web_base(), "https://cfmpeg.com");
        assert_eq!(
            config.dashboard_api_keys_url(),
            "https://cfmpeg.com/dashboard/api-keys"
        );
    }

    #[test]
    fn web_base_uses_local_api_origin_when_overridden() {
        let config = Config {
            api_base: "http://127.0.0.1:8000/v1".to_string(),
            ..Config::default()
        };

        assert_eq!(config.web_base(), "http://127.0.0.1:8000");
        assert_eq!(
            config.dashboard_billing_url(),
            "http://127.0.0.1:8000/dashboard/billing"
        );
    }

    #[test]
    fn derives_web_base_from_api_v1_prefix() {
        assert_eq!(
            derive_web_base("https://example.test/api/v1"),
            "https://example.test"
        );
    }

    #[test]
    fn remote_execution_defaults_merge_config_values() {
        let config = Config {
            remote_profile: Some("balanced".to_string()),
            remote_cpu: Some(4),
            remote_memory_mb: Some(8192),
            remote_timeout_seconds: Some(1800),
            ..Config::default()
        };

        let remote = config
            .remote_execution_defaults()
            .expect("remote execution defaults");

        assert_eq!(remote.profile.as_deref(), Some("balanced"));
        assert_eq!(remote.cpu, Some(4));
        assert_eq!(remote.memory_mb, Some(8192));
        assert_eq!(remote.timeout_seconds, Some(1800));
    }

    #[test]
    fn remote_execution_defaults_rejects_legacy_gpu_profile() {
        let config = Config {
            remote_profile: Some("gpu".to_string()),
            ..Config::default()
        };

        let error = config
            .remote_execution_defaults()
            .expect_err("gpu profile should be rejected");

        assert!(error
            .to_string()
            .contains("GPU execution is not currently available"));
    }
}
