use crate::api::{ApiClient, JobOutputResponse, OutputDeliveryMode, OutputFile};
use crate::error::{CfmpegError, Result};
use crate::local_output::PartialOutput;
use crate::media_tools::ffmpeg_binary;
use crate::parser::{Output, Overwrite};
use crate::transfer::{
    file_name_or, retry_transfer, transfer_progress_bar, TransferError, STREAM_BUFFER_BYTES,
    TRANSFER_IDLE_TIMEOUT,
};
use futures::{stream, StreamExt, TryStreamExt};
use indicatif::ProgressBar;
use reqwest::header::{HeaderValue, CONTENT_RANGE, ETAG, IF_MATCH};
use reqwest::{Client, StatusCode};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::time::timeout;

const PARALLEL_DOWNLOAD_THRESHOLD_BYTES: u64 = 128 * 1024 * 1024;
const PARALLEL_DOWNLOAD_CHUNK_SIZE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CONCURRENT_DOWNLOADS: usize = 8;
const MAX_CONCURRENT_FILE_DOWNLOADS: usize = 4;
const PROGRESSIVE_BATCH_POLL_BACKOFF_MS: [u64; 4] = [300, 600, 1000, 2000];

pub async fn download_outputs(
    client: &Client,
    remote_outputs: &[OutputFile],
    requested_outputs: &[Output],
    overwrite: Overwrite,
) -> Result<()> {
    if remote_outputs.is_empty() {
        return Err(CfmpegError::Protocol(
            "job completed without any downloadable outputs".to_string(),
        ));
    }

    if requested_outputs.len() != remote_outputs.len() {
        return Err(CfmpegError::Protocol(format!(
            "received {} outputs, expected {}",
            remote_outputs.len(),
            requested_outputs.len()
        )));
    }

    // Resolve the entire listing before writing. Mixing positional fallbacks
    // and name matches can send two concurrent downloads to the same path.
    let mut requested_by_name: HashMap<_, _> = requested_outputs
        .iter()
        .map(|output| (output.remote_name.as_str(), &output.path))
        .collect();
    let targets = remote_outputs
        .iter()
        .map(|remote| {
            let path = requested_by_name
                .remove(remote.filename.as_str())
                .ok_or_else(|| {
                    CfmpegError::Protocol(format!(
                        "unexpected or duplicate output `{}`",
                        remote.filename
                    ))
                })?;
            Ok((remote, path))
        })
        .collect::<Result<Vec<_>>>()?;

    stream::iter(targets)
        .map(|(remote, path)| download_file(client, remote, path, overwrite))
        .buffer_unordered(MAX_CONCURRENT_FILE_DOWNLOADS)
        .try_collect::<()>()
        .await
}

pub fn print_output_urls(remote_outputs: &[OutputFile]) -> Result<()> {
    crate::report(|out| {
        for line in format_output_urls(remote_outputs) {
            writeln!(out, "{line}")?;
        }
        Ok(())
    })
}

/// Downloads available batches during ingest, then reconciles the terminal listing.
pub async fn download_progressive_batches(
    api: &ApiClient,
    client: &Client,
    job_id: &str,
    target_path: &Path,
    mut completion: oneshot::Receiver<Option<JobOutputResponse>>,
    overwrite: Overwrite,
) -> Result<()> {
    let mut files = BatchFiles::new()?;
    let mut idle_polls: usize = 0;

    let listing = loop {
        let response = api.get_output_batches(job_id).await?;
        let complete = response.complete;
        let downloaded_before = files.downloaded.len();
        files.download_listing(client, response).await?;

        if complete {
            break completion.await;
        }

        if files.downloaded.len() > downloaded_before {
            idle_polls = 0;
        }
        let delay_ms = PROGRESSIVE_BATCH_POLL_BACKOFF_MS
            [idle_polls.min(PROGRESSIVE_BATCH_POLL_BACKOFF_MS.len() - 1)];
        idle_polls = idle_polls.saturating_add(1);

        tokio::select! {
            listing = &mut completion => break listing,
            _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {}
        }
    }
    .map_err(|_| CfmpegError::Protocol("job monitor stopped before completion".into()))?;
    let listing = match listing {
        Some(listing) => listing,
        None => api.get_outputs(job_id).await?,
    };
    files
        .download_and_finish(client, listing, target_path, overwrite)
        .await
}

