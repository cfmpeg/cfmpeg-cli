//! Upload durable local inputs with a signed PUT or a multipart plan.

use crate::api::{CompletedMultipartPart, UploadMethod, UploadTarget};
use crate::error::{CfmpegError, Result};
use crate::transfer::{
    file_name_or, put_bytes, signed_put, transfer_progress_bar, TRANSFER_IDLE_TIMEOUT,
};
use futures::stream::{self, StreamExt, TryStreamExt};
use indicatif::ProgressBar;
use reqwest::header::{HeaderMap, ETAG};
use reqwest::Client;
use std::path::Path;

const MIN_CONCURRENT_UPLOADS: usize = 6;
const MAX_CONCURRENT_UPLOADS: usize = 24;

pub async fn upload_file(
    client: &Client,
    file_path: &Path,
    target: &UploadTarget,
) -> Result<Vec<CompletedMultipartPart>> {
    let original = tokio::fs::metadata(file_path).await?;
    let file_size = original.len();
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

    let upload_result = async {
        let parts = match target.method {
            UploadMethod::Unknown => {
                return Err(CfmpegError::Protocol("unknown upload method".into()))
            }
            UploadMethod::Multipart => {
                multipart_upload(client, file_path, file_size, target, &progress).await?
            }
            UploadMethod::Direct => {
                if target.part_size != 0 && target.part_size != file_size {
                    return Err(CfmpegError::Upload {
                        filename: file_path.display().to_string(),
                        reason: "input size changed after the upload was planned".into(),
                    });
                }
                put_bytes(file_path, 0, file_size, TRANSFER_IDLE_TIMEOUT, || {
                    signed_put(
                        client,
                        &target.upload_url,
                        &target.headers,
                        "application/octet-stream",
                    )
                })
                .await
                .map_err(|error| CfmpegError::Upload {
                    filename: file_path.display().to_string(),
                    reason: error.to_string(),
                })?;
                progress.set_position(file_size);
                Vec::new()
            }
        };
        let current = tokio::fs::metadata(file_path).await?;
        if current.len() != file_size || current.modified().ok() != original.modified().ok() {
            return Err(CfmpegError::Upload {
                filename: file_path.display().to_string(),
                reason: "input changed during upload".into(),
            });
        }
        Ok(parts)
    }
    .await;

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

async fn multipart_upload(
    client: &Client,
    file_path: &Path,
    file_size: u64,
    target: &UploadTarget,
    progress: &ProgressBar,
) -> Result<Vec<CompletedMultipartPart>> {
    let part_size = target.part_size;
    let count = target.part_urls.len();
    if part_size == 0
        || count == 0
        || file_size.div_ceil(part_size) != count as u64
        || u32::try_from(count).is_err()
    {
        return Err(CfmpegError::Protocol(format!(
            "invalid multipart plan for {file_size} bytes: {count} parts of {part_size} bytes"
        )));
    }

    let mut completed_parts: Vec<_> = stream::iter((1u32..).zip(&target.part_urls))
        .map(|(part_number, url)| async move {
            // The validated count guarantees every start is below file_size.
            let start = u64::from(part_number - 1) * part_size;
            let length = part_size.min(file_size - start);
            let upload_error = |reason: String| CfmpegError::Upload {
                filename: file_path.display().to_string(),
                reason: format!("part {part_number} failed: {reason}"),
            };
            let response = put_bytes(file_path, start, length, TRANSFER_IDLE_TIMEOUT, || {
                client
                    .put(url)
                    .header("Content-Type", "application/octet-stream")
            })
            .await
            .map_err(|error| upload_error(error.to_string()))?;
            let etag = extract_multipart_etag(response.headers())
                .ok_or_else(|| upload_error("missing ETag header".into()))?;
            progress.inc(length);
            Ok::<_, CfmpegError>(CompletedMultipartPart { part_number, etag })
        })
        .buffer_unordered(multipart_upload_concurrency(count, file_size))
        .try_collect()
        .await?;
    completed_parts.sort();
    Ok(completed_parts)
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
        .filter(|tag| !tag.trim().is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn target(url: String) -> UploadTarget {
        UploadTarget {
            file_id: 1,
            filename: "input".into(),
            method: UploadMethod::Direct,
            upload_url: url,
            part_size: 0,
            part_urls: Vec::new(),
            headers: Default::default(),
        }
    }

    #[tokio::test]
    async fn direct_upload_replays_the_whole_body_on_transient_failure() {
        let (url, server) = crate::transfer::mock_storage(vec![
            "503 Unavailable\r\nContent-Length: 0\r\n\r\n",
            "200 OK\r\nContent-Length: 0\r\n\r\n",
        ])
        .await;
        let file = tempfile::NamedTempFile::new().unwrap();
        let bytes = vec![42; crate::transfer::STREAM_BUFFER_BYTES + 1];
        std::fs::write(file.path(), &bytes).unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let parts = upload_file(&client, file.path(), &target(url))
            .await
            .unwrap();
        assert!(parts.is_empty());
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        for (headers, body) in requests {
            assert!(headers.starts_with("PUT / HTTP/1.1"));
            assert_eq!(body, bytes);
        }
    }

    #[tokio::test]
    async fn multipart_retries_only_the_failed_range_and_orders_etags() {
        let (url, server) = crate::transfer::mock_storage(vec![
            "503 Unavailable\r\nContent-Length: 0\r\n\r\n",
            "200 OK\r\nETag: first-success\r\nContent-Length: 0\r\n\r\n",
            "200 OK\r\nETag: retry\r\nContent-Length: 0\r\n\r\n",
        ])
        .await;
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"abcdefg").unwrap();
        let target = UploadTarget {
            method: UploadMethod::Multipart,
            part_urls: vec![format!("{url}/1"), format!("{url}/2")],
            part_size: 4,
            ..target(String::new())
        };
        let client = Client::builder().no_proxy().build().unwrap();
        let parts = upload_file(&client, file.path(), &target).await.unwrap();
        let requests = server.await.unwrap();
        assert_eq!(requests[0].0.lines().next(), requests[2].0.lines().next());
        assert_eq!(requests[0].1, requests[2].1);
        assert_ne!(requests[0].1, requests[1].1);
        for (headers, body) in &requests {
            let expected: &[u8] = if headers.starts_with("PUT /1 ") {
                b"abcd"
            } else {
                b"efg"
            };
            assert_eq!(body, expected);
        }
        let mut tags = ["retry", "first-success"];
        if requests[0].0.starts_with("PUT /2 ") {
            tags.reverse();
        }
        assert_eq!(
            parts,
            [
                CompletedMultipartPart {
                    part_number: 1,
                    etag: tags[0].into()
                },
                CompletedMultipartPart {
                    part_number: 2,
                    etag: tags[1].into()
                },
            ]
        );
    }

    #[tokio::test]
    async fn invalid_multipart_plans_fail_before_upload() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"abcdefg").unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        for (size, count) in [(0, 2), (4, 0), (4, 1), (4, 3), (u64::MAX, 2)] {
            let target = UploadTarget {
                method: UploadMethod::Multipart,
                part_size: size,
                part_urls: vec![String::new(); count],
                ..target(String::new())
            };
            assert!(matches!(
                upload_file(&client, file.path(), &target).await,
                Err(CfmpegError::Protocol(_))
            ));
        }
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
