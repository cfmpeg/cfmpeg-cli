//! Split local media and report segments as their signed uploads finish.

use crate::api::{
    ApiClient, IngestProgressRequest, JobIngest, SegmentUploadTarget, SegmentUploadTargetsRequest,
};
use crate::error::{CfmpegError, Result};
use crate::media_tools::ffmpeg_binary;
use crate::transfer::{
    file_name_or, put_bytes, signed_put, transfer_progress_bar, TRANSFER_IDLE_TIMEOUT,
};
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use indicatif::ProgressBar;
use reqwest::Client;
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

const MIN_CONCURRENT_SEGMENT_UPLOADS: usize = 2;
const MAX_CONCURRENT_SEGMENT_UPLOADS: usize = 8;
const MAX_SEGMENT_TARGET_BATCH_SIZE: usize = 64;

struct SegmentUploadContext<'a> {
    api: &'a ApiClient,
    client: &'a Client,
    job_id: &'a str,
    segment_dir: &'a Path,
    progress: &'a ProgressBar,
    total_bytes: u64,
}

#[derive(Default)]
struct SegmentUploadState {
    next_discovered_index: u32,
    queued_segments: VecDeque<(u32, PathBuf, SegmentUploadTarget)>,
    completed_indices: BTreeSet<u32>,
    contiguous_uploaded_count: u32,
    uploads_since_report: usize,
    last_reported_count: Option<u32>,
    uploaded_bytes: u64,
}

impl SegmentUploadState {
    fn should_report(&self, concurrency: usize) -> bool {
        // A prewarmed worker only claims the job once it can read the first segment.
        if self.contiguous_uploaded_count > 0 && self.last_reported_count.unwrap_or(0) == 0 {
            return true;
        }

        // While a gap persists, send one heartbeat per batch instead of
        // repeatedly telling the worker the same segment count.
        let threshold = if self.last_reported_count == Some(self.contiguous_uploaded_count) {
            MAX_SEGMENT_TARGET_BATCH_SIZE
        } else {
            concurrency
        };
        self.uploads_since_report >= threshold
    }

    fn record_completion(&mut self, index: u32) {
        // Keep checking in even if an early PUT is retrying. The worker
        // may only consume the gap-free prefix of successfully uploaded files.
        self.uploads_since_report += 1;
        self.completed_indices.insert(index);
        while self
            .completed_indices
            .remove(&self.contiguous_uploaded_count)
        {
            self.contiguous_uploaded_count += 1;
        }
    }
}

