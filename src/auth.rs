use crate::config::Config;
use crate::error::{CfmpegError, Result};
use std::io::{self, Write};

pub async fn login(config: &mut Config) -> Result<()> {
    let api_key_url = config.dashboard_api_keys_url();

    println!("Open this page to create an API key:");
    println!("  {api_key_url}");
    println!();

    if let Err(error) = open::that(&api_key_url) {
        eprintln!("warning: failed to open browser automatically: {error}");
    }

    print!("Paste API key: ");
    io::stdout().flush()?;

    let mut api_key = String::new();
    io::stdin().read_line(&mut api_key)?;

    let api_key = api_key.trim().to_string();
    if api_key.is_empty() {
        return Err(CfmpegError::Config("no API key provided".to_string()));
    }

    config.api_key = Some(api_key);
    config.save()?;

    println!();
    println!("Saved API key to {}", Config::config_path()?.display());

    Ok(())
}

pub fn status(config: &Config) {
    match config.api_key() {
        Some(api_key) => {
            let source = if Config::api_key_from_env() {
                "environment"
            } else {
                "config"
            };

            println!("Authenticated via {source}: {}", mask_secret(&api_key));
        }
        None => println!("Not authenticated."),
    }

    println!("API base: {}", config.api_base());
}

pub fn logout(config: &mut Config) -> Result<()> {
    config.api_key = None;
    config.save()?;

    println!(
        "Removed saved API key from {}",
        Config::config_path()?.display()
    );

    if Config::api_key_from_env() {
        println!("CFMPEG_API_KEY is still set in the environment.");
    }

    Ok(())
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
