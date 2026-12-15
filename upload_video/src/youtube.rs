use std::fmt::{self, Display};

use reqwest::Response;
use reqwest::Url;
use serde_json::Value;
use tokio::io::AsyncSeekExt;
use tracing::instrument;

pub enum UploadStatus {
    Success { video_id: String },
    TemporaryFailure { start_byte: i64, wait_time_ms: u64 },
    PermanentFailure,
    Unauthorized,
}

struct ResponseAttempt {
    response: Response,
    attempts: i64,
}

#[derive(serde::Deserialize)]
struct YouTubeUploadStatusResponse {
    id: String,
}

impl ResponseAttempt {
    const fn new(response: Response, attempts: i64) -> Self {
        Self { response, attempts }
    }

    async fn determine_upload_status(
        self,
    ) -> Result<UploadStatus, YouTubeError> {
        if self.response.status().is_success() {
            let result: YouTubeUploadStatusResponse =
                self.response.json().await?;
            if result.id.trim().is_empty() {
                return Err(YouTubeError::UploadProcess);
            }
            Ok(UploadStatus::Success {
                video_id: result.id,
            })
        } else if self.response.status().as_u16() == 308 {
            let headers = self.response.headers();
            let start_byte = match headers.get("Range") {
                None => 0, // YouTube has not yet accepted any bytes.
                Some(value) => value
                    .to_str()
                    .ok()
                    .and_then(next_byte)
                    .ok_or(YouTubeError::UploadProcess)?,
            };
            let wait_time_ms = retry_delay(
                headers.get("Retry-After").and_then(|v| v.to_str().ok()),
                self.attempts,
                chrono::Utc::now().timestamp_millis(),
            );
            Ok(UploadStatus::TemporaryFailure {
                start_byte,
                wait_time_ms,
            })
        } else if self.response.status() == reqwest::StatusCode::UNAUTHORIZED {
            Ok(UploadStatus::Unauthorized)
        } else if self.response.status().is_server_error() {
            Err(YouTubeError::UploadProcess)
        } else {
            Ok(UploadStatus::PermanentFailure)
        }
    }
}

// Range is inclusive. Resume after the last acknowledged byte.
fn next_byte(range: &str) -> Option<i64> {
    let end = range.strip_prefix("bytes=0-")?;
    if !end.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    end.parse::<i64>().ok()?.checked_add(1)
}

fn retry_delay(value: Option<&str>, attempts: i64, now_ms: i64) -> u64 {
    if let Some(value) = value {
        if let Ok(seconds) = value.parse::<u64>() {
            return seconds.saturating_mul(1000);
        }
        if let Ok(date) = chrono::DateTime::parse_from_rfc2822(value) {
            return u64::try_from(
                date.timestamp_millis().saturating_sub(now_ms),
            )
            .unwrap_or(0);
        }
    }
    BASE_WAIT_TIME << attempts.clamp(0, 12)
}

pub enum YouTubeError {
    Unauthorized,
    Rejected,
    UploadProcess,
    JsonParsing,
    FileIO,
}

impl From<reqwest::Error> for YouTubeError {
    fn from(_: reqwest::Error) -> Self {
        Self::UploadProcess
    }
}

impl From<std::io::Error> for YouTubeError {
    fn from(_: std::io::Error) -> Self {
        Self::FileIO
    }
}

impl From<serde_json::Error> for YouTubeError {
    fn from(_: serde_json::Error) -> Self {
        Self::JsonParsing
    }
}

impl Display for YouTubeError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Unauthorized => write!(f, "YouTube authorization expired"),
            Self::Rejected => write!(f, "YouTube rejected the upload"),
            Self::UploadProcess => {
                write!(f, "Error uploading video to YouTube")
            }
            Self::JsonParsing => {
                write!(f, "Error parsing response from YouTube")
            }
            Self::FileIO => {
                write!(f, "Error reading file")
            }
        }
    }
}

impl std::fmt::Debug for YouTubeError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl std::error::Error for YouTubeError {}

const BASE_WAIT_TIME: u64 = 1000;

#[instrument(skip_all)]
pub async fn get_upload_status(
    http_client: &reqwest::Client,
    file_size: u64,
    upload_url: &str,
    access_token: &str,
    attempts: i64,
) -> Result<UploadStatus, YouTubeError> {
    // get the upload status from the Youtube API
    let response = http_client
        .put(upload_url)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Content-Length", 0)
        .header("Content-Range", format!("bytes */{file_size}"))
        .send()
        .await?;

    ResponseAttempt::new(response, attempts)
        .determine_upload_status()
        .await
}

#[instrument(skip_all)]
pub async fn handle_chunked_upload(
    http_client: &reqwest::Client,
    file: &mut tokio::fs::File,
    start_byte: i64,
    upload_url: &str,
    attempts: i64,
    access_token: &str,
) -> Result<UploadStatus, YouTubeError> {
    let mut request = http_client
        .put(upload_url)
        .header("Content-Type", "video/mp4")
        .header("Authorization", format!("Bearer {access_token}"));

    let file_size = file.metadata().await?.len();

    let offset =
        u64::try_from(start_byte).map_err(|_| YouTubeError::UploadProcess)?;
    if offset >= file_size {
        return Err(YouTubeError::UploadProcess);
    }
    request = request.header("Content-Length", file_size - offset);
    if start_byte > 0 {
        request = request.header(
            "Content-Range",
            format!("bytes {}-{}/{}", start_byte, file_size - 1, file_size),
        );
    }
    file.seek(std::io::SeekFrom::Start(offset)).await?;

    // upload the contents of the video using the upload URL and
    // chunked upload
    let file = file.try_clone().await?;
    let response = request.body(file).send().await?;

    ResponseAttempt::new(response, attempts)
        .determine_upload_status()
        .await
}