/// Downloads and joins the batches from a completed job's final listing.
pub async fn download_completed_batches(
    client: &Client,
    listing: JobOutputResponse,
    target_path: &Path,
    overwrite: Overwrite,
) -> Result<()> {
    BatchFiles::new()?
        .download_and_finish(client, listing, target_path, overwrite)
        .await
}

struct BatchFiles {
    directory: tempfile::TempDir,
    downloaded: BTreeMap<u32, PathBuf>,
}

impl BatchFiles {
    fn new() -> Result<Self> {
        Ok(Self {
            directory: tempfile::Builder::new()
                .prefix("cfmpeg-output-batches-")
                .tempdir()?,
            downloaded: BTreeMap::new(),
        })
    }

    async fn download_listing(
        &mut self,
        client: &Client,
        listing: JobOutputResponse,
    ) -> Result<()> {
        if listing.delivery_mode != OutputDeliveryMode::ProgressiveBatches {
            return Err(CfmpegError::Protocol(
                "job does not expose progressive batch outputs".to_string(),
            ));
        }

        let mut seen = HashSet::new();
        for batch in &listing.batches {
            if !seen.insert(batch.index) {
                return Err(CfmpegError::Protocol(format!(
                    "duplicate progressive output batch {}",
                    batch.index
                )));
            }
        }

        let pending = listing
            .batches
            .into_iter()
            .filter(|batch| !self.downloaded.contains_key(&batch.index));
        let directory = self.directory.path();
        let completed: Vec<_> = stream::iter(pending)
            .map(|batch| async move {
                let path = directory.join(format!("batch_{:05}.mp4", batch.index));
                let output = OutputFile {
                    filename: batch.filename,
                    download_url: batch.download_url,
                    size_bytes: batch.size_bytes,
                };
                download_file(client, &output, &path, Overwrite::Never).await?;
                Ok::<_, CfmpegError>((batch.index, path))
            })
            .buffer_unordered(MAX_CONCURRENT_FILE_DOWNLOADS)
            .try_collect()
            .await?;
        self.downloaded.extend(completed);
        Ok(())
    }

    async fn download_and_finish(
        mut self,
        client: &Client,
        listing: JobOutputResponse,
        target_path: &Path,
        overwrite: Overwrite,
    ) -> Result<()> {
        let final_batch_count = listing.final_batch_count;
        self.download_listing(client, listing).await?;
        self.finish(target_path, overwrite, final_batch_count).await
    }

    async fn finish(
        self,
        target_path: &Path,
        overwrite: Overwrite,
        final_batch_count: Option<u32>,
    ) -> Result<()> {
        if self.downloaded.is_empty() {
            return Err(CfmpegError::Protocol(
                "job completed without any progressive output batches".to_string(),
            ));
        }

        for (expected, index) in self.downloaded.keys().enumerate() {
            if *index as usize != expected {
                return Err(CfmpegError::Protocol(format!(
                    "progressive output batch {expected} is missing (next available index is {index})"
                )));
            }
        }

        if let Some(expected) = final_batch_count {
            let received = self.downloaded.len();
            if received != expected as usize {
                return Err(CfmpegError::Protocol(format!(
                    "received {received} progressive output batches, expected {expected}"
                )));
            }
        }

        let paths: Vec<_> = self.downloaded.into_values().collect();
        concat_progressive_batches(&ffmpeg_binary()?, &paths, target_path, overwrite).await
    }
}

