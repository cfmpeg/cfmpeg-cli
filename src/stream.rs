use crate::api::{error_from_response, JobIngest, StreamStrategy};
use crate::error::{CfmpegError, Result};
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::Client;
use std::path::Path;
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
    if ingest.stream_strategy != Some(StreamStrategy::Passthrough) {
        return Err(CfmpegError::Protocol(
            "unsupported direct stream strategy".to_string(),
        ));
    }

    let file = tokio::fs::File::open(input_path).await?;
    let length = file.metadata().await?.len();
    let body = reqwest::Body::wrap_stream(ReaderStream::with_capacity(
        file,
        crate::transfer::STREAM_BUFFER_BYTES,
    ));
    let response = client
        .post(stream_url)
        .header("X-Cfmpeg-Claim-Url", claim_url)
        .header(CONTENT_TYPE, stream_content_type(input_format))
        .header(CONTENT_LENGTH, length)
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
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::stream_content_type;

    #[test]
    fn uses_mpegts_content_type_for_streamed_ts_inputs() {
        assert_eq!(stream_content_type("mpegts"), "video/mp2t");
    }

    #[test]
    fn falls_back_to_octet_stream_for_unknown_formats() {
        assert_eq!(stream_content_type("unknown"), "application/octet-stream");
    }
}
