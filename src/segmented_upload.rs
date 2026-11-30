//! Split local media and report segments as their signed uploads finish.

use crate::api::{
    ApiClient, IngestProgressRequest, JobIngest, SegmentUploadTarget, SegmentUploadTargetsRequest,
};
use crate::error::{CfmpegError, Result};
use crate::media_tools::ffmpeg_binary;
use crate::transfer::{file_name_or, retry_with_backoff, signed_put, transfer_progress_bar};
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use indicatif::ProgressBar;
use reqwest::header::CONTENT_LENGTH;
use reqwest::Client;
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;
use tokio_util::io::ReaderStream;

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
    last_reported_count: u32,
    uploaded_bytes: u64,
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
    })? as usize;

    if segment_duration_seconds == 0 {
        return Err(CfmpegError::Protocol(
            "segmented uploads require a positive segment duration".to_string(),
        ));
    }

    let file_size = std::fs::metadata(file_path)?.len();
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

    let mut child = segmenter.spawn()?;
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
        enqueue_ready_segments(&context, &mut state, false).await?;
        fill_upload_window(&context, &mut state, &mut in_flight, concurrency);

        if child.try_wait()?.is_some() {
            break;
        }

        if in_flight.is_empty() {
            flush_ingest_progress(&context, &mut state, false).await?;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            continue;
        }

        tokio::select! {
            Some(completed) = in_flight.next() => {
                record_uploaded_segment(&context, &mut state, completed?).await?;
                if state.contiguous_uploaded_count >= state.last_reported_count + concurrency as u32 {
                    flush_ingest_progress(&context, &mut state, false).await?;
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
        }
    }

    let output = child.wait_with_output().await?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        progress.abandon_with_message(filename);
        return Err(CfmpegError::Upload {
            filename: file_path.display().to_string(),
            reason: if detail.is_empty() {
                format!("segmenter exited with status {}", output.status)
            } else {
                detail
            },
        });
    }

    loop {
        enqueue_ready_segments(&context, &mut state, true).await?;
        fill_upload_window(&context, &mut state, &mut in_flight, concurrency);

        let Some(completed) = in_flight.next().await else {
            break;
        };
        record_uploaded_segment(&context, &mut state, completed?).await?;
        if (!in_flight.is_empty() || !state.queued_segments.is_empty())
            && state.contiguous_uploaded_count >= state.last_reported_count + concurrency as u32
        {
            flush_ingest_progress(&context, &mut state, false).await?;
        }
    }

    progress.finish_with_message(filename);

    Ok(state.contiguous_uploaded_count)
}

async fn enqueue_ready_segments(
    context: &SegmentUploadContext<'_>,
    state: &mut SegmentUploadState,
    include_last_segment: bool,
) -> Result<()> {
    loop {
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

        if targets.len() != ready_segments.len() {
            return Err(CfmpegError::Protocol(format!(
                "segment target batch returned {} targets for {} ready segments",
                targets.len(),
                ready_segments.len()
            )));
        }

        let discovered = ready_segments.len() as u32;
        for ((index, path), target) in ready_segments.into_iter().zip(targets) {
            state.queued_segments.push_back((index, path, target));
        }
        state.next_discovered_index += discovered;

        if discovered < MAX_SEGMENT_TARGET_BATCH_SIZE as u32 {
            return Ok(());
        }
    }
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
            let bytes_uploaded = upload_segment_file(&client, &path, &target).await?;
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
    state.completed_indices.insert(index);

    while state
        .completed_indices
        .remove(&state.contiguous_uploaded_count)
    {
        state.contiguous_uploaded_count += 1;
    }

    Ok(())
}

async fn flush_ingest_progress(
    context: &SegmentUploadContext<'_>,
    state: &mut SegmentUploadState,
    force: bool,
) -> Result<()> {
    if !force && state.contiguous_uploaded_count <= state.last_reported_count {
        return Ok(());
    }

    context
        .api
        .report_segmented_ingest_progress(
            context.job_id,
            &IngestProgressRequest {
                uploaded_segment_count: state.contiguous_uploaded_count,
            },
        )
        .await?;
    state.last_reported_count = state.contiguous_uploaded_count;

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
) -> Result<u64> {
    let file_size = tokio::fs::metadata(file_path).await?.len();
    let upload_error = |reason: String| CfmpegError::Upload {
        filename: file_path.display().to_string(),
        reason,
    };

    retry_with_backoff(|| async {
        let input = tokio::fs::File::open(file_path)
            .await
            .map_err(|error| upload_error(error.to_string()))?;
        let body = reqwest::Body::wrap_stream(ReaderStream::with_capacity(
            input,
            crate::transfer::STREAM_BUFFER_BYTES,
        ));

        let response = signed_put(client, &target.upload_url, &target.headers, "video/mp4")
            .header(CONTENT_LENGTH, file_size.to_string())
            .body(body)
            .send()
            .await
            .map_err(|error| upload_error(format!("segment {} failed: {error}", target.index)))?;

        if !response.status().is_success() {
            return Err(upload_error(format!(
                "segment {} failed with status {}",
                target.index,
                response.status()
            )));
        }

        Ok(())
    })
    .await?;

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

#[cfg(test)]
mod tests {
    use super::{ready_segment_paths, segment_upload_concurrency};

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