/// Downloads into a temporary file next to `target_path` and renames it into
/// place once every byte has arrived, so the destination is either untouched
/// or complete.
async fn download_file(
    client: &Client,
    remote_output: &OutputFile,
    target_path: &Path,
    overwrite: Overwrite,
) -> Result<()> {
    let total_bytes = remote_output.size_bytes;
    let filename = file_name_or(target_path, "output");
    let partial = PartialOutput::create(target_path)?;
    let progress = transfer_progress_bar("Downloading", total_bytes, filename.clone());

    let download_result = if let Some(probe) = probe_ranges(client, remote_output).await {
        download_file_parallel(
            client,
            remote_output,
            partial.path(),
            &progress,
            probe.etag.as_ref(),
        )
        .await
    } else {
        download_bytes(
            client,
            remote_output,
            partial.path(),
            Download::Full(&progress),
        )
        .await
        .map(|_| ())
    };

    match download_result.and_then(|()| partial.commit(overwrite)) {
        Ok(()) => {
            progress.finish_with_message(filename);
            Ok(())
        }
        Err(error) => {
            progress.abandon();
            Err(error)
        }
    }
}

fn should_parallel_download(size_bytes: u64) -> bool {
    size_bytes >= PARALLEL_DOWNLOAD_THRESHOLD_BYTES
}

struct RangeSupport {
    etag: Option<HeaderValue>,
}

async fn probe_ranges(client: &Client, output: &OutputFile) -> Option<RangeSupport> {
    if !should_parallel_download(output.size_bytes) {
        return None;
    }
    let request = client
        .get(&output.download_url)
        .header("Range", "bytes=0-0");
    let response = timeout(TRANSFER_IDLE_TIMEOUT, request.send())
        .await
        .ok()?
        .ok()?;
    if response.status() != StatusCode::PARTIAL_CONTENT
        || response.headers().get(CONTENT_RANGE)?
            != format!("bytes 0-0/{}", output.size_bytes).as_str()
    {
        return None;
    }
    let etag = response
        .headers()
        .get(ETAG)
        .filter(|tag| !tag.as_bytes().starts_with(b"W/"))
        .cloned();
    Some(RangeSupport { etag })
}

async fn download_file_parallel(
    client: &Client,
    remote_output: &OutputFile,
    target_path: &Path,
    progress: &ProgressBar,
    etag: Option<&HeaderValue>,
) -> Result<()> {
    let total_bytes = remote_output.size_bytes;
    let ranges = build_download_ranges(total_bytes, PARALLEL_DOWNLOAD_CHUNK_SIZE_BYTES);

    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(target_path)
        .await?;
    file.set_len(total_bytes).await?;
    drop(file);

    stream::iter(ranges)
        .map(|(start, end)| async move {
            let bytes = download_bytes(
                client,
                remote_output,
                target_path,
                Download::Range { start, end, etag },
            )
            .await?;
            progress.inc(bytes);
            Ok(())
        })
        .buffer_unordered(download_concurrency(total_bytes))
        .try_collect::<()>()
        .await
}

fn build_download_ranges(size_bytes: u64, chunk_size: u64) -> impl Iterator<Item = (u64, u64)> {
    (0..size_bytes.div_ceil(chunk_size)).map(move |index| {
        let start = index * chunk_size;
        let end = start.saturating_add(chunk_size).min(size_bytes) - 1;
        (start, end)
    })
}

fn download_concurrency(size_bytes: u64) -> usize {
    if size_bytes >= 1024 * 1024 * 1024 {
        MAX_CONCURRENT_DOWNLOADS
    } else if size_bytes >= 256 * 1024 * 1024 {
        6
    } else {
        4
    }
}

#[derive(Clone, Copy)]
enum Download<'a> {
    Full(&'a ProgressBar),
    Range {
        start: u64,
        end: u64,
        etag: Option<&'a HeaderValue>,
    },
}

