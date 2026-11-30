//! Remote job lifetime, cancellation, and progress reporting.

use crate::api::{ApiClient, JobOutputResponse, JobProgress, JobState, ProgressEvent};
use crate::error::{CfmpegError, Result};
use crate::interrupt::Interrupts;
use console::style;
use futures::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::Client;
use reqwest_eventsource::{Event, EventSource};
use std::cell::Cell;
use std::future::Future;
use std::time::Duration;

pub const DEFAULT_JOB_TIMEOUT_SECS: u64 = 3600;
const POLL_BACKOFF_MS: [u64; 5] = [200, 400, 800, 1500, 2000];
const MAX_TRANSIENT_POLL_ERRORS: u8 = 30;

/// Runs the client side of a remote job and cancels the job on the server when
/// cfmpeg gives up on it before it has finished: on an interrupt, when the
/// wait times out, and on any other client-side failure such as a failed
/// upload or a status poll that keeps failing.
///
/// A job that has ended on the server is left alone: `work` sets `completed`
/// once the job has completed, and a job that failed or was cancelled remotely
/// is reported as [`CfmpegError::JobFailed`].
///
/// `work` is dropped before the job is cancelled, which removes partial
/// downloads and stops helper processes.
pub async fn run_remote_work<T>(
    api: &ApiClient,
    job_id: &str,
    interrupts: &mut Interrupts,
    completed: &Cell<bool>,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let outcome = {
        tokio::pin!(work);

        tokio::select! {
            result = &mut work => result,
            interrupt = interrupts.next() => Err(CfmpegError::Interrupted(interrupt)),
        }
    };

    let still_running = match &outcome {
        Ok(_) | Err(CfmpegError::JobFailed(_)) => false,
        Err(_) => !completed.get(),
    };
    if still_running {
        cancel_remote_job(api, job_id, interrupts).await;
    }

    outcome
}

/// Downloads batches while monitoring the job and gives remote completion errors priority.
pub async fn wait_with_progressive_download(
    completion: impl Future<Output = Result<()>>,
    download: impl Future<Output = Result<()>>,
) -> Result<()> {
    tokio::pin!(download, completion);

    tokio::select! {
        completed = &mut completion => {
            completed?;
            download.await
        }
        downloaded = &mut download => {
            completion.await?;
            downloaded
        }
    }
}

/// Asks the server to cancel `job_id` and reports the outcome in one line on
/// stderr. A second interrupt gives up on the request.
pub async fn cancel_remote_job(api: &ApiClient, job_id: &str, interrupts: &mut Interrupts) {
    let warning = style("warning:").yellow().bold();
    let manually = format!("cancel it with `cfmpeg cancel {job_id}`");

    let notice = tokio::select! {
        result = api.cancel_job(job_id) => match result {
            Ok(_) => format!("{} cancelled remote job {job_id}", style("->").cyan()),
            // The server answers 409 for a job that has already finished.
            Err(CfmpegError::Api { status: 409, message, .. }) => format!(
                "{} remote job {job_id} had already finished; nothing to cancel ({message})",
                style("->").cyan()
            ),
            Err(error) => {
                format!("{warning} could not cancel remote job {job_id} ({error}); {manually}")
            }
        },
        _ = interrupts.next() => format!(
            "{warning} interrupted before remote job {job_id} was cancelled; {manually}"
        ),
    };

    eprintln!("  {notice}");
}

fn terminal_result(state: &JobState, error: Option<String>) -> Option<Result<()>> {
    match state {
        JobState::Completed => Some(Ok(())),
        JobState::Failed => Some(Err(CfmpegError::JobFailed(
            error.unwrap_or_else(|| "remote job failed".to_string()),
        ))),
        JobState::Cancelled => Some(Err(CfmpegError::JobFailed(
            error.unwrap_or_else(|| "remote job was cancelled".to_string()),
        ))),
        _ => None,
    }
}

