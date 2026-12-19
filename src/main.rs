mod api;
mod auth;
mod cli;
mod config;
mod download;
mod encode;
mod error;
mod fallback;
mod ffmpeg_options;
mod interrupt;
mod job;
mod job_download;
mod local_output;
mod local_references;
mod media_tools;
mod output_support;
mod parser;
mod remote;
mod segmented_upload;
mod stream;
mod transfer;
mod upload;

use crate::api::{ApiClient, UsageResponse};
use crate::cli::{AuthAction, Command, ConfigAction};
use crate::config::Config;
use crate::error::{CfmpegError, Result};
use console::style;
use serde::Serialize;
use std::io::{self, Write};
use std::process;

#[tokio::main]
async fn main() {
    let exit_code = match run().await {
        Ok(exit_code) => exit_code,
        Err(error) => {
            // An interrupt has been reported already, when the remote job was
            // cancelled.
            if !matches!(error, CfmpegError::Interrupted(_)) {
                eprintln!("  {} {}", style("error:").red().bold(), error);
            }
            error.exit_code()
        }
    };

    process::exit(exit_code);
}

/// A reader such as `head` may stop early. Only suppress broken pipes from
/// writing the report itself, never from the operation being reported.
fn report(write: impl FnOnce(&mut io::StdoutLock<'_>) -> io::Result<()>) -> Result<()> {
    let mut out = io::stdout().lock();
    match write(&mut out).and_then(|()| out.flush()) {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result.map_err(CfmpegError::Io),
    }
}

/// Runs the command line and returns the process exit code.
async fn run() -> Result<i32> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();

    match cli::parse_args(raw_args)? {
        Command::Auth(action) => {
            let mut config = Config::load()?;

            match action {
                AuthAction::Login => auth::login(&mut config).await?,
                AuthAction::Logout => auth::logout(&mut config)?,
                AuthAction::Status => auth::status(&config)?,
            }
        }
        Command::Cancel { job_id } => cancel_job(&job_id).await?,
        Command::Config(action) => handle_config_command(action)?,
        Command::Download {
            job_id,
            paths,
            overwrite,
        } => {
            let outputs = job_download::run(&job_id, &paths, overwrite).await?;
            eprintln!();
            local_output::print_completion(&outputs);
        }
        Command::Encode {
            ffmpeg_args,
            force_local,
            no_download,
            allow_segmented_upload,
            allow_fallback,
            remote,
        } => {
            return encode::run(
                &ffmpeg_args,
                encode::EncodeOptions {
                    force_local,
                    no_download,
                    allow_segmented_upload,
                    allow_fallback,
                    remote,
                },
            )
            .await;
        }
        Command::Help {
            topic,
            exit_success,
        } => {
            report(|out| write!(out, "{}", cli::help_text(topic)))?;
            if !exit_success {
                return Err(CfmpegError::ParseError(
                    "no command or ffmpeg arguments provided".to_string(),
                ));
            }
        }
        Command::Usage => show_usage().await?,
        Command::Version => show_version()?,
    }

    Ok(0)
}

async fn cancel_job(job_id: &str) -> Result<()> {
    let config = Config::load()?;
    let api = ApiClient::from_config(&config)?;
    let status = api.cancel_job(job_id).await?;

    report(|out| {
        writeln!(
            out,
            "{} {}",
            style("cancelled").yellow().bold(),
            status.job_id
        )
    })
}

