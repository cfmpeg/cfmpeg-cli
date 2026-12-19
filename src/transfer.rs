use crate::error::Result;
use futures::TryStreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::header::CONTENT_LENGTH;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

pub const STREAM_BUFFER_BYTES: usize = 256 * 1024;
/// Limit individual waits while allowing a large transfer to run for hours.
pub const TRANSFER_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

const MAX_ATTEMPTS: u32 = 3;

/// Builds a client for streaming transfers without the API's short request deadline.
pub fn streaming_client() -> Result<Client> {
    Ok(Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .tcp_nodelay(true)
        .user_agent(concat!("cfmpeg/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

/// Starts a signed PUT with caller-provided headers and a content-type fallback.
pub fn signed_put(
    client: &Client,
    url: &str,
    headers: &HashMap<String, String>,
    default_content_type: &str,
) -> RequestBuilder {
    let mut request = client.put(url);

    for (name, value) in headers {
        // The URL supplies Host and each caller sets the exact body length.
        if name.eq_ignore_ascii_case("host") || name.eq_ignore_ascii_case("content-length") {
            continue;
        }

        request = request.header(name, value);
    }

    if !headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("content-type"))
    {
        request = request.header("Content-Type", default_content_type);
    }

    request
}

/// Reopen and seek on each attempt. Even a large multipart plan needs only
/// one bounded stream per active PUT, and a retry sends the same byte range.
pub async fn put_bytes(
    path: &Path,
    start: u64,
    length: u64,
    idle_timeout: Duration,
    request: impl Fn() -> RequestBuilder,
) -> std::result::Result<Response, TransferError> {
    retry_transfer(|| async {
        let mut file = tokio::fs::File::open(path).await?;
        if start != 0 {
            file.seek(std::io::SeekFrom::Start(start)).await?;
        }
        send_upload(request(), file, length, idle_timeout).await
    })
    .await
}

async fn send_upload(
    request: RequestBuilder,
    file: tokio::fs::File,
    length: u64,
    idle_timeout: Duration,
) -> std::result::Result<Response, TransferError> {
    let (progress, mut activity) = tokio::sync::watch::channel(0u64);
    let body = ReaderStream::with_capacity(file.take(length), STREAM_BUFFER_BYTES)
        .inspect_ok(move |chunk| progress.send_modify(|sent| *sent += chunk.len() as u64));
    let send = request
        .header(CONTENT_LENGTH, length)
        .body(reqwest::Body::wrap_stream(body))
        .send();
    tokio::pin!(send);

    // Keep the same request alive while its body advances. Once the reader
    // closes, only the server's response (or the idle timeout) remains.
    let mut streaming = true;
    let response = loop {
        tokio::select! {
            response = &mut send => break response?,
            changed = activity.changed(), if streaming => streaming = changed.is_ok(),
            _ = tokio::time::sleep(idle_timeout) => return Err(TransferError::Timeout),
        }
    };
    if !response.status().is_success() {
        return Err(TransferError::Status(response.status()));
    }
    let read = *activity.borrow();
    if read != length {
        return Err(TransferError::Incomplete(format!(
            "read {read} bytes, expected {length}"
        )));
    }
    Ok(response)
}

/// Failure of one attempt at an idempotent storage operation.
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error(transparent)]
    Http(reqwest::Error),
    #[error("unexpected status {0}")]
    Status(StatusCode),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Incomplete(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("timed out waiting for transfer progress")]
    Timeout,
}

impl From<reqwest::Error> for TransferError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(error.without_url())
    }
}

impl TransferError {
    fn retryable(&self) -> bool {
        match self {
            Self::Http(error) => !error.is_builder() && !error.is_redirect(),
            Self::Status(status) => {
                status.is_server_error()
                    || matches!(
                        *status,
                        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                    )
            }
            Self::Invalid(_) => false,
            Self::Incomplete(_) | Self::Timeout => true,
            Self::Io(_) => false,
        }
    }
}

