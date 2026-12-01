use crate::api::{ApiClient, JobOutputResponse, OutputDeliveryMode, OutputFile};
use crate::error::{CfmpegError, Result};
use crate::local_output::PartialOutput;
use crate::media_tools::ffmpeg_binary;
use crate::parser::{Output, Overwrite};
use crate::transfer::{file_name_or, retry_with_backoff, transfer_progress_bar};
use futures::{stream, StreamExt};
use indicatif::ProgressBar;
use reqwest::header::CONTENT_RANGE;
use reqwest::Client;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::process::Command;
use tokio::sync::oneshot;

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

    let default_dir = requested_outputs
        .first()
        .and_then(|output| output.path.parent())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    let mut requested_by_name: HashMap<String, PathBuf> = requested_outputs
        .iter()
        .map(|output| (output.remote_name.clone(), output.path.clone()))
        .collect();

    let targets: Vec<(&OutputFile, PathBuf)> = remote_outputs
        .iter()
        .enumerate()
        .map(|(index, remote_output)| {
            let target_path = requested_by_name
                .remove(&remote_output.filename)
                .or_else(|| {
                    requested_outputs
                        .get(index)
                        .map(|output| output.path.clone())
                })
                .unwrap_or_else(|| default_dir.join(&remote_output.filename));
            (remote_output, target_path)
        })
        .collect();

    if targets.len() == 1 {
        let (remote_output, target_path) = &targets[0];
        download_file(client, remote_output, target_path, overwrite).await?;
        return Ok(());
    }

    let results: Vec<Result<()>> = stream::iter(targets)
        .map(|(remote_output, target_path)| async move {
            download_file(client, remote_output, &target_path, overwrite).await
        })
        .buffer_unordered(MAX_CONCURRENT_FILE_DOWNLOADS)
        .collect()
        .await;

    for result in results {
        result?;
    }

    Ok(())
}

pub fn print_output_urls(remote_outputs: &[OutputFile]) {
    for line in format_output_urls(remote_outputs) {
        println!("{line}");
    }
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
    downloaded: HashMap<u32, PathBuf>,
}

