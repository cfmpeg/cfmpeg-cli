use crate::error::Result;
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::{Client, RequestBuilder};
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::time::Duration;

pub const STREAM_BUFFER_BYTES: usize = 256 * 1024;

const MAX_RETRIES: u32 = 3;

/// Builds a client for streaming transfers without the API's short request deadline.
pub fn streaming_client() -> Result<Client> {
    Ok(Client::builder()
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
        if name.eq_ignore_ascii_case("host") {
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

pub async fn retry_with_backoff<T, F, Fut>(mut attempt: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut retry = 0;

    loop {
        match attempt().await {
            Ok(value) => return Ok(value),
            Err(error) if retry == MAX_RETRIES - 1 => return Err(error),
            Err(_) => {}
        }

        tokio::time::sleep(Duration::from_millis(500 * 2u64.pow(retry))).await;
        retry += 1;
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
mod tests {
    use super::*;
    use reqwest::header::{CONTENT_TYPE, HOST};
    use reqwest::Method;

    #[test]
    fn signed_put_keeps_the_url_and_required_headers() {
        let client = streaming_client().unwrap();
        let url = "https://storage.example/input?signature=a%2Bb";
        let headers = HashMap::from([
            ("hOsT".to_string(), "different.example".to_string()),
            ("x-signed".to_string(), "required".to_string()),
            ("cOnTeNt-TyPe".to_string(), "video/quicktime".to_string()),
        ]);

        let request = signed_put(&client, url, &headers, "video/mp4")
            .build()
            .unwrap();

        assert_eq!(request.method(), Method::PUT);
        assert_eq!(request.url().as_str(), url);
        assert!(request.headers().get(HOST).is_none());
        assert_eq!(request.headers()["x-signed"], "required");
        assert_eq!(request.headers().get_all(CONTENT_TYPE).iter().count(), 1);
        assert_eq!(request.headers()[CONTENT_TYPE], "video/quicktime");

        let request = signed_put(&client, url, &HashMap::new(), "video/mp4")
            .build()
            .unwrap();
        assert_eq!(request.headers()[CONTENT_TYPE], "video/mp4");
    }
}
