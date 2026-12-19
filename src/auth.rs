use crate::config::Config;
use crate::error::{CfmpegError, Result};
use crate::report;
use std::io::{self, Write};

pub async fn login(config: &mut Config) -> Result<()> {
    let api_key_url = config.dashboard_api_keys_url();

    // Login needs a visible prompt before it can read and save a key.
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "Open this page to create an API key:\n  {api_key_url}\n"
    )?;

    if let Err(error) = open::that(&api_key_url) {
        eprintln!("warning: failed to open browser automatically: {error}");
    }

    write!(out, "Paste API key: ")?;
    out.flush()?;
    drop(out);

    let mut api_key = String::new();
    io::stdin().read_line(&mut api_key)?;

    let api_key = api_key.trim().to_string();
    if api_key.is_empty() {
        return Err(CfmpegError::Config("no API key provided".to_string()));
    }

    config.api_key = Some(api_key);
    config.save()?;

    let path = Config::config_path()?;
    report(|out| writeln!(out, "\nSaved API key to {}", path.display()))
}

pub fn status(config: &Config) -> Result<()> {
    report(|out| {
        match config.api_key() {
            Some(api_key) => {
                let source = if Config::api_key_from_env() {
                    "environment"
                } else {
                    "config"
                };
                writeln!(out, "Authenticated via {source}: {}", mask_secret(&api_key))?;
            }
            None => writeln!(out, "Not authenticated.")?,
        }
        writeln!(out, "API base: {}", config.api_base())
    })
}

pub fn logout(config: &mut Config) -> Result<()> {
    config.api_key = None;
    config.save()?;
    let path = Config::config_path()?;
    report(|out| {
        writeln!(out, "Removed saved API key from {}", path.display())?;
        if Config::api_key_from_env() {
            writeln!(out, "CFMPEG_API_KEY is still set in the environment.")?;
        }
        Ok(())
    })
}

pub fn mask_secret(secret: &str) -> String {
    let length = secret.chars().count();
    if length <= 8 {
        return "*".repeat(length);
    }

    let start: String = secret.chars().take(4).collect();
    let end: String = secret.chars().skip(length - 4).collect();
    format!("{start}...{end}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn masks_by_character_even_for_non_ascii_input() {
        assert_eq!(super::mask_secret("aé👋"), "***");
        assert_eq!(super::mask_secret("abc🙂12345🙂def"), "abc🙂...🙂def");
        assert_eq!(super::mask_secret("abcd1234efgh"), "abcd...efgh");
    }
}