async fn download_bytes(
    client: &Client,
    output: &OutputFile,
    path: &Path,
    download: Download<'_>,
) -> Result<u64> {
    retry_transfer(|| async {
        let mut request = client.get(&output.download_url);
        if let Download::Range { start, end, etag } = download {
            request = request.header("Range", format!("bytes={start}-{end}"));
            if let Some(tag) = etag {
                request = request.header(IF_MATCH, tag);
            }
        }
        let mut response = timeout(TRANSFER_IDLE_TIMEOUT, request.send())
            .await
            .map_err(|_| TransferError::Timeout)??;

        let expected = match download {
            Download::Full(progress) => {
                if response.status() != StatusCode::OK {
                    return Err(TransferError::Status(response.status()));
                }
                progress.set_position(0);
                output.size_bytes
            }
            Download::Range { start, end, etag } => {
                if response.status() != StatusCode::PARTIAL_CONTENT {
                    return Err(TransferError::Status(response.status()));
                }
                let expected_range = format!("bytes {start}-{end}/{}", output.size_bytes);
                if response
                    .headers()
                    .get(CONTENT_RANGE)
                    .is_none_or(|value| value != expected_range.as_str())
                {
                    return Err(TransferError::Invalid(format!(
                        "expected Content-Range {expected_range}"
                    )));
                }
                if let (Some(tag), Some(received)) = (etag, response.headers().get(ETAG)) {
                    if tag != received {
                        return Err(TransferError::Invalid(
                            "output changed during download".into(),
                        ));
                    }
                }
                end - start + 1
            }
        };

        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .truncate(matches!(download, Download::Full(_)))
            .open(path)
            .await?;
        if let Download::Range { start, .. } = download {
            file.seek(std::io::SeekFrom::Start(start)).await?;
        }
        let mut writer = BufWriter::with_capacity(STREAM_BUFFER_BYTES, file);
        let mut received = 0u64;

        let result = async {
            while let Some(chunk) = timeout(TRANSFER_IDLE_TIMEOUT, response.chunk())
                .await
                .map_err(|_| TransferError::Timeout)??
            {
                received += chunk.len() as u64;
                // Zero means the API doesn't know the size. A range always has
                // a known size and must never write into a neighboring range.
                if expected > 0 && received > expected {
                    return Err(TransferError::Invalid(format!(
                        "received {received} bytes, expected {expected}"
                    )));
                }
                writer.write_all(&chunk).await?;
                if let Download::Full(progress) = download {
                    progress.inc(chunk.len() as u64);
                }
            }
            if received < expected {
                return Err(TransferError::Incomplete(format!(
                    "received {received} bytes, expected {expected}"
                )));
            }
            Ok(received)
        }
        .await;
        // Even a failed attempt can have an in-flight Tokio write. Finish it
        // before another attempt reopens the same file.
        writer.flush().await?;
        result
    })
    .await
    .map_err(|error| CfmpegError::Download {
        filename: output.filename.clone(),
        reason: match download {
            Download::Full(_) => error.to_string(),
            Download::Range { start, end, .. } => format!("range {start}-{end}: {error}"),
        },
    })
}

fn format_output_urls(remote_outputs: &[OutputFile]) -> Vec<String> {
    remote_outputs
        .iter()
        .map(|output| format!("{}\t{}", output.filename, output.download_url))
        .collect()
}

