use crate::config::Config;
use crate::error::{describe_http_error, CfmpegError, Result};
use crate::remote::RemoteExecutionOptions;
use reqwest::header::CONTENT_TYPE;
use reqwest::{Client, Method, RequestBuilder, Response, Url};
use serde::de::{self, DeserializeOwned, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

#[derive(Clone)]
pub struct ApiClient {
    client: Client,
    base_url: String,
    api_key: String,
}

#[derive(Debug, Serialize)]
pub struct CreateJobRequest {
    pub auto_prepare: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_segmented_upload: bool,
    pub ffmpeg_args: Vec<String>,
    pub inputs: Vec<JobInput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub filter_files: Vec<JobFilterFile>,
    pub outputs: Vec<String>,
    #[serde(skip_serializing_if = "RemoteExecutionOptions::is_empty")]
    pub execution: RemoteExecutionOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_delivery: Option<OutputDeliveryRequest>,
}

#[derive(Debug, Serialize)]
pub struct JobFilterFile {
    pub filename: String,
    pub size_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct JobInput {
    pub filename: String,
    pub size_bytes: u64,
    pub source: InputSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateJobResponse {
    #[serde(default)]
    pub prepared: bool,
    pub job_id: String,
    #[serde(default)]
    pub uploads: Vec<UploadTarget>,
    #[serde(default)]
    pub ingest: JobIngest,
    #[serde(default)]
    pub output_delivery: JobOutputDelivery,
    #[serde(default)]
    pub execution: JobExecution,
}

/// The machine size the server gave a job and what that size costs.
#[derive(Debug, Default, Deserialize)]
pub struct JobExecution {
    /// Left as raw JSON because the server sends an empty list when nothing was resolved.
    #[serde(default)]
    pub resolved: serde_json::Value,
    /// True when the server chose the size because the caller did not.
    #[serde(default)]
    pub sized_automatically: bool,
    #[serde(default)]
    pub per_minute_millicents: Option<u64>,
}

impl JobExecution {
    /// Cores the job runs on, when the server reported them.
    pub fn cpu(&self) -> Option<u64> {
        self.resolved.get("cpu").and_then(serde_json::Value::as_u64)
    }

    /// Memory the job runs with, in MiB, when the server reported it.
    pub fn memory_mb(&self) -> Option<u64> {
        self.resolved
            .get("memory_mb")
            .and_then(serde_json::Value::as_u64)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputSource {
    Local,
    Special,
    Url,
}

#[derive(Debug, Default, Deserialize)]
pub struct JobIngest {
    #[serde(default)]
    pub mode: IngestMode,
    #[serde(default)]
    pub stream_url: Option<String>,
    #[serde(default)]
    pub claim_url: Option<String>,
    #[serde(default)]
    pub input_format: Option<String>,
    #[serde(default)]
    pub stream_strategy: Option<StreamStrategy>,
    #[serde(default)]
    pub segment_duration_seconds: Option<u64>,
}

#[derive(Debug, Default, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IngestMode {
    DirectStream,
    SegmentedUpload,
    #[default]
    Durable,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StreamStrategy {
    Passthrough,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputDeliveryMode {
    ProgressiveBatches,
    #[default]
    #[serde(other)]
    FinalArtifact,
}

#[derive(Debug, Serialize)]
pub struct OutputDeliveryRequest {
    pub mode: OutputDeliveryMode,
}

#[derive(Debug, Default, Deserialize)]
pub struct JobOutputDelivery {
    #[serde(default)]
    pub mode: OutputDeliveryMode,
}

#[derive(Debug, Deserialize, Clone)]
pub struct SegmentUploadTarget {
    pub index: u32,
    pub upload_url: String,
    #[serde(default, deserialize_with = "deserialize_headers")]
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
pub struct SegmentUploadTargetsResponse {
    #[serde(default)]
    pub targets: Vec<SegmentUploadTarget>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct UploadTarget {
    pub file_id: u64,
    pub filename: String,
    pub upload_url: String,
    pub method: UploadMethod,
    pub part_size: u64,
    pub part_urls: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_headers")]
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UploadMethod {
    Multipart,
    Direct,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Serialize, Default)]
pub struct StartJobRequest {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub multipart_uploads: Vec<CompletedMultipartUpload>,
}

#[derive(Debug, Serialize)]
pub struct CompleteIngestRequest {
    pub segment_count: u32,
}

#[derive(Debug, Serialize)]
pub struct IngestProgressRequest {
    pub uploaded_segment_count: u32,
}

#[derive(Debug, Serialize)]
pub struct SegmentUploadTargetsRequest {
    pub start_index: u32,
    pub count: u32,
}

#[derive(Debug, Serialize, Clone)]
pub struct CompletedMultipartUpload {
    pub file_id: u64,
    pub parts: Vec<CompletedMultipartPart>,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CompletedMultipartPart {
    pub part_number: u32,
    pub etag: String,
}

fn deserialize_headers<'de, D>(
    deserializer: D,
) -> std::result::Result<HashMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct HeadersVisitor;

    impl<'de> Visitor<'de> for HeadersVisitor {
        type Value = HashMap<String, String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an object of header key/value pairs or an empty array")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut headers = HashMap::new();

            while let Some((key, value)) = map.next_entry::<String, String>()? {
                headers.insert(key, value);
            }

            Ok(headers)
        }

        fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(de::Error::custom("headers array must be empty"));
            }

            Ok(HashMap::new())
        }
    }

    deserializer.deserialize_any(HeadersVisitor)
}

#[derive(Debug, Deserialize)]
pub struct JobStatus {
    #[serde(default)]
    pub output: Option<JobOutputResponse>,
    pub job_id: String,
    pub status: JobState,
    #[serde(default)]
    pub progress: Option<JobProgress>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Pending,
    Queued,
    Uploading,
    Processing,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Deserialize, Clone)]
pub struct JobProgress {
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub frame: Option<u64>,
    #[serde(default)]
    pub fps: Option<f64>,
    #[serde(default)]
    pub percent: Option<f64>,
    #[serde(default)]
    pub size_kb: Option<u64>,
    #[serde(default)]
    pub speed: Option<String>,
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default)]
    pub time: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct JobOutputResponse {
    #[serde(default)]
    pub delivery_mode: OutputDeliveryMode,
    #[serde(default)]
    pub complete: bool,
    #[serde(default)]
    pub outputs: Vec<OutputFile>,
    #[serde(default)]
    pub batches: Vec<OutputBatch>,
    pub final_batch_count: Option<u32>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct OutputFile {
    pub filename: String,
    pub download_url: String,
    pub size_bytes: u64,
}

#[derive(Debug, Deserialize, Clone)]
pub struct OutputBatch {
    pub index: u32,
    pub filename: String,
    pub download_url: String,
    pub size_bytes: u64,
}

#[derive(Debug, Deserialize)]
pub struct UsageResponse {
    pub period_start: String,
    pub period_end: String,
    pub cpu_minutes: f64,
    #[serde(default)]
    pub total_cost_millicents: i64,
    pub jobs_count: u64,
    #[serde(default)]
    pub balance_millicents: i64,
    #[serde(default = "default_currency")]
    pub currency: String,
}

#[derive(Debug, Deserialize)]
struct ApiErrorResponse {
    #[serde(alias = "detail", alias = "message")]
    pub error: String,
    #[serde(default)]
    pub code: Option<String>,
}

fn parse_error_response(
    status_code: u16,
    content_type: Option<&str>,
    body: &str,
) -> (String, Option<String>) {
    if let Ok(parsed) = serde_json::from_str::<ApiErrorResponse>(body) {
        return (parsed.error, parsed.code);
    }

    let trimmed = body.trim();
    let is_html = content_type.is_some_and(|value| {
        value.contains("text/html") || value.contains("application/xhtml+xml")
    }) || trimmed.starts_with("<!DOCTYPE html")
        || trimmed.starts_with("<html");

    if is_html {
        let message = if status_code >= 500 {
            "server returned an HTML error page instead of JSON".to_string()
        } else {
            "api returned an unexpected HTML response".to_string()
        };

        return (message, Some("unexpected_html_response".to_string()));
    }

    let single_line = trimmed
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("request failed");

    (truncate_error_message(single_line, 240), None)
}

fn truncate_error_message(message: &str, max_len: usize) -> String {
    if message.chars().count() <= max_len {
        return message.to_string();
    }

    message.chars().take(max_len).collect::<String>() + "..."
}

#[derive(Debug, Deserialize)]
pub struct ProgressEvent {
    #[serde(default)]
    pub output: Option<JobOutputResponse>,
    #[serde(flatten)]
    pub progress: JobProgress,
    pub status: JobState,
    #[serde(default)]
    pub error: Option<String>,
}

const NO_BODY: Option<&()> = None;
const API_TIMEOUT: Duration = Duration::from_secs(30);
const STATUS_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn is_transient_api_error(error: &CfmpegError) -> bool {
    match error {
        CfmpegError::Http(_) | CfmpegError::ApiUnreachable(_) | CfmpegError::InvalidJson(_) => true,
        CfmpegError::Api { status, .. } => matches!(status, 408 | 429 | 500..=599),
        _ => false,
    }
}

// Only replay operations whose effects are safe to repeat. Creating a job
// has no idempotency key and must stay single-shot.
async fn retry_idempotent<T>(request: impl AsyncFn() -> Result<T>) -> Result<T> {
    for delay_ms in [250, 500] {
        match request().await {
            Err(error) if is_transient_api_error(&error) => {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            result => return result,
        }
    }
    request().await
}

impl ApiClient {
    pub fn from_config(config: &Config) -> Result<Self> {
        let api_key = config.require_api_key()?;
        let base_url = config.api_base().trim_end_matches('/').to_owned();
        let client = Client::builder()
            .tcp_nodelay(true)
            .user_agent(format!("cfmpeg/{}", env!("CARGO_PKG_VERSION")))
            .timeout(API_TIMEOUT)
            .build()?;

        Ok(Self {
            client,
            base_url,
            api_key,
        })
    }

    pub async fn create_job(&self, request: &CreateJobRequest) -> Result<CreateJobResponse> {
        let response = self
            .post_request("/jobs", Some(request))
            .send()
            .await
            .map_err(|error| {
                if error.is_connect() || error.is_timeout() {
                    CfmpegError::ApiUnreachable(format!(
                        "{} ({})",
                        self.base_url,
                        describe_http_error(&error)
                    ))
                } else {
                    CfmpegError::from(error)
                }
            })?;

        handle_response(response).await
    }

    pub async fn start_job(&self, job_id: &str, request: &StartJobRequest) -> Result<JobStatus> {
        self.post_job_action(job_id, "start", Some(request), |state| {
            !matches!(state, JobState::Pending | JobState::Uploading)
        })
        .await
    }

    pub async fn prepare_job(&self, job_id: &str) -> Result<JobStatus> {
        self.post(&format!("/jobs/{job_id}/prepare"), NO_BODY).await
    }

    pub async fn cancel_job(&self, job_id: &str) -> Result<JobStatus> {
        let status = self
            .post_job_action(job_id, "cancel", NO_BODY, |state| {
                *state == JobState::Cancelled
            })
            .await?;
        if status.status != JobState::Cancelled {
            return Err(CfmpegError::Protocol(format!(
                "server did not confirm cancellation of job {job_id}"
            )));
        }
        Ok(status)
    }

    pub async fn request_segment_upload_targets(
        &self,
        job_id: &str,
        request: &SegmentUploadTargetsRequest,
    ) -> Result<Vec<SegmentUploadTarget>> {
        let path = format!("/jobs/{job_id}/ingest/segments/upload-targets");
        let payload: SegmentUploadTargetsResponse =
            retry_idempotent(async || self.post(&path, Some(request)).await).await?;

        if payload.targets.len() != request.count as usize
            || payload.targets.iter().enumerate().any(|(offset, target)| {
                request.start_index.checked_add(offset as u32) != Some(target.index)
            })
        {
            return Err(CfmpegError::Protocol(format!(
                "expected {} consecutive segment targets starting at {}",
                request.count, request.start_index
            )));
        }
        Ok(payload.targets)
    }

    pub async fn complete_segmented_ingest(
        &self,
        job_id: &str,
        request: &CompleteIngestRequest,
    ) -> Result<JobStatus> {
        // A prewarmed worker may be processing segments before it knows the
        // final segment count. Only a terminal poll settles an ambiguous reply.
        self.post_job_action(job_id, "ingest/complete", Some(request), |state| {
            matches!(
                state,
                JobState::Completed | JobState::Failed | JobState::Cancelled
            )
        })
        .await
    }

    pub async fn report_segmented_ingest_progress(
        &self,
        job_id: &str,
        request: &IngestProgressRequest,
    ) -> Result<JobStatus> {
        let path = format!("/jobs/{job_id}/ingest/progress");
        retry_idempotent(async || self.post(&path, Some(request)).await).await
    }

    pub async fn get_job_status(&self, job_id: &str) -> Result<JobStatus> {
        self.get(&format!("/jobs/{job_id}")).await
    }

    pub async fn get_job_status_with_output(&self, job_id: &str) -> Result<JobStatus> {
        let status: JobStatus = self
            .get(&format!("/jobs/{job_id}?include_output=1"))
            .await?;
        if status.job_id != job_id {
            return Err(CfmpegError::Protocol(format!(
                "unexpected job id in status for {job_id}"
            )));
        }
        Ok(status)
    }

    /// The server deduplicates these transitions by job ID. If every reply
    /// is lost, check the job once before cancelling it or falling back.
    async fn post_job_action<B: Serialize>(
        &self,
        job_id: &str,
        action: &str,
        body: Option<&B>,
        confirmed_by_poll: impl Fn(&JobState) -> bool,
    ) -> Result<JobStatus> {
        let path = format!("/jobs/{job_id}/{action}");
        // Share one request budget across attempts so a stalled cancellation
        // cannot take three times as long. Reserve a separate, short status check.
        let attempts = retry_idempotent(async || self.post::<JobStatus, _>(&path, body).await);
        let response = tokio::time::timeout(API_TIMEOUT, attempts)
            .await
            .unwrap_or_else(|_| {
                Err(CfmpegError::Http(format!(
                    "{action} timed out for {job_id}"
                )))
            });
        match response {
            Ok(status) if status.job_id != job_id => Err(CfmpegError::Protocol(format!(
                "unexpected job id in {action} response for {job_id}"
            ))),
            Err(error) if is_transient_api_error(&error) => {
                let check = self.get_job_status_with_output(job_id);
                match tokio::time::timeout(STATUS_CHECK_TIMEOUT, check).await {
                    Ok(Ok(status)) if confirmed_by_poll(&status.status) => Ok(status),
                    _ => Err(error),
                }
            }
            result => result,
        }
    }

    /// Authenticates the progress stream on the caller's long-running HTTP client.
    pub fn progress_request(&self, streaming_client: &Client, job_id: &str) -> RequestBuilder {
        self.authenticated_request(
            streaming_client,
            Method::GET,
            &format!("/jobs/{job_id}/stream"),
        )
    }

    pub fn should_stream_progress(&self) -> bool {
        let Ok(url) = Url::parse(&self.base_url) else {
            return true;
        };

        let Some(host) = url.host_str() else {
            return true;
        };

        !matches!(host, "127.0.0.1" | "localhost" | "[::1]")
    }

    pub async fn get_outputs(&self, job_id: &str) -> Result<JobOutputResponse> {
        self.get(&format!("/jobs/{job_id}/output")).await
    }

    pub async fn get_output_batches(&self, job_id: &str) -> Result<JobOutputResponse> {
        let path = format!("/jobs/{job_id}/output-batches");
        retry_idempotent(async || self.get(&path).await).await
    }

    pub async fn get_usage(&self) -> Result<UsageResponse> {
        self.get("/usage").await
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let response = self
            .authenticated_request(&self.client, Method::GET, path)
            .send()
            .await?;

        handle_response(response).await
    }

    fn authenticated_request(&self, client: &Client, method: Method, path: &str) -> RequestBuilder {
        client
            .request(method, format!("{}{path}", self.base_url))
            .bearer_auth(&self.api_key)
    }

    async fn post<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        body: Option<&B>,
    ) -> Result<T> {
        let response = self.post_request(path, body).send().await?;

        handle_response(response).await
    }

    fn post_request<B: Serialize>(&self, path: &str, body: Option<&B>) -> RequestBuilder {
        let request = self.authenticated_request(&self.client, Method::POST, path);

        match body {
            Some(body) => request.json(body),
            None => request,
        }
    }
}

async fn handle_response<T: DeserializeOwned>(response: Response) -> Result<T> {
    if response.status().is_success() {
        // A proxy may truncate the body or return HTML with status 200. Valid
        // JSON with the wrong schema is still a permanent protocol error.
        let bytes = response.bytes().await?;
        return serde_json::from_slice(&bytes).map_err(|error| {
            if error.is_eof() || error.is_syntax() {
                CfmpegError::InvalidJson(error)
            } else {
                CfmpegError::Protocol(format!("invalid API response: {error}"))
            }
        });
    }

    Err(error_from_response(response).await)
}

pub(crate) async fn error_from_response(response: Response) -> CfmpegError {
    let status_code = response.status().as_u16();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = response.text().await.unwrap_or_default();
    let (message, code) = parse_error_response(status_code, content_type.as_deref(), &body);

    CfmpegError::Api {
        status: status_code,
        code,
        message,
    }
}

fn default_currency() -> String {
    "usd".to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        parse_error_response, ApiClient, CompleteIngestRequest, CompletedMultipartPart,
        CompletedMultipartUpload, CreateJobResponse, IngestMode, JobOutputResponse, JobState,
        JobStatus, OutputDeliveryMode, ProgressEvent, StartJobRequest, StreamStrategy,
        UploadMethod, UploadTarget, UsageResponse,
    };

    use crate::error::CfmpegError;
    use crate::transfer::mock_storage;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::{timeout, Duration};

    fn test_api(base_url: String) -> ApiClient {
        ApiClient {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            base_url,
            api_key: "cfm_testing".into(),
        }
    }

    async fn local_api() -> (ApiClient, TcpListener) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        (
            test_api(format!("http://{}", listener.local_addr().unwrap())),
            listener,
        )
    }

    async fn reply(listener: &TcpListener, status: u16, body: &str) {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut len = 0;
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap() > 2 {
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = value.trim().parse().unwrap();
            }
            line.clear();
        }
        reader.read_exact(&mut vec![0; len]).await.unwrap();
        let response = format!(
            "HTTP/1.1 {status} Mock\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn job_deadline_interrupts_an_in_flight_poll() {
        let (api, listener) = local_api().await;
        let wait = crate::job::wait_for_completion(&api, &api.client, "job_1", 1);
        let stalled = async {
            let (_socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await
        };
        tokio::select! {
            result = wait => assert!(matches!(result, Err(CfmpegError::JobTimeout(1)))),
            _ = stalled => unreachable!(),
            _ = tokio::time::sleep(Duration::from_secs(3)) => panic!("poll outlived deadline"),
        }
    }

    #[tokio::test]
    async fn retries_a_transient_poll_then_stops_on_a_protocol_error() {
        let (api, listener) = local_api().await;
        let server = async {
            reply(&listener, 408, "").await;
            reply(&listener, 200, r#"{"job_id":"job_1","status":"unknown"}"#).await;
        };
        let wait = crate::job::wait_for_completion(&api, &api.client, "job_1", 3);
        let (result, ()) = timeout(Duration::from_secs(4), async { tokio::join!(wait, server) })
            .await
            .unwrap();
        assert!(matches!(result, Err(CfmpegError::Protocol(_))));
    }

    #[tokio::test]
    async fn rejects_mismatched_status_and_unconfirmed_cancellation() {
        let (api, listener) = local_api().await;
        let (status, ()) = tokio::join!(
            api.get_job_status_with_output("job_1"),
            reply(&listener, 200, r#"{"job_id":"job_2","status":"completed"}"#),
        );
        assert!(matches!(status, Err(CfmpegError::Protocol(_))));
        let (cancel, ()) = tokio::join!(
            api.cancel_job("job_1"),
            reply(
                &listener,
                200,
                r#"{"job_id":"job_1","status":"processing"}"#
            ),
        );
        assert!(matches!(cancel, Err(CfmpegError::Protocol(_))));
    }

    #[tokio::test]
    async fn retries_an_unreadable_start_response_with_the_same_multipart_manifest() {
        let (url, server) = mock_storage(vec![
            "200 OK\r\n\r\n{\"job_id\":\"job_1\",\"status\":\"proce",
            "200 OK\r\nContent-Type: text/html\r\n\r\n<html>gateway</html>",
            "200 OK\r\n\r\n{\"job_id\":\"job_1\",\"status\":\"processing\"}",
        ])
        .await;
        let request = StartJobRequest {
            multipart_uploads: vec![CompletedMultipartUpload {
                file_id: 77,
                parts: vec![CompletedMultipartPart {
                    part_number: 1,
                    etag: "part-1".into(),
                }],
            }],
        };
        let status = test_api(url).start_job("job_1", &request).await.unwrap();
        assert_eq!(status.status, JobState::Processing);
        let expected = serde_json::to_vec(&request).unwrap();
        for (headers, body) in server.await.unwrap() {
            assert!(headers.starts_with("POST /jobs/job_1/start "));
            assert_eq!(body, expected);
        }
    }

    #[tokio::test]
    async fn retries_ingest_completion_with_the_same_count_but_stops_on_conflict() {
        let (url, server) = mock_storage(vec![
            "503 Unavailable\r\n\r\n",
            "200 OK\r\n\r\n{\"job_id\":\"job_1\",\"status\":\"queued\"}",
            "409 Conflict\r\n\r\n{\"error\":\"conflict\"}",
        ])
        .await;
        let api = test_api(url);
        let request = CompleteIngestRequest { segment_count: 17 };
        let status = api
            .complete_segmented_ingest("job_1", &request)
            .await
            .unwrap();
        assert_eq!(status.status, JobState::Queued);
        assert!(matches!(
            api.complete_segmented_ingest("job_1", &request).await,
            Err(CfmpegError::Api { status: 409, .. })
        ));
        for (headers, body) in server.await.unwrap() {
            assert!(headers.starts_with("POST /jobs/job_1/ingest/complete "));
            assert_eq!(body, br#"{"segment_count":17}"#);
        }
    }

    #[tokio::test]
    async fn processing_alone_does_not_confirm_the_segment_count() {
        let (url, server) = mock_storage(vec![
            "503 Unavailable\r\n\r\n",
            "503 Unavailable\r\n\r\n",
            "503 Unavailable\r\n\r\n",
            "200 OK\r\n\r\n{\"job_id\":\"job_1\",\"status\":\"processing\"}",
        ])
        .await;
        let result = test_api(url)
            .complete_segmented_ingest("job_1", &CompleteIngestRequest { segment_count: 17 })
            .await;
        assert!(matches!(result, Err(CfmpegError::Api { status: 503, .. })));
        assert!(server.await.unwrap()[3]
            .0
            .starts_with("GET /jobs/job_1?include_output=1 "));
    }

    #[tokio::test]
    async fn successful_actions_must_confirm_the_right_job() {
        let (url, server) = mock_storage(vec![
            "200 OK\r\n\r\n{\"job_id\":\"job_2\",\"status\":\"completed\"}",
            "200 OK\r\n\r\n{\"job_id\":\"job_2\",\"status\":\"completed\"}",
            "200 OK\r\n\r\n{\"job_id\":\"job_2\",\"status\":\"cancelled\"}",
        ])
        .await;
        let api = test_api(url);
        let request = StartJobRequest {
            multipart_uploads: vec![],
        };
        assert!(matches!(
            api.start_job("job_1", &request).await,
            Err(CfmpegError::Protocol(_))
        ));
        assert!(matches!(
            api.complete_segmented_ingest("job_1", &CompleteIngestRequest { segment_count: 1 })
                .await,
            Err(CfmpegError::Protocol(_))
        ));
        assert!(matches!(
            api.cancel_job("job_1").await,
            Err(CfmpegError::Protocol(_))
        ));
        let requests = server.await.unwrap();
        assert!(requests[0].0.starts_with("POST /jobs/job_1/start "));
        assert!(requests[1]
            .0
            .starts_with("POST /jobs/job_1/ingest/complete "));
        assert!(requests[2].0.starts_with("POST /jobs/job_1/cancel "));
    }

    #[tokio::test]
    async fn recovers_from_transient_batch_listing_errors_but_does_not_retry_expiry() {
        let (api, listener) = local_api().await;
        let server = async {
            reply(&listener, 503, "").await;
            reply(&listener, 200, r#"{"complete":true}"#).await;
            reply(&listener, 410, r#"{"error":"expired"}"#).await;
        };
        let list = async {
            assert!(api.get_output_batches("job_1").await.unwrap().complete);
            assert!(matches!(
                api.get_output_batches("job_1").await,
                Err(CfmpegError::Api { status: 410, .. })
            ));
        };
        timeout(Duration::from_secs(4), async { tokio::join!(list, server) })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn rejects_reordered_signed_targets_before_upload() {
        let (api, listener) = local_api().await;
        let request = super::SegmentUploadTargetsRequest {
            start_index: 4,
            count: 2,
        };
        let (result, ()) = tokio::join!(
            api.request_segment_upload_targets("job_1", &request),
            reply(
                &listener,
                200,
                r#"{"targets":[{"index":5,"upload_url":"five"},{"index":4,"upload_url":"four"}]}"#
            ),
        );
        assert!(matches!(result, Err(CfmpegError::Protocol(_))));
    }

    #[test]
    fn authenticates_the_progress_request_without_authenticating_signed_transfers() {
        let api = ApiClient {
            client: reqwest::Client::new(),
            base_url: "https://api.example.test/v1".to_string(),
            api_key: "cfm_testing".to_string(),
        };
        let streaming_client = crate::transfer::streaming_client().expect("stream client");
        let progress = api
            .progress_request(&streaming_client, "job_123")
            .build()
            .expect("progress request");
        let transfer = streaming_client
            .get("https://storage.example.test/output?signature=fixture")
            .build()
            .expect("transfer request");

        assert_eq!(progress.method(), reqwest::Method::GET);
        assert_eq!(
            progress.url().as_str(),
            "https://api.example.test/v1/jobs/job_123/stream"
        );
        assert_eq!(
            progress.headers()[reqwest::header::AUTHORIZATION],
            "Bearer cfm_testing"
        );
        assert!(!transfer
            .headers()
            .contains_key(reqwest::header::AUTHORIZATION));
    }

    #[test]
    fn deserializes_queued_job_status() {
        let status: JobStatus = serde_json::from_str(
            r#"{
                "job_id": "job_123",
                "status": "queued"
            }"#,
        )
        .expect("queued status should deserialize");

        assert!(matches!(status.status, JobState::Queued));
    }

    #[test]
    fn deserializes_upload_headers() {
        let target: UploadTarget = serde_json::from_str(
            r#"{
                "file_id": 42,
                "filename": "input.mov",
                "upload_url": "https://example.com/upload",
                "method": "direct",
                "part_size": 123,
                "part_urls": [],
                "headers": {
                    "x-test-header": "signed-value"
                }
            }"#,
        )
        .expect("upload target should deserialize");

        assert_eq!(target.file_id, 42);
        assert_eq!(target.method, UploadMethod::Direct);
        assert_eq!(
            target.headers.get("x-test-header").map(String::as_str),
            Some("signed-value")
        );
    }

    #[test]
    fn deserializes_empty_upload_headers_array() {
        let target: UploadTarget = serde_json::from_str(
            r#"{
                "file_id": 7,
                "filename": "input.mov",
                "upload_url": "https://example.com/upload",
                "method": "direct",
                "part_size": 123,
                "part_urls": [],
                "headers": []
            }"#,
        )
        .expect("empty header array should deserialize");

        assert_eq!(target.file_id, 7);
        assert!(target.headers.is_empty());
    }

    #[test]
    fn omits_empty_multipart_uploads_from_start_request() {
        let payload = serde_json::to_value(StartJobRequest::default())
            .expect("start request should serialize");

        assert_eq!(payload, serde_json::json!({}));
    }

    #[test]
    fn serializes_completed_multipart_uploads() {
        let payload = serde_json::to_value(StartJobRequest {
            multipart_uploads: vec![super::CompletedMultipartUpload {
                file_id: 9,
                parts: vec![
                    CompletedMultipartPart {
                        part_number: 2,
                        etag: "\"etag-2\"".to_string(),
                    },
                    CompletedMultipartPart {
                        part_number: 1,
                        etag: "\"etag-1\"".to_string(),
                    },
                ],
            }],
        })
        .expect("start request should serialize");

        assert_eq!(
            payload,
            serde_json::json!({
                "multipart_uploads": [{
                    "file_id": 9,
                    "parts": [
                        {"part_number": 2, "etag": "\"etag-2\""},
                        {"part_number": 1, "etag": "\"etag-1\""}
                    ]
                }]
            })
        );
    }

    #[test]
    fn skips_streaming_progress_for_loopback_hosts() {
        let client = ApiClient {
            client: reqwest::Client::new(),
            base_url: "http://127.0.0.1:8000/v1".to_string(),
            api_key: "cfm_testing".to_string(),
        };

        assert!(!client.should_stream_progress());
        let ipv6 = ApiClient {
            base_url: "http://[::1]:8000/v1".into(),
            ..client
        };
        assert!(!ipv6.should_stream_progress());
    }

    #[test]
    fn streams_progress_for_remote_hosts() {
        let client = ApiClient {
            client: reqwest::Client::new(),
            base_url: "https://cfmpeg.com/v1".to_string(),
            api_key: "cfm_testing".to_string(),
        };

        assert!(client.should_stream_progress());
    }

    #[test]
    fn terminal_progress_event_includes_the_retained_listing() {
        let event: ProgressEvent = serde_json::from_str(r#"{"status":"completed","output":{"complete":true,"outputs":[{"filename":"out.mp4","download_url":"signed","size_bytes":123}]}}"#).unwrap();
        assert_eq!(event.output.unwrap().outputs[0].filename, "out.mp4");
    }

    #[test]
    fn defaults_ingest_mode_to_durable() {
        let response: CreateJobResponse = serde_json::from_str(
            r#"{
                "job_id": "job_123",
                "uploads": []
            }"#,
        )
        .expect("create job response should deserialize");

        assert!(!response.prepared);
        assert_eq!(response.ingest.mode, IngestMode::Durable);
    }

    #[test]
    fn deserializes_direct_stream_ingest_targets() {
        let response: CreateJobResponse = serde_json::from_str(
            r#"{
                "job_id": "job_123",
                "uploads": [],
                "ingest": {
                    "mode": "direct_stream",
                    "stream_url": "https://worker.example.test/stream-highcpu",
                    "claim_url": "https://app.example.test/v1/callbacks/jobs/job_123/stream-claim",
                    "input_format": "mpegts",
                    "stream_strategy": "passthrough"
                }
            }"#,
        )
        .expect("direct stream response should deserialize");

        assert_eq!(response.ingest.mode, IngestMode::DirectStream);
        assert_eq!(
            response.ingest.stream_strategy,
            Some(StreamStrategy::Passthrough)
        );
        assert_eq!(
            response.ingest.stream_url.as_deref(),
            Some("https://worker.example.test/stream-highcpu")
        );
        assert_eq!(response.ingest.input_format.as_deref(), Some("mpegts"));
    }

    #[test]
    fn deserializes_segmented_ingest_targets() {
        let response: CreateJobResponse = serde_json::from_str(
            r#"{
                "job_id": "job_123",
                "uploads": [],
                "ingest": {
                    "mode": "segmented_upload",
                    "segment_duration_seconds": 90
                }
            }"#,
        )
        .expect("segmented ingest response should deserialize");

        assert_eq!(response.ingest.mode, IngestMode::SegmentedUpload);
        assert_eq!(response.ingest.segment_duration_seconds, Some(90));
    }

    #[test]
    fn deserializes_the_size_a_job_was_given() {
        let response: CreateJobResponse = serde_json::from_str(
            r#"{
                "job_id": "job_123",
                "uploads": [],
                "execution": {
                    "requested": [],
                    "resolved": {"profile": "balanced", "cpu": 32, "memory_mb": 131072, "timeout_seconds": 3600},
                    "sized_automatically": true,
                    "per_minute_millicents": 16880
                }
            }"#,
        )
        .expect("sized job response should deserialize");

        assert_eq!(response.execution.cpu(), Some(32));
        assert_eq!(response.execution.memory_mb(), Some(131_072));
        assert!(response.execution.sized_automatically);
        assert_eq!(response.execution.per_minute_millicents, Some(16_880));
    }

    #[test]
    fn tolerates_responses_without_a_resolved_size() {
        let older: CreateJobResponse =
            serde_json::from_str(r#"{"job_id": "job_123", "uploads": []}"#)
                .expect("response without execution should deserialize");
        let empty: CreateJobResponse = serde_json::from_str(
            r#"{"job_id": "job_123", "uploads": [], "execution": {"requested": [], "resolved": []}}"#,
        )
        .expect("response with an empty resolved list should deserialize");

        for response in [older, empty] {
            assert_eq!(response.execution.cpu(), None);
            assert_eq!(response.execution.memory_mb(), None);
            assert!(!response.execution.sized_automatically);
            assert_eq!(response.execution.per_minute_millicents, None);
        }
    }

    #[test]
    fn prefers_json_api_errors() {
        let (message, code) = parse_error_response(
            422,
            Some("application/json"),
            r#"{"error":"The given data was invalid.","code":"validation_error"}"#,
        );

        assert_eq!(message, "The given data was invalid.");
        assert_eq!(code.as_deref(), Some("validation_error"));
    }

    #[test]
    fn summarizes_html_api_errors() {
        let (message, code) = parse_error_response(
            500,
            Some("text/html; charset=UTF-8"),
            "<!DOCTYPE html><html><body><h1>500</h1></body></html>",
        );

        assert_eq!(
            message,
            "server returned an HTML error page instead of JSON"
        );
        assert_eq!(code.as_deref(), Some("unexpected_html_response"));
    }

    #[test]
    fn truncates_plain_text_api_errors() {
        let long_body = "x".repeat(300);
        let (message, code) = parse_error_response(500, Some("text/plain"), &long_body);

        assert_eq!(message.len(), 243);
        assert!(message.ends_with("..."));
        assert_eq!(code, None);
    }

    #[test]
    fn deserializes_progress_event_error_message() {
        let event: ProgressEvent = serde_json::from_str(
            r#"{
                "status": "failed",
                "percent": 42,
                "speed": "0.9x",
                "error": "ffmpeg failed: no such filter"
            }"#,
        )
        .expect("progress event should deserialize");

        assert!(matches!(event.status, JobState::Failed));
        assert_eq!(event.progress.percent, Some(42.0));
        assert_eq!(
            event.error.as_deref(),
            Some("ffmpeg failed: no such filter")
        );
    }

    #[test]
    fn deserializes_final_output_payload_with_shared_contract() {
        let response: JobOutputResponse = serde_json::from_str(
            r#"{
                "delivery_mode": "final_artifact",
                "complete": true,
                "outputs": [{
                    "filename": "output.mp4",
                    "download_url": "https://example.com/output.mp4",
                    "size_bytes": 42
                }],
                "batches": []
            }"#,
        )
        .expect("final output response should deserialize");

        assert_eq!(response.delivery_mode, OutputDeliveryMode::FinalArtifact);
        assert!(response.complete);
        assert_eq!(response.outputs.len(), 1);
        assert!(response.batches.is_empty());
    }

    #[test]
    fn deserializes_progressive_output_payload_with_shared_contract() {
        let response: JobOutputResponse = serde_json::from_str(
            r#"{
                "delivery_mode": "progressive_batches",
                "complete": false,
                "outputs": [],
                "batches": [{
                    "index": 0,
                    "filename": "output_0.batch_00000.mp4",
                    "download_url": "https://example.com/output_0.batch_00000.mp4",
                    "size_bytes": 128
                }]
            }"#,
        )
        .expect("progressive output response should deserialize");

        assert_eq!(
            response.delivery_mode,
            OutputDeliveryMode::ProgressiveBatches
        );
        assert!(!response.complete);
        assert!(response.outputs.is_empty());
        assert_eq!(response.batches.len(), 1);
        assert_eq!(response.batches[0].index, 0);
    }

    #[test]
    fn deserializes_usage_millicent_costs() {
        let response: UsageResponse = serde_json::from_str(
            r#"{
                "period_start": "2026-06-01",
                "period_end": "2026-06-30",
                "cpu_minutes": 0.5,
                "gpu_minutes": 0,
                "total_cost_cents": 0,
                "total_cost_millicents": 369,
                "jobs_count": 3,
                "balance_cents": 4698,
                "balance_millicents": 4698347,
                "currency": "usd"
            }"#,
        )
        .expect("usage response should deserialize");

        assert_eq!(response.total_cost_millicents, 369);
    }
}
