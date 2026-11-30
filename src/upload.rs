//! Upload durable local inputs with a signed PUT or a multipart plan.

use crate::api::{CompletedMultipartPart, UploadMethod, UploadTarget};
use crate::error::{CfmpegError, Result};
use crate::transfer::{file_name_or, retry_with_backoff, signed_put, transfer_progress_bar};
use futures::stream::{self, StreamExt};
use indicatif::ProgressBar;
use reqwest::header::{HeaderMap, CONTENT_LENGTH, ETAG};
use reqwest::Client;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

const MIN_CONCURRENT_UPLOADS: usize = 6;
const MAX_CONCURRENT_UPLOADS: usize = 24;

pub async fn upload_file(
    client: &Client,
    file_path: &Path,
    target: &UploadTarget,
) -> Result<Vec<CompletedMultipartPart>> {
    let file_size = std::fs::metadata(file_path)?.len();
    let filename = file_name_or(file_path, "input");

    let progress = transfer_progress_bar(
        "Uploading",
        file_size,
        if target.filename.is_empty() {
            filename.clone()
        } else {
            target.filename.clone()
        },
    );

    let upload_result = if should_use_multipart(target) {
        multipart_upload(client, file_path, file_size, target, &progress).await
    } else {
        direct_upload(client, file_path, target, &progress)
            .await
            .map(|()| Vec::new())
    };

    match upload_result {
        Ok(parts) => {
            progress.finish_with_message(filename);
            Ok(parts)
        }
        Err(error) => {
            progress.abandon_with_message(filename);
            Err(error)
        }
    }
}

fn should_use_multipart(target: &UploadTarget) -> bool {
    target.method == UploadMethod::Multipart && !target.part_urls.is_empty()
}

async fn direct_upload(
    client: &Client,
    file_path: &Path,
    target: &UploadTarget,
    progress: &ProgressBar,
) -> Result<()> {
    let data_len = tokio::fs::metadata(file_path).await?.len();
    let file = tokio::fs::File::open(file_path).await?;
    let body = reqwest::Body::wrap_stream(ReaderStream::with_capacity(
        file,
        crate::transfer::STREAM_BUFFER_BYTES,
    ));

    let response = signed_put(
        client,
        &target.upload_url,
        &target.headers,
        "application/octet-stream",
    )
    .header(CONTENT_LENGTH, data_len.to_string())
    .body(body)
    .send()
    .await
    .map_err(|error| CfmpegError::Upload {
        filename: file_path.display().to_string(),
        reason: error.to_string(),
    })?;

    if !response.status().is_success() {
        return Err(CfmpegError::Upload {
            filename: file_path.display().to_string(),
            reason: format!("unexpected status {}", response.status()),
        });
    }

    progress.set_position(data_len);

    Ok(())
}

async fn multipart_upload(
    client: &Client,
    file_path: &Path,
    file_size: u64,
    target: &UploadTarget,
    progress: &ProgressBar,
) -> Result<Vec<CompletedMultipartPart>> {
    let part_size = target.part_size as usize;
    let concurrency = multipart_upload_concurrency(target.part_urls.len(), file_size);

    let results: Vec<Result<CompletedMultipartPart>> =
        stream::iter(target.part_urls.iter().enumerate())
            .map(|(part_index, part_url)| async move {
                let chunk = read_chunk(file_path, file_size, part_index, part_size).await?;
                let chunk_size = chunk.len() as u64;
                let part_number = part_index + 1;
                let upload_error = |reason: String| CfmpegError::Upload {
                    filename: file_path.display().to_string(),
                    reason,
                };

                let response = retry_with_backoff(|| async {
                    let response = client
                        .put(part_url)
                        .header("Content-Type", "application/octet-stream")
                        .body(chunk.clone())
                        .send()
                        .await
                        .map_err(|error| {
                            upload_error(format!("part {part_number} failed: {error}"))
                        })?;

                    if !response.status().is_success() {
                        return Err(upload_error(format!(
                            "part {part_number} failed with status {}",
                            response.status()
                        )));
                    }

                    Ok(response)
                })
                .await?;

                let etag = extract_multipart_etag(response.headers()).ok_or_else(|| {
                    upload_error(format!(
                        "part {part_number} succeeded without an ETag header"
                    ))
                })?;
                progress.inc(chunk_size);

                Ok(CompletedMultipartPart {
                    part_number: part_number as u32,
                    etag,
                })
            })
            .buffer_unordered(concurrency)
            .collect()
            .await;

    let mut completed_parts = results.into_iter().collect::<Result<Vec<_>>>()?;
    completed_parts.sort();

    Ok(completed_parts)
}