/// Joins the batches into a temporary file next to `target_path` and renames
/// it into place when ffmpeg succeeds.
async fn concat_progressive_batches(
    ffmpeg: &Path,
    batch_paths: &[PathBuf],
    target_path: &Path,
    overwrite: Overwrite,
) -> Result<()> {
    let partial = PartialOutput::create(target_path)?;
    let manifest_file = tempfile::Builder::new()
        .prefix("cfmpeg-output-batches-")
        .suffix(".txt")
        .tempfile()?;
    let manifest = batch_paths
        .iter()
        .map(|path| format!("file '{}'\n", path.to_string_lossy().replace('\'', "'\\''")))
        .collect::<String>();
    tokio::fs::write(manifest_file.path(), manifest).await?;

    let output = Command::new(ffmpeg)
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-nostdin")
        // A corrupt later batch can otherwise produce a successful, truncated output.
        .arg("-xerror")
        // `-y` because the temporary file already exists, empty.
        .arg("-y")
        .arg("-f")
        .arg("concat")
        .arg("-safe")
        .arg("0")
        .arg("-i")
        .arg(manifest_file.path())
        .arg("-c")
        .arg("copy")
        // The progressive planner only emits MP4. A custom download path
        // may have no extension, or one that would select another muxer.
        .arg("-f")
        .arg("mp4")
        .arg(partial.path())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await?;

    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(CfmpegError::Download {
            filename: target_path.display().to_string(),
            reason: if detail.is_empty() {
                format!("ffmpeg concat exited with status {}", output.status)
            } else {
                detail
            },
        });
    }

    if tokio::fs::metadata(partial.path()).await?.len() == 0 {
        return Err(CfmpegError::Download {
            filename: target_path.display().to_string(),
            reason: "ffmpeg concat wrote an empty file".to_string(),
        });
    }

    partial.commit(overwrite)
}

#[cfg(test)]
mod tests {
    use super::{
        build_download_ranges, download_bytes, download_concurrency, format_output_urls,
        should_parallel_download, BatchFiles, Download,
    };
    use crate::api::OutputFile;
    use crate::error::CfmpegError;
    use crate::parser::Overwrite;
    use reqwest::Client;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    #[cfg(unix)]
    use {
        super::concat_progressive_batches,
        std::fs,
        std::path::{Path, PathBuf},
    };

    #[test]
    fn formats_output_urls_for_no_download_mode() {
        let lines = format_output_urls(&[
            OutputFile {
                filename: "output-0.mp4".to_string(),
                download_url: "https://example.com/output-0.mp4".to_string(),
                size_bytes: 123,
            },
            OutputFile {
                filename: "output-1.mp4".to_string(),
                download_url: "https://example.com/output-1.mp4".to_string(),
                size_bytes: 456,
            },
        ]);

        assert_eq!(
            lines,
            vec![
                "output-0.mp4\thttps://example.com/output-0.mp4".to_string(),
                "output-1.mp4\thttps://example.com/output-1.mp4".to_string(),
            ]
        );
    }

    #[test]
    fn builds_parallel_download_ranges() {
        assert_eq!(
            build_download_ranges(10, 4).collect::<Vec<_>>(),
            vec![(0, 3), (4, 7), (8, 9)]
        );
    }

    #[test]
    fn scales_parallel_download_concurrency_with_size() {
        assert!(!should_parallel_download(64 * 1024 * 1024));
        assert!(should_parallel_download(256 * 1024 * 1024));
        assert_eq!(download_concurrency(128 * 1024 * 1024), 4);
        assert_eq!(download_concurrency(512 * 1024 * 1024), 6);
        assert_eq!(download_concurrency(2 * 1024 * 1024 * 1024), 8);
    }

    #[tokio::test]
    async fn refuses_missing_duplicate_and_unknown_outputs_before_any_writes() {
        let directory = tempfile::tempdir().unwrap();
        let requested = ["a", "b"].map(|name| crate::parser::Output {
            path: directory.path().join(name),
            remote_name: name.into(),
        });
        let client = Client::builder().no_proxy().build().unwrap();
        for names in [
            vec!["a"],
            vec!["a", "a"],
            vec!["b", "unknown"],
            vec!["a", "b", "c"],
        ] {
            let listing = names
                .into_iter()
                .map(|name| OutputFile {
                    filename: name.into(),
                    download_url: String::new(),
                    size_bytes: 1,
                })
                .collect::<Vec<_>>();
            let error = super::download_outputs(&client, &listing, &requested, Overwrite::Allowed)
                .await
                .unwrap_err();
            assert!(matches!(error, CfmpegError::Protocol(_)));
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
        }
    }