/// Produces local segments, uploads them through signed targets, and returns the count.
///
/// The child process and temporary segment directory are scoped to this future.
pub async fn upload_segmented_file(
    api: &ApiClient,
    client: &Client,
    file_path: &Path,
    job_id: &str,
    ingest: &JobIngest,
) -> Result<u32> {
    let segment_duration_seconds = ingest.segment_duration_seconds.ok_or_else(|| {
        CfmpegError::Protocol("segmented uploads require segment_duration_seconds".to_string())
    })?;

    if segment_duration_seconds == 0 {
        return Err(CfmpegError::Protocol(
            "segmented uploads require a positive segment duration".to_string(),
        ));
    }

    let file_size = tokio::fs::metadata(file_path).await?.len();
    let filename = file_name_or(file_path, "input");
    let progress = transfer_progress_bar("Uploading", file_size, filename.clone());

    let ffmpeg = ffmpeg_binary()?;
    let segment_dir = tempfile::Builder::new()
        .prefix("cfmpeg-segments-")
        .tempdir()?;
    let segment_template = segment_dir.path().join("segment_%06d.mp4");

    let mut segmenter = Command::new(ffmpeg);
    segmenter
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-nostdin")
        .arg("-y")
        .arg("-i")
        .arg(file_path)
        .arg("-c")
        .arg("copy")
        .arg("-map")
        .arg("0")
        .arg("-f")
        .arg("segment")
        .arg("-segment_time")
        .arg(segment_duration_seconds.to_string())
        .arg("-reset_timestamps")
        .arg("1")
        .arg(segment_template.as_os_str())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        // An interrupted upload must not leave the segmenter running.
        .kill_on_drop(true);

    let helper = wait_for_helper(segmenter.spawn()?);
    tokio::pin!(helper);
    let mut finalized = false;
    let mut state = SegmentUploadState::default();
    let context = SegmentUploadContext {
        api,
        client,
        job_id,
        segment_dir: segment_dir.path(),
        progress: &progress,
        total_bytes: file_size,
    };
    let concurrency = segment_upload_concurrency(file_size);
    let mut in_flight = FuturesUnordered::new();

    loop {
        // Keep at most one batch of signed URLs queued, even when FFmpeg
        // produces segments much faster than the connection can upload them.
        if state.queued_segments.is_empty() && in_flight.len() < concurrency {
            enqueue_ready_segments(&context, &mut state, finalized).await?;
        }
        fill_upload_window(&context, &mut state, &mut in_flight, concurrency);

        if in_flight.is_empty() {
            if finalized {
                break;
            }
            flush_ingest_progress(&context, &mut state).await?;
        }

        tokio::select! {
            result = &mut helper, if !finalized => {
                let (status, stderr) = result?;
                if !status.success() {
                    progress.abandon_with_message(filename);
                    return Err(CfmpegError::Upload {
                        filename: file_path.display().to_string(),
                        reason: if stderr.trim().is_empty() {
                            format!("segmenter exited with status {status}")
                        } else {
                            stderr.trim().to_owned()
                        },
                    });
                }
                finalized = true;
            }
            Some(completed) = in_flight.next(), if !in_flight.is_empty() => {
                record_uploaded_segment(&context, &mut state, completed?).await?;
                if (!finalized || !in_flight.is_empty() || !state.queued_segments.is_empty())
                    && state.should_report(concurrency)
                {
                    flush_ingest_progress(&context, &mut state).await?;
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(50)),
                if !finalized && in_flight.len() < concurrency => {}
        }
    }

    if state.contiguous_uploaded_count == 0 {
        return Err(CfmpegError::Upload {
            filename,
            reason: "segmenter produced no segments".into(),
        });
    }

    progress.finish_with_message(filename);

    Ok(state.contiguous_uploaded_count)
}

async fn enqueue_ready_segments(
    context: &SegmentUploadContext<'_>,
    state: &mut SegmentUploadState,
    include_last_segment: bool,
) -> Result<()> {
    let ready_segments = ready_segment_paths(
        context.segment_dir,
        state.next_discovered_index,
        include_last_segment,
        MAX_SEGMENT_TARGET_BATCH_SIZE,
    );

    if ready_segments.is_empty() {
        return Ok(());
    }

    let targets = context
        .api
        .request_segment_upload_targets(
            context.job_id,
            &SegmentUploadTargetsRequest {
                start_index: state.next_discovered_index,
                count: ready_segments.len() as u32,
            },
        )
        .await?;

    state.next_discovered_index += ready_segments.len() as u32;
    for ((index, path), target) in ready_segments.into_iter().zip(targets) {
        state.queued_segments.push_back((index, path, target));
    }

    Ok(())
}

type SegmentUploadFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(u32, PathBuf, u64)>> + 'a>>;

fn fill_upload_window<'a>(
    context: &'a SegmentUploadContext<'a>,
    state: &mut SegmentUploadState,
    in_flight: &mut FuturesUnordered<SegmentUploadFuture<'a>>,
    concurrency: usize,
) {
    while in_flight.len() < concurrency {
        let Some((index, path, target)) = state.queued_segments.pop_front() else {
            break;
        };
        let client = context.client.clone();
        in_flight.push(Box::pin(async move {
            let bytes_uploaded =
                upload_segment_file(&client, &path, &target, TRANSFER_IDLE_TIMEOUT).await?;
            Ok((index, path, bytes_uploaded))
        }));
    }
}

async fn record_uploaded_segment(
    context: &SegmentUploadContext<'_>,
    state: &mut SegmentUploadState,
    (index, path, bytes_uploaded): (u32, PathBuf, u64),
) -> Result<()> {
    state.uploaded_bytes = (state.uploaded_bytes + bytes_uploaded).min(context.total_bytes);
    context.progress.set_position(state.uploaded_bytes);
    tokio::fs::remove_file(&path).await?;
    state.record_completion(index);

    Ok(())
}

async fn flush_ingest_progress(
    context: &SegmentUploadContext<'_>,
    state: &mut SegmentUploadState,
) -> Result<()> {
    if state.uploads_since_report == 0 {
        return Ok(());
    }

    let status = context
        .api
        .report_segmented_ingest_progress(
            context.job_id,
            &IngestProgressRequest {
                uploaded_segment_count: state.contiguous_uploaded_count,
            },
        )
        .await?;
    if let Some(result) = crate::job::terminal_result(&status.status, status.error) {
        result?;
    }
    state.last_reported_count = Some(state.contiguous_uploaded_count);
    state.uploads_since_report = 0;

    Ok(())
}

fn segment_file_path(segment_dir: &Path, index: u32) -> PathBuf {
    segment_dir.join(format!("segment_{index:06}.mp4"))
}

fn ready_segment_paths(
    segment_dir: &Path,
    start_index: u32,
    include_last_segment: bool,
    limit: usize,
) -> Vec<(u32, PathBuf)> {
    let mut ready = Vec::new();
    let mut index = start_index;

    while ready.len() < limit {
        let current_path = segment_file_path(segment_dir, index);
        if !current_path.exists() {
            break;
        }

        let next_path = segment_file_path(segment_dir, index + 1);
        if !include_last_segment && !next_path.exists() {
            break;
        }

        ready.push((index, current_path));
        index += 1;
    }

    ready
}