async fn read_chunk(
    file_path: &Path,
    file_size: u64,
    part_index: usize,
    part_size: usize,
) -> Result<Vec<u8>> {
    let mut file = tokio::fs::File::open(file_path).await?;
    let start = (part_index * part_size) as u64;
    let chunk_size = chunk_size_for_part(file_size, part_index, part_size)?;

    file.seek(std::io::SeekFrom::Start(start)).await?;

    let mut chunk = vec![0; chunk_size];
    file.read_exact(&mut chunk).await?;

    Ok(chunk)
}

fn chunk_size_for_part(file_size: u64, part_index: usize, part_size: usize) -> Result<usize> {
    let start = (part_index * part_size) as u64;

    if start >= file_size {
        return Err(CfmpegError::Upload {
            filename: "input".to_string(),
            reason: format!("part {} starts past end of file", part_index + 1),
        });
    }

    Ok(((file_size - start) as usize).min(part_size))
}

fn multipart_upload_concurrency(part_count: usize, file_size: u64) -> usize {
    let target = if file_size >= 5 * 1024 * 1024 * 1024 {
        MAX_CONCURRENT_UPLOADS
    } else if file_size >= 1024 * 1024 * 1024 {
        16
    } else if file_size >= 256 * 1024 * 1024 {
        8
    } else {
        MIN_CONCURRENT_UPLOADS
    };

    target.min(part_count)
}

fn extract_multipart_etag(headers: &HeaderMap) -> Option<String> {
    headers
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::{chunk_size_for_part, extract_multipart_etag, multipart_upload_concurrency};
    use reqwest::header::{HeaderMap, HeaderValue, ETAG};

    #[test]
    fn extracts_multipart_etag_header() {
        let mut headers = HeaderMap::new();
        headers.insert(ETAG, HeaderValue::from_static("\"etag-123\""));

        assert_eq!(
            extract_multipart_etag(&headers).as_deref(),
            Some("\"etag-123\"")
        );
    }

    #[test]
    fn returns_none_when_multipart_etag_is_missing() {
        let headers = HeaderMap::new();

        assert_eq!(extract_multipart_etag(&headers), None);
    }

    #[test]
    fn computes_full_chunk_sizes_for_non_final_parts() {
        assert_eq!(
            chunk_size_for_part(25 * 1024 * 1024, 0, 10 * 1024 * 1024).unwrap(),
            10 * 1024 * 1024
        );
        assert_eq!(
            chunk_size_for_part(25 * 1024 * 1024, 1, 10 * 1024 * 1024).unwrap(),
            10 * 1024 * 1024
        );
        assert_eq!(
            chunk_size_for_part(25 * 1024 * 1024, 2, 10 * 1024 * 1024).unwrap(),
            5 * 1024 * 1024
        );
    }

    #[test]
    fn scales_upload_concurrency_with_file_size() {
        assert_eq!(multipart_upload_concurrency(2, 512 * 1024 * 1024), 2);
        assert_eq!(multipart_upload_concurrency(6, 128 * 1024 * 1024), 6);
        assert_eq!(multipart_upload_concurrency(12, 512 * 1024 * 1024), 8);
        assert_eq!(multipart_upload_concurrency(20, 2 * 1024 * 1024 * 1024), 16);
        assert_eq!(multipart_upload_concurrency(40, 8 * 1024 * 1024 * 1024), 24);
    }
}