    #[tokio::test]
    async fn refuses_duplicate_batch_indices_before_downloading() {
        let listing = serde_json::from_value(serde_json::json!({
            "delivery_mode": "progressive_batches",
            "batches": [
                {"filename": "a", "index": 0, "download_url": "", "size_bytes": 1},
                {"filename": "b", "index": 0, "download_url": "", "size_bytes": 1}
            ]
        }))
        .unwrap();
        let mut files = BatchFiles::new().unwrap();
        let error = files
            .download_listing(&Client::new(), listing)
            .await
            .unwrap_err();
        assert!(matches!(error, CfmpegError::Protocol(message) if message.contains("duplicate")));
        assert!(files.downloaded.is_empty());
    }

    #[tokio::test]
    async fn full_download_recovers_from_503_and_short_body() {
        let (url, server) = crate::transfer::mock_storage(vec![
            "503 Unavailable\r\nContent-Length: 0\r\n\r\n",
            "200 OK\r\nContent-Length: 3\r\n\r\nbad",
            "200 OK\r\nContent-Length: 5\r\n\r\nright",
        ])
        .await;
        let output = OutputFile {
            filename: "out".into(),
            download_url: url,
            size_bytes: 5,
        };
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out");
        let client = Client::builder().no_proxy().build().unwrap();
        super::download_file(&client, &output, &target, Overwrite::Never)
            .await
            .unwrap();
        assert_eq!(server.await.unwrap().len(), 3);
        assert_eq!(std::fs::read(target).unwrap(), b"right");
    }