pub async fn wait_for_completion(
    api: &ApiClient,
    http_client: &Client,
    job_id: &str,
    timeout_seconds: u64,
) -> Result<Option<JobOutputResponse>> {
    let progress = ProgressBar::new(100);
    progress.set_style(
        ProgressStyle::with_template("  Encoding {bar:40.yellow/blue} {pos:>3}% {msg}")
            .expect("progress template")
            .progress_chars("##-"),
    );
    progress.set_message("starting");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_seconds);

    if api.should_stream_progress() {
        if let Some(result) = stream_progress(
            api,
            http_client,
            job_id,
            &progress,
            deadline,
            timeout_seconds,
        )
        .await
        {
            if result.is_ok() {
                progress.finish_with_message("done");
            }
            return result;
        }
    }

    poll_progress(api, job_id, &progress, deadline, timeout_seconds).await
}

fn should_retry_poll_error(error: &CfmpegError) -> bool {
    match error {
        CfmpegError::Http(_) | CfmpegError::ApiUnreachable(_) => true,
        CfmpegError::Api { status, .. } => *status == 429 || *status >= 500,
        _ => false,
    }
}

async fn stream_progress(
    api: &ApiClient,
    http_client: &Client,
    job_id: &str,
    progress: &ProgressBar,
    deadline: tokio::time::Instant,
    timeout_seconds: u64,
) -> Option<Result<Option<JobOutputResponse>>> {
    let request = api.progress_request(http_client, job_id);
    let mut events = EventSource::new(request).ok()?;

    loop {
        if tokio::time::Instant::now() > deadline {
            return Some(Err(CfmpegError::JobTimeout(timeout_seconds)));
        }

        match tokio::time::timeout_at(deadline, events.next()).await {
            Err(_) => return Some(Err(CfmpegError::JobTimeout(timeout_seconds))),
            Ok(Some(Ok(Event::Message(message)))) => {
                if let Ok(event) = serde_json::from_str::<ProgressEvent>(&message.data) {
                    update_progress_bar(progress, &event.progress);

                    if let Some(result) = terminal_result(&event.status, event.error) {
                        return Some(result.map(|()| event.output));
                    }
                }
            }
            Ok(Some(Ok(Event::Open))) => {}
            Ok(Some(Err(_))) | Ok(None) => return None,
        }
    }
}

async fn poll_progress(
    api: &ApiClient,
    job_id: &str,
    progress: &ProgressBar,
    deadline: tokio::time::Instant,
    timeout_seconds: u64,
) -> Result<Option<JobOutputResponse>> {
    let mut transient_errors = 0u8;
    let mut poll_attempt: usize = 0;

    loop {
        if tokio::time::Instant::now() > deadline {
            return Err(CfmpegError::JobTimeout(timeout_seconds));
        }

        let delay =
            Duration::from_millis(POLL_BACKOFF_MS[poll_attempt.min(POLL_BACKOFF_MS.len() - 1)]);
        poll_attempt = poll_attempt.saturating_add(1);

        let status = match api.get_job_status_with_output(job_id).await {
            Ok(status) => {
                transient_errors = 0;
                status
            }
            Err(error) if should_retry_poll_error(&error) => {
                transient_errors = transient_errors.saturating_add(1);

                if transient_errors >= MAX_TRANSIENT_POLL_ERRORS {
                    return Err(error);
                }

                progress.set_message(format!(
                    "retrying status ({transient_errors}/{MAX_TRANSIENT_POLL_ERRORS})"
                ));
                tokio::time::sleep(delay).await;
                continue;
            }
            Err(error) => return Err(error),
        };

        if let Some(result) = terminal_result(&status.status, status.error) {
            if result.is_ok() {
                progress.set_position(100);
            }
            return result.map(|()| status.output);
        }

        if let Some(job_progress) = status.progress.as_ref() {
            update_progress_bar(progress, job_progress);
        }

        tokio::time::sleep(delay).await;
    }
}