/// Retries transient storage failures, including interruptions while reading the body.
pub async fn retry_transfer<T>(
    mut attempt: impl AsyncFnMut() -> std::result::Result<T, TransferError>,
) -> std::result::Result<T, TransferError> {
    let mut tries = 1;
    loop {
        match attempt().await {
            Err(error) if tries < MAX_ATTEMPTS && error.retryable() => {
                tokio::time::sleep(Duration::from_millis(500 * 2u64.pow(tries - 1))).await;
                tries += 1;
            }
            result => return result,
        }
    }
}

pub fn transfer_progress_bar(verb: &str, total_bytes: u64, message: String) -> ProgressBar {
    let progress = ProgressBar::new(total_bytes);
    progress.set_style(
        ProgressStyle::with_template(&format!(
            "  {verb} {{msg}} {{bar:40.cyan/blue}} {{bytes}}/{{total_bytes}}"
        ))
        .expect("progress template")
        .progress_chars("##-"),
    );
    progress.set_message(message);
    progress
}

pub fn file_name_or(path: &Path, fallback: &str) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(fallback)
        .to_string()
}

#[cfg(test)]
type RecordedRequests = Vec<(String, Vec<u8>)>;

#[cfg(test)]
pub async fn mock_storage(
    responses: Vec<&'static str>,
) -> (String, tokio::task::JoinHandle<RecordedRequests>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut stalled = Vec::new();
        let mut requests = Vec::new();
        for response in responses {
            let (socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut reader = BufReader::new(socket);
            let mut headers = String::new();
            while reader.read_line(&mut headers).await.unwrap() > 2 {}
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            requests.push((headers, body));
            // An empty reply keeps this socket open until the retry arrives.
            if response.is_empty() {
                stalled.push(reader);
                continue;
            }
            let (status, rest) = response.split_once("\r\n").unwrap();
            let reply = format!("HTTP/1.1 {status}\r\nConnection: close\r\n{rest}");
            reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
        requests
    });
    (url, task)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{CONTENT_TYPE, HOST};
    use reqwest::Method;

    #[tokio::test]
    async fn upload_times_out_when_the_server_stops_responding() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::builder().no_proxy().build().unwrap();
        let request = client.put(format!("http://{}", listener.local_addr().unwrap()));
        let file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        // Let the OS accept the connection without sending a response.
        let result = send_upload(request, file, 0, std::time::Duration::from_millis(100)).await;
        assert!(matches!(result, Err(TransferError::Timeout)));
    }

    #[tokio::test]
    async fn retries_stop_after_three_attempts_or_a_permanent_status() {
        for (status, expected) in [
            (StatusCode::SERVICE_UNAVAILABLE, 3),
            (StatusCode::FORBIDDEN, 1),
        ] {
            let mut attempts = 0;
            let error = retry_transfer(|| {
                attempts += 1;
                std::future::ready(Err::<(), _>(TransferError::Status(status)))
            })
            .await
            .unwrap_err();
            assert!(matches!(error, TransferError::Status(code) if code == status));
            assert_eq!(attempts, expected);
        }
    }

    #[test]
    fn signed_put_keeps_the_url_and_required_headers() {
        let client = streaming_client().unwrap();
        let url = "https://storage.example/input?signature=a%2Bb";
        let headers = HashMap::from([
            ("hOsT".to_string(), "different.example".to_string()),
            ("Content-Length".to_string(), "8".to_string()),
            ("x-signed".to_string(), "required".to_string()),
            ("cOnTeNt-TyPe".to_string(), "video/quicktime".to_string()),
        ]);

        let request = signed_put(&client, url, &headers, "video/mp4")
            .header("Content-Length", 8)
            .build()
            .unwrap();

        assert_eq!(request.method(), Method::PUT);
        assert_eq!(request.url().as_str(), url);
        assert!(request.headers().get(HOST).is_none());
        assert_eq!(
            request.headers().get_all("content-length").iter().count(),
            1
        );
        assert_eq!(request.headers()["x-signed"], "required");
        assert_eq!(request.headers().get_all(CONTENT_TYPE).iter().count(), 1);
        assert_eq!(request.headers()[CONTENT_TYPE], "video/quicktime");

        let request = signed_put(&client, url, &HashMap::new(), "video/mp4")
            .build()
            .unwrap();
        assert_eq!(request.headers()[CONTENT_TYPE], "video/mp4");
    }
}