    #[tokio::test]
    async fn full_download_limits_attempts_and_preserves_existing_output() {
        let (url, server) =
            crate::transfer::mock_storage(vec!["200 OK\r\nContent-Length: 5\r\n\r\nbad"; 3]).await;
        let output = OutputFile {
            filename: "out".into(),
            download_url: url,
            size_bytes: 5,
        };
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out");
        std::fs::write(&target, b"original").unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let error = super::download_file(&client, &output, &target, Overwrite::Allowed)
            .await
            .unwrap_err();
        assert!(matches!(error, CfmpegError::Download { .. }));
        assert_eq!(server.await.unwrap().len(), 3);
        assert_eq!(std::fs::read(target).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn range_retries_a_broken_body_and_rejects_incorrect_offsets() {
        let (url, server) = crate::transfer::mock_storage(vec![
            "206 Partial Content\r\nContent-Range: bytes 1-3/5\r\nContent-Length: 3\r\n\r\nx",
            "206 Partial Content\r\nContent-Range: bytes 1-3/5\r\nContent-Length: 3\r\n\r\nabc",
            "206 Partial Content\r\nContent-Range: bytes 2-4/5\r\nContent-Length: 3\r\n\r\nbad",
        ])
        .await;
        let output = OutputFile {
            filename: "out".into(),
            download_url: url,
            size_bytes: 5,
        };
        let target = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(target.path(), b"12345").unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let range = Download::Range {
            start: 1,
            end: 3,
            etag: None,
        };
        assert_eq!(
            download_bytes(&client, &output, target.path(), range)
                .await
                .unwrap(),
            3
        );
        let error = download_bytes(&client, &output, target.path(), range)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Content-Range"), "{error}");
        assert_eq!(std::fs::read(target.path()).unwrap(), b"1abc5");
        assert_eq!(server.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_changed_etag_or_oversized_range_cannot_overwrite_adjacent_bytes() {
        let (url, server) = crate::transfer::mock_storage(vec![
            "206 Partial Content\r\nContent-Range: bytes 1-3/5\r\nETag: \"new\"\r\nContent-Length: 3\r\n\r\nxyz",
            "206 Partial Content\r\nContent-Range: bytes 1-3/5\r\nContent-Length: 4\r\n\r\nabcd",
        ]).await;
        let output = OutputFile {
            filename: "out".into(),
            download_url: url,
            size_bytes: 5,
        };
        let target = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(target.path(), b"12345").unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let etag = reqwest::header::HeaderValue::from_static("\"old\"");
        let range = Download::Range {
            start: 1,
            end: 3,
            etag: Some(&etag),
        };
        for expected in ["changed", "expected 3"] {
            let error = download_bytes(&client, &output, target.path(), range)
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
        let written = std::fs::read(target.path()).unwrap();
        assert_eq!((written[0], written[4], written.len()), (b'1', b'5', 5));
        for (headers, _) in server.await.unwrap() {
            assert!(headers.to_lowercase().contains("if-match: \"old\""));
        }
    }

    #[tokio::test]
    async fn download_range_flushes_all_bytes_before_returning() {
        // Larger than Tokio's 2 MiB internal fs::File write buffer per range
        // so write_all leaves an in-flight blocking write unless flush() is awaited.
        let total_size = 5 * 1024 * 1024;
        let payload = Arc::new(
            (0..total_size)
                .map(|index| ((index % 251) + 1) as u8)
                .collect::<Vec<_>>(),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");

        let server_payload = Arc::clone(&payload);
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let data = Arc::clone(&server_payload);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        let read = socket.read(&mut buf).await.expect("read request");
                        assert!(read > 0, "unexpected EOF before headers");
                        request.extend_from_slice(&buf[..read]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }

                    let header_text = String::from_utf8_lossy(&request);
                    let range_value = header_text
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("range").then(|| value.trim())
                        })
                        .expect("range header");
                    let (start, end) = range_value
                        .strip_prefix("bytes=")
                        .and_then(|spec| spec.split_once('-'))
                        .expect("byte range");
                    let start: usize = start.parse().expect("range start");
                    let end: usize = end.parse().expect("range end");
                    let slice = &data[start..=end];

                    let headers = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len(),
                    );
                    socket
                        .write_all(headers.as_bytes())
                        .await
                        .expect("write headers");
                    socket.write_all(slice).await.expect("write body");
                    socket.shutdown().await.expect("shutdown");
                });
            }
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("output.mp4");
        let file = tokio::fs::File::create(&target).await.expect("create");
        file.set_len(total_size as u64).await.expect("set_len");
        drop(file);

        let remote_output = OutputFile {
            filename: "output.mp4".to_string(),
            download_url: format!("http://{addr}/output.mp4"),
            size_bytes: total_size as u64,
        };
        let client = Client::new();
        let midpoint = 2_500_000u64;

        let (first, second) = tokio::try_join!(
            download_bytes(
                &client,
                &remote_output,
                &target,
                Download::Range {
                    start: 0,
                    end: midpoint - 1,
                    etag: None
                }
            ),
            download_bytes(
                &client,
                &remote_output,
                &target,
                Download::Range {
                    start: midpoint,
                    end: total_size as u64 - 1,
                    etag: None
                },
            ),
        )
        .expect("parallel ranges");

        assert_eq!(first, midpoint);
        assert_eq!(second, total_size as u64 - midpoint);

        let written = std::fs::read(&target).expect("read downloaded file");
        assert_eq!(written.len(), payload.len());
        assert_eq!(written, *payload);

        server.await.expect("server task");
    }

    #[tokio::test]
    async fn rejects_missing_batches_before_replacing_the_output() {
        let outputs = tempfile::tempdir().expect("output directory");
        let target = outputs.path().join("out.mp4");
        std::fs::write(&target, b"previous").expect("existing output");

        for (indices, missing, next) in [([1, 2], 0, 1), ([0, 2], 1, 2)] {
            let mut files = BatchFiles::new().expect("batch directory");
            let scratch = files.directory.path().to_owned();
            for index in indices {
                let path = scratch.join(format!("batch_{index:05}.mp4"));
                std::fs::write(&path, b"batch").expect("downloaded batch");
                files.downloaded.insert(index, path);
            }

            let error = files
                .finish(&target, Overwrite::Allowed, None)
                .await
                .expect_err("missing batch should fail");
            assert!(
                matches!(error, CfmpegError::Protocol(message) if message == format!(
                    "progressive output batch {missing} is missing (next available index is {next})"
                ))
            );
            assert_eq!(
                std::fs::read(&target).expect("existing output"),
                b"previous"
            );
            assert!(!scratch.exists());
        }
    }