fn update_progress_bar(progress: &ProgressBar, job_progress: &JobProgress) {
    if let Some(percent) = job_progress.percent {
        progress.set_position(percent.clamp(0.0, 100.0).round() as u64);
    }

    let mut parts = Vec::new();

    if let Some(frame) = job_progress.frame {
        parts.push(format!("frame={frame}"));
    }
    if let Some(fps) = job_progress.fps {
        parts.push(format!("fps={fps:.1}"));
    }
    if let Some(time) = job_progress.time.as_deref() {
        parts.push(format!("time={time}"));
    }
    if let Some(detail) = job_progress.detail.as_deref() {
        parts.push(format!("activity={detail}"));
    } else if let Some(stage) = job_progress.stage.as_deref() {
        parts.push(format!("activity={}", stage.replace('_', " ")));
    }
    if let Some(speed) = job_progress.speed.as_deref() {
        parts.push(format!("speed={speed}"));
    }
    if let Some(size_kb) = job_progress.size_kb {
        parts.push(format!("size={}KiB", size_kb));
    }

    if !parts.is_empty() {
        progress.set_message(parts.join(" "));
    }
}

#[cfg(test)]
mod tests {
    use super::{should_retry_poll_error, terminal_result, wait_with_progressive_download};
    use crate::api::JobState;
    use crate::error::CfmpegError;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn early_batch_download_failure_waits_for_the_remote_result() {
        for job_failed in [false, true] {
            let (transfer_finished, wait_for_transfer) = oneshot::channel();
            let download = async {
                transfer_finished.send(()).expect("signal transfer result");
                Err(CfmpegError::Protocol("listing unavailable".to_string()))
            };
            let completion = async {
                wait_for_transfer.await.expect("wait for transfer result");
                if job_failed {
                    Err(CfmpegError::JobFailed("encode failed".to_string()))
                } else {
                    Ok(())
                }
            };

            let error = wait_with_progressive_download(completion, download)
                .await
                .expect_err("either the encode or the transfer failed");

            match (job_failed, error) {
                (true, CfmpegError::JobFailed(message)) => assert_eq!(message, "encode failed"),
                (false, CfmpegError::Protocol(message)) => {
                    assert_eq!(message, "listing unavailable")
                }
                (_, other) => panic!("unexpected error: {other}"),
            }
        }
    }

    #[tokio::test]
    async fn completed_job_waits_for_the_remaining_download() {
        let (job_finished, wait_for_job) = oneshot::channel();
        let completion = async {
            job_finished.send(()).expect("signal job result");
            Ok(())
        };
        let download = async {
            wait_for_job.await.expect("wait for job result");
            Err(CfmpegError::Protocol(
                "final listing unavailable".to_string(),
            ))
        };

        assert!(matches!(
            wait_with_progressive_download(completion, download).await,
            Err(CfmpegError::Protocol(message)) if message == "final listing unavailable"
        ));
    }

    fn failure_message(state: JobState, error: Option<&str>) -> String {
        match terminal_result(&state, error.map(str::to_string)) {
            Some(Err(CfmpegError::JobFailed(message))) => message,
            _ => panic!("{state:?} should produce a failed terminal result"),
        }
    }

    #[test]
    fn uses_reported_failure_error_message() {
        assert_eq!(
            failure_message(JobState::Failed, Some("ffmpeg failed: no such filter")),
            "ffmpeg failed: no such filter"
        );
    }

    #[test]
    fn falls_back_to_generic_cancelled_message() {
        assert_eq!(
            failure_message(JobState::Cancelled, None),
            "remote job was cancelled"
        );
    }

    #[test]
    fn uses_cancelled_error_message_when_present() {
        assert_eq!(
            failure_message(JobState::Cancelled, Some("job cancelled by user")),
            "job cancelled by user"
        );
    }

    #[test]
    fn retries_transient_poll_errors() {
        let error = CfmpegError::Api {
            status: 503,
            code: None,
            message: "upstream unavailable".to_string(),
        };

        assert!(should_retry_poll_error(&error));
    }

    #[test]
    fn does_not_retry_terminal_poll_errors() {
        let error = CfmpegError::Api {
            status: 404,
            code: None,
            message: "missing".to_string(),
        };

        assert!(!should_retry_poll_error(&error));
    }
}