#[instrument(skip_all)]
pub async fn upload_to_youtube(
    reqwest_client: &reqwest::Client,
    access_token: &str,
    video_file: &mut tokio::fs::File,
    upload_url: &str,
    start_byte: i64,
    attempts: i64,
) -> Result<UploadStatus, YouTubeError> {
    match handle_chunked_upload(
        reqwest_client,
        video_file,
        start_byte,
        upload_url,
        attempts,
        access_token,
    )
    .await
    {
        Ok(UploadStatus::TemporaryFailure { .. }) => {
            let status = get_upload_status(
                reqwest_client,
                video_file.metadata().await?.len(),
                upload_url,
                access_token,
                attempts,
            )
            .await?;

            Ok(status)
        }
        Ok(other) => Ok(other),
        Err(err) => {
            tracing::error!("Error uploading to YouTube: {:?}", err);
            Ok(UploadStatus::PermanentFailure)
        }
    }
}

pub async fn create_upload_url(
    reqwest_client: &reqwest::Client,
    access_token: &str,
    metadata: &Value,
    notify_subscribers: bool,
    video_file: &tokio::fs::File,
) -> Result<String, YouTubeError> {
    let response = reqwest_client
        .post("https://www.googleapis.com/upload/youtube/v3/videos")
        .query(&[
            ("uploadType", "resumable"),
            ("part", "snippet,status"),
            (
                "notifySubscribers",
                if notify_subscribers { "true" } else { "false" },
            ),
        ])
        .bearer_auth(access_token)
        .header(
            "X-Upload-Content-Length",
            video_file.metadata().await?.len(),
        )
        .header("X-Upload-Content-Type", "video/mp4")
        .json(metadata)
        .send()
        .await?;

    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err(YouTubeError::Unauthorized);
    }
    if !response.status().is_success() {
        return Err(YouTubeError::Rejected);
    }
    response
        .headers()
        .get("Location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .ok_or(YouTubeError::UploadProcess)
}

pub fn is_upload_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && matches!(
                url.host_str(),
                Some("www.googleapis.com" | "youtube.googleapis.com")
            )
            && url.path() == "/upload/youtube/v3/videos"
    })
}

#[test]
fn only_send_tokens_to_youtube_upload_sessions() {
    assert!(is_upload_url(
        "https://www.googleapis.com/upload/youtube/v3/videos?upload_id=abc"
    ));
    assert!(!is_upload_url(
        "https://www.googleapis.com.example/upload/youtube/v3/videos"
    ));
    assert!(!is_upload_url(
        "http://www.googleapis.com/upload/youtube/v3/videos"
    ));
}

#[test]
fn resumes_after_the_last_byte_and_uses_relative_delays() {
    assert_eq!(next_byte("bytes=0-0"), Some(1));
    assert_eq!(next_byte("bytes=0-12345"), Some(12346));
    for bad in [
        "bytes=1-10",
        "bytes=0--1",
        "bytes=0-9223372036854775807",
        "0-123",
    ] {
        assert_eq!(next_byte(bad), None);
    }
    assert_eq!(retry_delay(Some("7"), 1, 0), 7000);
    assert_eq!(
        retry_delay(Some("Thu, 01 Jan 1970 00:00:07 GMT"), 0, 1000),
        6000
    );
    assert_eq!(
        retry_delay(Some("Thu, 01 Jan 1970 00:00:07 GMT"), 0, 9000),
        0
    );
    assert_eq!(retry_delay(None, 3, 0), 8000);
    assert_eq!(retry_delay(None, i64::MAX, 0), 4_096_000);
}

#[tokio::test]
async fn sends_only_the_unacknowledged_bytes_and_requires_a_video_id() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/session", server.local_addr().unwrap());
    let receiver = tokio::spawn(async move {
        for (range, bytes, reply) in [
            ("", "abcdef", "308 Resume Incomplete\r\nRange: bytes=0-2"),
            ("content-range: bytes 3-5/6", "def", "200 OK"),
        ] {
            let (socket, _) = server.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut headers).await.unwrap() > 0);
            }
            let headers = headers.to_lowercase();
            assert!(
                headers
                    .contains(&format!("content-length: {}\r\n", bytes.len()))
            );
            assert!(headers.contains(range));
            let mut body = vec![0; bytes.len()];
            reader.read_exact(&mut body).await.unwrap();
            assert_eq!(body, bytes.as_bytes());
            let response = format!(
                "HTTP/1.1 {reply}\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{{}}"
            );
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    });

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let mut file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
    file.write_all(b"abcdef").await.unwrap();
    file.flush().await.unwrap();
    let status =
        handle_chunked_upload(&client, &mut file, 0, &url, 0, "dummy")
            .await
            .unwrap();
    let UploadStatus::TemporaryFailure { start_byte, .. } = status else {
        panic!("expected partial receipt");
    };
    assert_eq!(start_byte, 3);
    // A 200 response containing {} cannot establish completion.
    assert!(
        handle_chunked_upload(
            &client, &mut file, start_byte, &url, 1, "dummy"
        )
        .await
        .is_err()
    );
    receiver.await.unwrap();
}