fn handle_config_command(action: Option<ConfigAction>) -> Result<()> {
    match action {
        None | Some(ConfigAction::Path) => {
            let path = Config::config_path()?;
            report(|out| writeln!(out, "{}", path.display()))
        }
        Some(ConfigAction::Edit) => {
            let path = Config::config_path()?;
            if !path.exists() {
                Config::default().save()?;
            }

            let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
            let status = std::process::Command::new(&editor).arg(&path).status()?;

            if status.success() {
                Ok(())
            } else {
                Err(CfmpegError::Config(format!(
                    "{editor} exited with status {}",
                    status
                        .code()
                        .map_or_else(|| "unknown".to_string(), |code| code.to_string())
                )))
            }
        }
        Some(ConfigAction::Show) => {
            let config = Config::load()?;
            let remote = config.remote_execution_defaults()?;
            let display_config = DisplayConfig {
                api_key: config.api_key().map(|value| auth::mask_secret(&value)),
                api_base: config.api_base(),
                allow_fallback: config.allow_fallback()?,
                remote_profile: remote.profile,
                remote_cpu: remote.cpu,
                remote_memory_mb: remote.memory_mb,
                remote_timeout_seconds: remote.timeout_seconds,
            };

            let contents = toml::to_string_pretty(&display_config).map_err(|error| {
                CfmpegError::Config(format!("failed to render config: {error}"))
            })?;
            report(|out| writeln!(out, "{contents}"))
        }
    }
}

async fn show_usage() -> Result<()> {
    let config = Config::load()?;
    let api = ApiClient::from_config(&config)?;
    let usage = api.get_usage().await?;

    report(|out| {
        for line in format_usage_report(&usage) {
            writeln!(out, "{line}")?;
        }
        Ok(())
    })
}

fn format_usage_report(usage: &UsageResponse) -> Vec<String> {
    vec![
        "Current billing period".to_string(),
        format!("  {} to {}", usage.period_start, usage.period_end),
        format!("  CPU encoding: {:.1} minutes", usage.cpu_minutes),
        format!("  Total jobs:   {}", usage.jobs_count),
        format!(
            "  Balance:      {}",
            format_money_from_millicents(usage.balance_millicents, &usage.currency)
        ),
        format!(
            "  Total cost:   {}",
            format_money_from_millicents(usage.total_cost_millicents, &usage.currency)
        ),
    ]
}

fn show_version() -> Result<()> {
    report(|out| {
        writeln!(out, "cfmpeg {}", env!("CARGO_PKG_VERSION"))?;
        if let Ok(config) = Config::load() {
            writeln!(out, "api base {}", config.api_base())?;
        }
        Ok(())
    })
}

fn format_money_from_millicents(value: i64, currency: &str) -> String {
    let sign = if value < 0 { "-" } else { "" };
    let absolute = value.abs();
    let dollars = absolute / 100_000;
    let fractional = absolute % 100_000;

    format!(
        "{sign}{}{:01}.{:05}",
        currency_symbol(currency),
        dollars,
        fractional
    )
}

fn currency_symbol(currency: &str) -> &str {
    match currency.to_ascii_lowercase().as_str() {
        "usd" => "$",
        _ => "",
    }
}

#[derive(Serialize)]
struct DisplayConfig {
    api_key: Option<String>,
    api_base: String,
    allow_fallback: bool,
    remote_profile: Option<String>,
    remote_cpu: Option<u16>,
    remote_memory_mb: Option<u32>,
    remote_timeout_seconds: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::{format_money_from_millicents, format_usage_report};
    use crate::api::UsageResponse;

    #[test]
    fn stdout_errors_other_than_broken_pipes_are_reported() {
        let error =
            super::report(|_| Err(std::io::ErrorKind::PermissionDenied.into())).unwrap_err();
        assert!(matches!(error, crate::error::CfmpegError::Io(error)
            if error.kind() == std::io::ErrorKind::PermissionDenied));
    }

    #[test]
    fn formats_millicent_balances() {
        assert_eq!(format_money_from_millicents(9_833, "usd"), "$0.09833");
        assert_eq!(format_money_from_millicents(-167, "usd"), "-$0.00167");
    }

    #[test]
    fn formats_usage_total_cost_from_millicents() {
        let usage = UsageResponse {
            period_start: "2026-06-01".to_string(),
            period_end: "2026-06-30".to_string(),
            cpu_minutes: 0.5,
            total_cost_millicents: 369,
            jobs_count: 3,
            balance_millicents: 4_698_347,
            currency: "usd".to_string(),
        };

        let report = format_usage_report(&usage);

        assert!(report.contains(&"  Total cost:   $0.00369".to_string()));
        assert!(report.contains(&"  Balance:      $46.98347".to_string()));
    }
}
