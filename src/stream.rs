use crate::api::{error_from_response, JobIngest, StreamStrategy};
use crate::error::{CfmpegError, Result};
use crate::media_tools;
use reqwest::header::CONTENT_TYPE;
use reqwest::Client;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio_util::io::ReaderStream;

pub async fn stream_input(client: &Client, ingest: &JobIngest, input_path: &Path) -> Result<()> {
    let stream_url = ingest.stream_url.as_deref().ok_or_else(|| {
        CfmpegError::Protocol("direct stream jobs require a stream_url".to_string())
    })?;
    let claim_url = ingest.claim_url.as_deref().ok_or_else(|| {
        CfmpegError::Protocol("direct stream jobs require a claim_url".to_string())
    })?;
    let input_format = ingest.input_format.as_deref().ok_or_else(|| {
        CfmpegError::Protocol("direct stream jobs require an input_format".to_string())
    })?;
    let stream_strategy = ingest.stream_strategy.ok_or_else(|| {
        CfmpegError::Protocol("direct stream jobs require a stream_strategy".to_string())
    })?;

    let content_type = stream_content_type(input_format);

    match stream_strategy {
        StreamStrategy::Passthrough => {
            let file = tokio::fs::File::open(input_path).await?;
            let body = reqwest::Body::wrap_stream(ReaderStream::with_capacity(
                file,
                crate::transfer::STREAM_BUFFER_BYTES,
            ));

            handle_stream_response(client, stream_url, claim_url, content_type, body).await
        }
        StreamStrategy::CopyRemux => {
            let ffmpeg_binary = media_tools::ffmpeg_binary()?;
            let mut child = Command::new(ffmpeg_binary)
                .arg("-hide_banner")
                .arg("-loglevel")
                .arg("error")
                .arg("-i")
                .arg(input_path)
                .arg("-c")
                .arg("copy")
                .arg("-f")
                .arg(input_format)
                .arg("pipe:1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                // An interrupted upload must not leave the remux running.
                .kill_on_drop(true)
                .spawn()?;

            let stdout = child.stdout.take().expect("remux stdout is piped");
            let body = reqwest::Body::wrap_stream(ReaderStream::with_capacity(
                stdout,
                crate::transfer::STREAM_BUFFER_BYTES,
            ));
            // Dropping the child on a rejected request also stops a blocked remux.
            let ((), (status, stderr_output)) = tokio::try_join!(
                handle_stream_response(client, stream_url, claim_url, content_type, body),
                wait_for_helper(child),
            )?;

            if !status.success() {
                let detail = stderr_output
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .map(str::trim)
                    .unwrap_or("ffmpeg remux failed");

                return Err(CfmpegError::Upload {
                    filename: input_path.display().to_string(),
                    reason: format!("local remux failed before upload completed: {detail}"),
                });
            }

            Ok(())
        }
        StreamStrategy::Unknown => Err(CfmpegError::Protocol(
            "unsupported direct stream strategy".to_string(),
        )),
    }
}

/// Drains piped diagnostics while the helper runs so a full pipe cannot block FFmpeg.
pub(crate) async fn wait_for_helper(mut child: Child) -> Result<(ExitStatus, String)> {
    let stderr = child.stderr.take().expect("helper stderr is piped");
    Ok(tokio::try_join!(child.wait(), stderr_tail(stderr))?)
}

async fn stderr_tail(mut stderr: impl AsyncRead + Unpin) -> std::io::Result<String> {
    const LIMIT: usize = 8192;
    let mut tail = Vec::with_capacity(2 * LIMIT);
    let mut chunk = [0; LIMIT];
    loop {
        let len = stderr.read(&mut chunk).await?;
        if len == 0 {
            let start = tail.len().saturating_sub(LIMIT);
            return Ok(String::from_utf8_lossy(&tail[start..]).into_owned());
        }
        if tail.len() + len > 2 * LIMIT {
            tail.drain(..tail.len() - LIMIT);
        }
        tail.extend_from_slice(&chunk[..len]);
    }
}

async fn handle_stream_response(
    client: &Client,
    stream_url: &str,
    claim_url: &str,
    content_type: &str,
    body: reqwest::Body,
) -> Result<()> {
    let response = client
        .post(stream_url)
        .header("X-Cfmpeg-Claim-Url", claim_url)
        .header(CONTENT_TYPE, content_type)
        .body(body)
        .send()
        .await?;

    if response.status().is_success() {
        return Ok(());
    }

    Err(error_from_response(response).await)
}

fn stream_content_type(input_format: &str) -> &str {
    match input_format {
        "mpegts" => "video/mp2t",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::stream_content_type;

    #[cfg(unix)]
    #[tokio::test]
    async fn drains_more_than_a_pipe_of_diagnostics_and_keeps_the_tail() {
        use std::process::Stdio;
        use std::time::Duration;
        let child = tokio::process::Command::new("sh")
            .args([
                "-c",
                "head -c 1048576 /dev/zero >&2; echo last-error >&2; exit 1",
            ])
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (status, detail) =
            tokio::time::timeout(Duration::from_secs(5), super::wait_for_helper(child))
                .await
                .expect("stderr pipe blocked the helper")
                .unwrap();
        assert!(!status.success());
        assert!(detail.ends_with("last-error\n"));
        assert!(detail.len() < 1048576);
    }

    #[test]
    fn uses_mpegts_content_type_for_streamed_ts_inputs() {
        assert_eq!(stream_content_type("mpegts"), "video/mp2t");
    }

    #[test]
    fn falls_back_to_octet_stream_for_unknown_formats() {
        assert_eq!(stream_content_type("unknown"), "application/octet-stream");
    }
}