impl BatchFiles {
    fn new() -> Result<Self> {
        Ok(Self {
            directory: tempfile::Builder::new()
                .prefix("cfmpeg-output-batches-")
                .tempdir()?,
            downloaded: HashMap::new(),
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

        let pending: Vec<(u32, OutputFile, PathBuf)> = listing
            .batches
            .into_iter()
            .filter(|batch| !self.downloaded.contains_key(&batch.index))
            .map(|batch| {
                let batch_path = self
                    .directory
                    .path()
                    .join(format!("batch_{:05}.mp4", batch.index));
                (
                    batch.index,
                    OutputFile {
                        filename: batch.filename,
                        download_url: batch.download_url,
                        size_bytes: batch.size_bytes,
                    },
                    batch_path,
                )
            })
            .collect();

        if pending.len() <= 1 {
            for (index, output_file, batch_path) in pending {
                download_file(client, &output_file, &batch_path, Overwrite::Allowed).await?;
                self.downloaded.insert(index, batch_path);
            }
            return Ok(());
        }

        let results: Vec<Result<(u32, PathBuf)>> = stream::iter(pending)
            .map(|(index, output_file, batch_path)| async move {
                download_file(client, &output_file, &batch_path, Overwrite::Allowed).await?;
                Ok((index, batch_path))
            })
            .buffer_unordered(MAX_CONCURRENT_FILE_DOWNLOADS)
            .collect()
            .await;

        for result in results {
            let (index, batch_path) = result?;
            self.downloaded.insert(index, batch_path);
        }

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
        let mut ordered_batches: Vec<(u32, PathBuf)> = self.downloaded.into_iter().collect();
        ordered_batches.sort_by_key(|(index, _)| *index);

        if ordered_batches.is_empty() {
            return Err(CfmpegError::Protocol(
                "job completed without any progressive output batches".to_string(),
            ));
        }

        for (expected, (index, _)) in ordered_batches.iter().enumerate() {
            if *index as usize != expected {
                return Err(CfmpegError::Protocol(format!(
                    "progressive output batch {expected} is missing (next available index is {index})"
                )));
            }
        }

        if let Some(expected) = final_batch_count {
            let received = ordered_batches.len();
            if received != expected as usize {
                return Err(CfmpegError::Protocol(format!(
                    "received {received} progressive output batches, expected {expected}"
                )));
            }
        }

        let paths: Vec<PathBuf> = ordered_batches.into_iter().map(|(_, path)| path).collect();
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

    let download_result = if should_parallel_download(total_bytes)
        && supports_parallel_download(client, &remote_output.download_url, total_bytes).await
    {
        download_file_parallel(client, remote_output, partial.path(), &progress).await
    } else {
        download_file_sequential(client, remote_output, partial.path(), &progress).await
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

async fn supports_parallel_download(client: &Client, url: &str, size_bytes: u64) -> bool {
    let Ok(response) = client.get(url).header("Range", "bytes=0-0").send().await else {
        return false;
    };

    if response.status().as_u16() != 206 {
        return false;
    }

    let Some(content_range) = response.headers().get(CONTENT_RANGE) else {
        return false;
    };

    let Ok(content_range) = content_range.to_str() else {
        return false;
    };

    content_range.starts_with("bytes 0-0/") && content_range.ends_with(&format!("/{size_bytes}"))
}

async fn download_file_sequential(
    client: &Client,
    remote_output: &OutputFile,
    target_path: &Path,
    progress: &ProgressBar,
) -> Result<()> {
    let response = client
        .get(&remote_output.download_url)
        .send()
        .await
        .map_err(|error| CfmpegError::Download {
            filename: remote_output.filename.clone(),
            reason: error.to_string(),
        })?;

    if !response.status().is_success() {
        return Err(CfmpegError::Download {
            filename: remote_output.filename.clone(),
            reason: format!("unexpected status {}", response.status()),
        });
    }

    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(target_path)
        .await?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let mut stream = response.bytes_stream();
    let mut received = 0u64;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| CfmpegError::Download {
            filename: remote_output.filename.clone(),
            reason: error.to_string(),
        })?;

        writer.write_all(&chunk).await?;
        received += chunk.len() as u64;
        progress.inc(chunk.len() as u64);
    }

    writer.flush().await?;

    // The API reports a size of 0 when it does not know it.
    if remote_output.size_bytes > 0 && received != remote_output.size_bytes {
        return Err(CfmpegError::Download {
            filename: remote_output.filename.clone(),
            reason: format!(
                "received {received} bytes, expected {}",
                remote_output.size_bytes
            ),
        });
    }

    Ok(())
}

async fn download_file_parallel(
    client: &Client,
    remote_output: &OutputFile,
    target_path: &Path,
    progress: &ProgressBar,
) -> Result<()> {
    let total_bytes = remote_output.size_bytes;
    let concurrency = download_concurrency(total_bytes);
    let ranges = build_download_ranges(total_bytes, PARALLEL_DOWNLOAD_CHUNK_SIZE_BYTES);

    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(target_path)
        .await?;
    file.set_len(total_bytes).await?;
    drop(file);

    let results: Vec<Result<()>> = stream::iter(ranges)
        .map(|(start, end)| async move {
            let bytes_downloaded =
                download_range(client, remote_output, target_path, start, end).await?;
            progress.inc(bytes_downloaded);

            Ok(())
        })
        .buffer_unordered(concurrency)
        .collect()
        .await;

    results.into_iter().collect()
}

fn build_download_ranges(size_bytes: u64, chunk_size_bytes: u64) -> Vec<(u64, u64)> {
    let mut ranges = Vec::new();
    let mut start = 0;

    while start < size_bytes {
        let end = (start + chunk_size_bytes - 1).min(size_bytes - 1);
        ranges.push((start, end));
        start = end + 1;
    }

    ranges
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

async fn download_range(
    client: &Client,
    remote_output: &OutputFile,
    target_path: &Path,
    start: u64,
    end: u64,
) -> Result<u64> {
    let expected_size = end - start + 1;
    let download_error = |reason: String| CfmpegError::Download {
        filename: remote_output.filename.clone(),
        reason,
    };

    let response = retry_with_backoff(|| async {
        let response = client
            .get(&remote_output.download_url)
            .header("Range", format!("bytes={start}-{end}"))
            .send()
            .await
            .map_err(|error| download_error(error.to_string()))?;

        if response.status().as_u16() != 206 {
            return Err(download_error(format!(
                "range {start}-{end} failed with status {}",
                response.status()
            )));
        }

        Ok(response)
    })
    .await?;

    let bytes = response
        .bytes()
        .await
        .map_err(|error| download_error(error.to_string()))?;

    if bytes.len() as u64 != expected_size {
        return Err(download_error(format!(
            "range {start}-{end} returned {} bytes, expected {expected_size}",
            bytes.len()
        )));
    }

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(target_path)
        .await?;
    file.seek(std::io::SeekFrom::Start(start)).await?;
    file.write_all(&bytes).await?;
    file.flush().await?;

    Ok(expected_size)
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
        .map(|path| format!("file '{}'\n", path.display()))
        .collect::<String>();
    tokio::fs::write(manifest_file.path(), manifest).await?;

    let output = Command::new(ffmpeg)
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-nostdin")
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
        build_download_ranges, download_concurrency, download_range, format_output_urls,
        should_parallel_download, BatchFiles,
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
        assert_eq!(build_download_ranges(10, 4), vec![(0, 3), (4, 7), (8, 9)]);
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
            download_range(&client, &remote_output, &target, 0, midpoint - 1),
            download_range(
                &client,
                &remote_output,
                &target,
                midpoint,
                total_size as u64 - 1,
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
}