async fn upload_segment_file(
    client: &Client,
    file_path: &Path,
    target: &SegmentUploadTarget,
    idle_timeout: std::time::Duration,
) -> Result<u64> {
    let file_size = tokio::fs::metadata(file_path).await?.len();
    put_bytes(file_path, 0, file_size, idle_timeout, || {
        signed_put(client, &target.upload_url, &target.headers, "video/mp4")
    })
    .await
    .map_err(|error| CfmpegError::Upload {
        filename: file_path.display().to_string(),
        reason: format!("segment {} failed: {error}", target.index),
    })?;

    Ok(file_size)
}

fn segment_upload_concurrency(file_size: u64) -> usize {
    if file_size >= 5 * 1024 * 1024 * 1024 {
        MAX_CONCURRENT_SEGMENT_UPLOADS
    } else if file_size >= 1024 * 1024 * 1024 {
        6
    } else if file_size >= 256 * 1024 * 1024 {
        4
    } else {
        MIN_CONCURRENT_SEGMENT_UPLOADS
    }
}

/// Drains piped diagnostics while the helper runs so a full pipe cannot block FFmpeg.
async fn wait_for_helper(mut child: Child) -> Result<(ExitStatus, String)> {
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

#[cfg(test)]
mod tests {
    use super::{ready_segment_paths, segment_upload_concurrency};

    #[tokio::test]
    async fn stalled_signed_segment_put_retries_with_identical_bytes() {
        let (url, server) =
            crate::transfer::mock_storage(vec!["", "200 OK\r\nContent-Length: 0\r\n\r\n"]).await;
        let target = super::SegmentUploadTarget {
            index: 7,
            upload_url: format!("{url}/segment/7?signature=a%2Bb"),
            headers: std::collections::HashMap::from([("x-signed".into(), "required".into())]),
        };
        let file = tempfile::NamedTempFile::new().unwrap();
        let bytes: Vec<_> = (0..=255u8)
            .cycle()
            .take(crate::transfer::STREAM_BUFFER_BYTES + 37)
            .collect();
        std::fs::write(file.path(), &bytes).unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let uploaded = super::upload_segment_file(
            &client,
            file.path(),
            &target,
            std::time::Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(uploaded, bytes.len() as u64);
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        for (headers, body) in requests {
            assert!(headers.starts_with("PUT /segment/7?signature=a%2Bb HTTP/1.1\r\n"));
            let headers = headers.to_ascii_lowercase();
            assert!(headers.contains("x-signed: required\r\n"));
            assert!(headers.contains("content-type: video/mp4\r\n"));
            assert_eq!(body, bytes);
        }
    }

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
    fn report_the_first_readable_segment_before_waiting_for_a_full_batch() {
        let mut state = super::SegmentUploadState::default();
        state.record_completion(1);
        assert!(!state.should_report(8));
        state.record_completion(0);
        assert!(state.should_report(8));
        state.last_reported_count = Some(0);
        assert!(state.should_report(8));
        state.last_reported_count = Some(2);
        assert!(!state.should_report(8));
    }

    #[test]
    fn out_of_order_uploads_keep_reporting_only_the_contiguous_prefix() {
        let mut state = super::SegmentUploadState::default();
        for index in [0, 3, 2, 4] {
            state.record_completion(index);
        }
        assert!(state.should_report(2));
        assert_eq!(state.contiguous_uploaded_count, 1);
        state.last_reported_count = Some(1);
        state.uploads_since_report = 0;
        for index in 5..68 {
            state.record_completion(index);
        }
        assert!(!state.should_report(2));
        state.record_completion(68);
        assert!(state.should_report(2));
        assert_eq!(state.contiguous_uploaded_count, 1);
        state.record_completion(1);
        assert_eq!(state.contiguous_uploaded_count, 69);
        assert!(state.completed_indices.is_empty());
    }

    #[test]
    fn scales_segment_upload_concurrency_with_file_size() {
        assert_eq!(segment_upload_concurrency(128 * 1024 * 1024), 2);
        assert_eq!(segment_upload_concurrency(512 * 1024 * 1024), 4);
        assert_eq!(segment_upload_concurrency(2 * 1024 * 1024 * 1024), 6);
        assert_eq!(segment_upload_concurrency(8 * 1024 * 1024 * 1024), 8);
    }

    #[test]
    fn detects_only_closed_segment_files_until_finalized() {
        let dir =
            std::env::temp_dir().join(format!("cfmpeg-ready-segments-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("segment_000000.mp4"), b"a").unwrap();
        std::fs::write(dir.join("segment_000001.mp4"), b"b").unwrap();
        std::fs::write(dir.join("segment_000002.mp4"), b"c").unwrap();

        let open_ready = ready_segment_paths(&dir, 0, false, 10);
        assert_eq!(
            open_ready
                .iter()
                .map(|(index, _)| *index)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );

        let final_ready = ready_segment_paths(&dir, 0, true, 10);
        assert_eq!(
            final_ready
                .iter()
                .map(|(index, _)| *index)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );

        std::fs::remove_dir_all(dir).unwrap();
    }
}
