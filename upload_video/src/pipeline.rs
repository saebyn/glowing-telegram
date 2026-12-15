//! Manifest-driven entry point for `YouTubeUploadPipeline`. No episode store.
use std::time::Duration;

use aws_sdk_s3::primitives::ByteStream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{fs::File, io::AsyncWriteExt};

use crate::{
    credentials::{CredentialError, Target},
    youtube::{self, UploadStatus, YouTubeError},
};

#[derive(Deserialize)]
struct PipelineConfig {
    aws_batch_job_id: String,
    staging_bucket: String,
    input_bucket: String,
    input_prefix: String,
    youtube_credentials_function: String,
}

struct PipelineContext {
    config: PipelineConfig,
    s3: aws_sdk_s3::Client,
    lambda: aws_sdk_lambda::Client,
}

impl gt_app::ContextProvider<PipelineConfig> for PipelineContext {
    fn new(
        config: PipelineConfig,
        aws: aws_config::SdkConfig,
    ) -> impl Future<Output = Self> {
        std::future::ready(Self {
            config,
            s3: aws_sdk_s3::Client::new(&aws),
            lambda: aws_sdk_lambda::Client::new(&aws),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    version: u32,
    upload_id: String,
    input_key: String,
    owner_id: String,
    connection_id: String,
    channel_id: String,
    metadata: Metadata,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Metadata {
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    tags: Vec<String>,
    category_id: String,
    privacy_status: Privacy,
    #[serde(default)]
    notify_subscribers: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Privacy {
    Private,
    Unlisted,
    Public,
}

impl Metadata {
    fn video(&self) -> Value {
        json!({
            "snippet": {
                "title": self.title, "description": self.description,
                "tags": self.tags, "categoryId": self.category_id,
            },
            "status": { "privacyStatus": self.privacy_status }
        })
    }
}

impl Manifest {
    fn matches(&self, upload_id: &str, prefix: &str) -> bool {
        self.version == 1
            && self.upload_id == upload_id
            && !prefix.is_empty()
            && prefix.ends_with('/')
            && self.input_key.starts_with(prefix)
            && self.input_key.strip_suffix(".mp4").is_some()
            && self
                .input_key
                .split('/')
                .all(|v| !v.is_empty() && !v.starts_with('.'))
            && !self.owner_id.is_empty()
            && !self.connection_id.is_empty()
            && !self.channel_id.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Failure {
    ReauthorizationRequired,
    ChannelMismatch,
    CredentialsUnavailable,
    MediaUnavailable,
    UploadRejected,
    OutcomeUnknown,
}

struct Worker<'a> {
    lambda: aws_sdk_lambda::Client,
    function: String,
    target: Target<'a>,
    http: reqwest::Client,
}

trait Upload: Send {
    fn token(
        &mut self,
        refresh: bool,
    ) -> impl Future<Output = Result<String, Failure>> + Send;
    fn initiate(
        &mut self,
        token: &str,
        metadata: &Metadata,
        file: &File,
    ) -> impl Future<Output = Result<String, YouTubeError>> + Send;
    fn send(
        &mut self,
        url: &str,
        token: &str,
        file: &mut File,
        offset: i64,
        attempt: i64,
    ) -> impl Future<Output = Result<UploadStatus, YouTubeError>> + Send;
    fn probe(
        &mut self,
        url: &str,
        token: &str,
        size: u64,
        attempt: i64,
    ) -> impl Future<Output = Result<UploadStatus, YouTubeError>> + Send;
}

impl Upload for Worker<'_> {
    async fn token(&mut self, refresh: bool) -> Result<String, Failure> {
        self.target
            .fetch(&self.lambda, &self.function, refresh)
            .await
            .map_err(|reason| match reason {
                CredentialError::Reconnect => Failure::ReauthorizationRequired,
                CredentialError::InvalidTarget => Failure::ChannelMismatch,
                CredentialError::Unavailable => {
                    Failure::CredentialsUnavailable
                }
            })
    }

    async fn initiate(
        &mut self,
        token: &str,
        metadata: &Metadata,
        file: &File,
    ) -> Result<String, YouTubeError> {
        youtube::create_upload_url(
            &self.http,
            token,
            &metadata.video(),
            metadata.notify_subscribers,
            file,
        )
        .await
    }

    async fn send(
        &mut self,
        url: &str,
        token: &str,
        file: &mut File,
        offset: i64,
        attempt: i64,
    ) -> Result<UploadStatus, YouTubeError> {
        youtube::handle_chunked_upload(
            &self.http, file, offset, url, attempt, token,
        )
        .await
    }

    async fn probe(
        &mut self,
        url: &str,
        token: &str,
        size: u64,
        attempt: i64,
    ) -> Result<UploadStatus, YouTubeError> {
        youtube::get_upload_status(&self.http, size, url, token, attempt).await
    }
}

// Refresh only once after an explicit 401. Once media may have reached
// YouTube, reconcile the same session before sending any more bytes.
async fn transfer(
    worker: &mut impl Upload,
    metadata: &Metadata,
    file: &mut File,
) -> Result<String, Failure> {
    let size = file
        .metadata()
        .await
        .map_err(|_| Failure::MediaUnavailable)?
        .len();
    if size == 0 {
        return Err(Failure::MediaUnavailable);
    }
    let mut refreshed = false;
    let mut token = worker.token(false).await?;
    let url = loop {
        match worker.initiate(&token, metadata, file).await {
            Ok(url) if youtube::is_upload_url(&url) => break url,
            Err(YouTubeError::Unauthorized) if !refreshed => {
                token = worker.token(true).await?;
                refreshed = true;
            }
            Err(YouTubeError::Unauthorized) => {
                return Err(Failure::ReauthorizationRequired);
            }
            _ => return Err(Failure::UploadRejected),
        }
    };
    let mut offset = 0;
    let mut probe = false;
    for attempt in 0..6 {
        let status = if probe {
            worker.probe(&url, &token, size, attempt).await
        } else {
            worker.send(&url, &token, file, offset, attempt).await
        };
        match status {
            Ok(UploadStatus::Success { video_id }) => return Ok(video_id),
            Ok(UploadStatus::Unauthorized) if !refreshed => {
                token = worker.token(true).await?;
                refreshed = true;
                probe = true;
            }
            Ok(UploadStatus::Unauthorized) => {
                return Err(Failure::ReauthorizationRequired);
            }
            Ok(UploadStatus::PermanentFailure) if probe => {
                return Err(Failure::OutcomeUnknown);
            }
            Ok(UploadStatus::PermanentFailure) => {
                return Err(Failure::UploadRejected);
            }
            Ok(UploadStatus::TemporaryFailure {
                start_byte,
                wait_time_ms,
            }) => {
                if wait_time_ms > 60_000
                    || u64::try_from(start_byte).map_or(true, |n| n >= size)
                {
                    return Err(Failure::OutcomeUnknown);
                }
                tokio::time::sleep(Duration::from_millis(wait_time_ms)).await;
                token = worker.token(false).await?;
                offset = start_byte;
                probe = false;
            }
            Err(_) if !probe => probe = true,
            Err(_) => return Err(Failure::OutcomeUnknown),
        }
    }
    Err(Failure::OutcomeUnknown)
}

async fn download(
    s3: &aws_sdk_s3::Client,
    bucket: &str,
    key: &str,
) -> Result<File, Box<dyn std::error::Error + Send + Sync>> {
    let response = s3.get_object().bucket(bucket).key(key).send().await?;
    let mut file = File::from_std(tempfile::tempfile()?);
    tokio::io::copy(&mut response.body.into_async_read(), &mut file).await?;
    file.flush().await?;
    Ok(file)
}

pub async fn run(
    upload_id: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let PipelineContext { config, s3, lambda } =
        gt_app::create_app_context().await?;
    let batch_id = &config.aws_batch_job_id;
    for id in [upload_id, batch_id] {
        if id.is_empty()
            || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return Err("Invalid job identity".into());
        }
    }
    let input = s3
        .get_object()
        .bucket(&config.staging_bucket)
        .key(format!("inputs/{upload_id}.json"))
        .send()
        .await?;
    let manifest: Manifest =
        serde_json::from_slice(&input.body.collect().await?.into_bytes())?;
    if !manifest.matches(upload_id, &config.input_prefix) {
        return Err("Invalid upload manifest".into());
    }
    let mut worker = Worker {
        lambda,
        function: config.youtube_credentials_function,
        target: Target {
            owner: &manifest.owner_id,
            connection: &manifest.connection_id,
            channel: &manifest.channel_id,
        },
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?,
    };
    let outcome =
        match download(&s3, &config.input_bucket, &manifest.input_key).await {
            Ok(mut file) => {
                transfer(&mut worker, &manifest.metadata, &mut file).await
            }
            Err(_) => Err(Failure::MediaUnavailable),
        };
    let result = match outcome {
        Ok(id) => json!({ "version": 1, "videoId": id }),
        Err(code) => json!({ "version": 1, "failureCode": code }),
    };
    s3.put_object()
        .bucket(config.staging_bucket)
        .key(format!("results/{upload_id}/{batch_id}.json"))
        .content_type("application/json")
        .body(ByteStream::from(serde_json::to_vec(&result)?))
        .send()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