    /// Writes a stand-in ffmpeg that writes `contents` to its last argument
    /// and exits with `status`.
    #[cfg(unix)]
    fn fake_ffmpeg(directory: &Path, contents: &str, status: i32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = directory.join(format!("fake-ffmpeg-{status}-{}", contents.len()));
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nfor last; do :; done\nprintf '%s' '{contents}' > \"$last\"\nexit {status}\n"
            ),
        )
        .expect("write fake ffmpeg");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");

        script
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn joined_batches_replace_the_output_only_when_ffmpeg_succeeds() {
        let tools = tempfile::tempdir().expect("tools dir");
        let outputs = tempfile::tempdir().expect("output dir");
        let target = outputs.path().join("out.mp4");
        let batches = [tools.path().join("batch_00000.mp4")];
        let entries = || -> Vec<_> {
            fs::read_dir(outputs.path())
                .expect("read dir")
                .map(|entry| entry.expect("entry").file_name())
                .collect()
        };
        fs::write(&target, b"previous").expect("existing output");

        for (contents, status) in [("half", 1), ("", 0)] {
            let ffmpeg = fake_ffmpeg(tools.path(), contents, status);

            let error = concat_progressive_batches(&ffmpeg, &batches, &target, Overwrite::Allowed)
                .await
                .expect_err("concat should fail");

            assert!(error.to_string().contains("download failed"), "{error}");
            assert_eq!(fs::read(&target).expect("read output"), b"previous");
            assert_eq!(entries(), ["out.mp4"]);
        }

        let ffmpeg = fake_ffmpeg(tools.path(), "joined", 0);
        concat_progressive_batches(&ffmpeg, &batches, &target, Overwrite::Allowed)
            .await
            .expect("concat");

        assert_eq!(fs::read(&target).expect("read output"), b"joined");
        assert_eq!(entries(), ["out.mp4"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires ffmpeg on PATH with lavfi and the mpeg4 encoder"]
    async fn a_corrupt_later_batch_never_replaces_the_complete_mp4() {
        let ffmpeg = Path::new("ffmpeg");
        let temp = tempfile::Builder::new()
            .prefix("cfmpeg-user's dir")
            .tempdir()
            .unwrap();
        let segmented = temp.path().join("source.mp4");
        let result = tokio::process::Command::new(ffmpeg)
            .args([
                "-v",
                "error",
                "-nostdin",
                "-f",
                "lavfi",
                "-i",
                "color=black:s=32x32:d=0.2",
                "-c:v",
                "mpeg4",
            ])
            .arg(&segmented)
            .output()
            .await
            .unwrap();
        assert!(result.status.success(), "{:?}", result);
        let target = temp.path().join("no-extension");
        concat_progressive_batches(
            ffmpeg,
            &[segmented.clone(), segmented.clone()],
            &target,
            Overwrite::Never,
        )
        .await
        .unwrap();
        let joined = fs::read(&target).unwrap();
        assert!(joined.len() as u64 > fs::metadata(&segmented).unwrap().len());
        let invalid = temp.path().join("broken.mp4");
        fs::write(&invalid, b"truncated").unwrap();
        concat_progressive_batches(ffmpeg, &[segmented, invalid], &target, Overwrite::Allowed)
            .await
            .expect_err("ffmpeg unexpectedly committed a partial file");
        assert_eq!(fs::read(target).unwrap(), joined);
    }
}
