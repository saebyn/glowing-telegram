//! Independent recording-preparation worker.
//!
//! It reads one authorized S3 recording, validates exact source identity,
//! emits frame-preserving HLS, source metadata, keyframes and (when present)
//! audio with waveform and silence, then writes a versioned result manifest last.

use std::collections::BTreeMap;
use std::env;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use aws_config::BehaviorVersion;
use aws_sdk_s3::Client as S3Client;
use aws_sdk_s3::primitives::ByteStream;
use tokio::io::AsyncWriteExt;
use types::ingestion::{
    IngestionArtifacts, IngestionContractVersion, IngestionKeyframe,
    RecordingIngestionManifest, RecordingIngestionRequest,
};

mod media;

const METADATA_VERSION: &str = "v1.1.0";
const HLS_VERSION: &str = "v1.3.0";
const AUDIO_VERSION: &str = "v1.0.0";
const PEAKS_VERSION: &str = "v1.0.0";
const SILENCE_VERSION: &str = "v1.0.0";
const KEYFRAMES_VERSION: &str = "v1.0.0";

#[derive(Debug)]
struct Config {
    source_bucket: String,
    artifacts_bucket: String,
    source_prefix: String,
    artifacts_prefix: String,
}

impl Config {
    fn from_env() -> Result<Self> {
        let source_bucket =
            env::var("SOURCE_BUCKET").context("SOURCE_BUCKET missing")?;
        let artifacts_bucket = env::var("ARTIFACTS_BUCKET")
            .context("ARTIFACTS_BUCKET missing")?;
        let source_prefix =
            env::var("SOURCE_PREFIX").context("SOURCE_PREFIX missing")?;
        let artifacts_prefix = env::var("ARTIFACTS_PREFIX")
            .context("ARTIFACTS_PREFIX missing")?;
        for (name, value) in [
            ("SOURCE_BUCKET", source_bucket.as_str()),
            ("ARTIFACTS_BUCKET", artifacts_bucket.as_str()),
        ] {
            ensure!(!value.trim().is_empty(), "{name} is empty");
        }
        for (name, value) in [
            ("SOURCE_PREFIX", source_prefix.as_str()),
            ("ARTIFACTS_PREFIX", artifacts_prefix.as_str()),
        ] {
            ensure!(
                safe_prefix(value),
                "{name} is not a safe nonempty key prefix"
            );
        }
        Ok(Self {
            source_bucket,
            artifacts_bucket,
            source_prefix,
            artifacts_prefix,
        })
    }
}

/// A namespace prefix is never empty and has no unsafe path components.
fn safe_prefix(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('/')
        && !value.ends_with('/')
        && !value.contains(['\\', '\0'])
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// IDs are opaque to processing but must be safe if used as key components.
fn safe_key_component(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
        })
}

fn artifact_root(
    config: &Config,
    request: &RecordingIngestionRequest,
) -> Result<String> {
    for (label, id) in [
        ("tenant ID", request.tenant_id.as_str()),
        ("recording ID", request.recording_id.as_str()),
        ("job ID", request.job_id.as_str()),
    ] {
        ensure!(
            safe_key_component(id),
            "invalid {label} for artifact namespace"
        );
    }
    ensure!(
        request
            .source
            .key
            .starts_with(&format!("{}/", config.source_prefix)),
        "source key is outside the configured source prefix"
    );
    Ok(format!(
        "{}/{}/{}/{}",
        config.artifacts_prefix,
        request.tenant_id,
        request.recording_id,
        request.job_id
    ))
}

async fn verify_source(
    s3: &S3Client,
    config: &Config,
    request: &RecordingIngestionRequest,
) -> Result<()> {
    let response = s3
        .head_object()
        .bucket(&config.source_bucket)
        .key(&request.source.key)
        .send()
        .await
        .context("source object not available for ingestion")?;
    let length = response
        .content_length()
        .context("source object has no size")?;
    let size =
        u64::try_from(length).context("source object has invalid size")?;
    ensure!(
        size == request.source.size_bytes,
        "source size changed after ingestion request"
    );
    ensure!(
        response.e_tag() == Some(request.source.etag.as_str()),
        "source ETag changed after ingestion request"
    );
    Ok(())
}

async fn download_source(
    s3: &S3Client,
    config: &Config,
    request: &RecordingIngestionRequest,
    path: &Path,
) -> Result<()> {
    let response = s3
        .get_object()
        .bucket(&config.source_bucket)
        .key(&request.source.key)
        .if_match(&request.source.etag)
        .send()
        .await
        .context("source changed or expired before download")?;
    let mut reader = response.body.into_async_read();
    let mut output = tokio::fs::File::create(path).await?;
    let size = tokio::io::copy(&mut reader, &mut output).await?;
    output.flush().await?;
    ensure!(
        size == request.source.size_bytes,
        "downloaded source length does not match the upload"
    );
    Ok(())
}

async fn upload_file(
    s3: &S3Client,
    bucket: &str,
    key: &str,
    path: &Path,
    content_type: &str,
) -> Result<()> {
    s3.put_object()
        .bucket(bucket)
        .key(key)
        .if_none_match("*")
        .content_type(content_type)
        .body(ByteStream::from_path(path).await?)
        .send()
        .await
        .with_context(|| format!("could not upload output artifact {key}"))?;
    Ok(())
}

async fn process(
    s3: &S3Client,
    config: &Config,
    request: &RecordingIngestionRequest,
) -> Result<String> {
    request
        .validate()
        .map_err(|message| anyhow::anyhow!("{message}"))?;
    let root = artifact_root(config, request)?;
    verify_source(s3, config, request).await?;

    let temp = tempfile::Builder::new()
        .prefix("attempt-")
        .rand_bytes(24)
        .tempdir()?;
    let attempt = temp
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .context("missing scratch attempt ID")?;
    let artifact_dir = format!("{root}/{attempt}");
    let source_path = temp.path().join("source.recording");
    download_source(s3, config, request, &source_path).await?;
    let prepared = media::prepare(&source_path, temp.path()).await?;
    let hls = prepared.hls;

    let hls_prefix = format!("{artifact_dir}/hls/{HLS_VERSION}");
    for segment in &hls.segments {
        let file_path = Path::new(&segment.path);
        let name = file_path
            .file_name()
            .and_then(|value| value.to_str())
            .context("invalid HLS segment name")?;
        ensure!(
            name.ends_with(".ts")
                && safe_key_component(name.trim_end_matches(".ts")),
            "invalid HLS segment filename"
        );
        let key = format!("{hls_prefix}/{name}");
        upload_file(
            s3,
            &config.artifacts_bucket,
            &key,
            file_path,
            "video/MP2T",
        )
        .await?;
    }

    let hls_playlist_key = format!("{hls_prefix}/index.m3u8");
    upload_file(
        s3,
        &config.artifacts_bucket,
        &hls_playlist_key,
        Path::new(&hls.playlist_path),
        "application/vnd.apple.mpegurl",
    )
    .await?;

    let mut ingestion_versions = BTreeMap::from([
        ("metadata".to_string(), METADATA_VERSION.to_string()),
        ("transcode_hls".to_string(), HLS_VERSION.to_string()),
    ]);
    let (audio_key, waveform_key, silence_intervals) = if let Some(audio) =
        prepared.audio
    {
        let audio_key =
            format!("{artifact_dir}/audio/{AUDIO_VERSION}/audio.wav");
        upload_file(
            s3,
            &config.artifacts_bucket,
            &audio_key,
            &audio.wav,
            "audio/wav",
        )
        .await?;
        let waveform_key =
            format!("{artifact_dir}/peaks/{PEAKS_VERSION}/peaks.json");
        upload_file(
            s3,
            &config.artifacts_bucket,
            &waveform_key,
            &audio.waveform,
            "application/json",
        )
        .await?;
        ingestion_versions.insert("audio_upload".into(), AUDIO_VERSION.into());
        ingestion_versions.insert("peaks".into(), PEAKS_VERSION.into());
        ingestion_versions.insert("silence".into(), SILENCE_VERSION.into());
        (Some(audio_key), Some(waveform_key), audio.silence)
    } else {
        (None, None, Vec::new())
    };
    let mut keyframes = Vec::with_capacity(prepared.keyframes.len());
    for image in prepared.keyframes {
        let key = format!(
            "{artifact_dir}/keyframes/{KEYFRAMES_VERSION}/frame-{:06}.png",
            image.frame
        );
        upload_file(
            s3,
            &config.artifacts_bucket,
            &key,
            &image.path,
            "image/png",
        )
        .await?;
        keyframes.push(IngestionKeyframe {
            frame: image.frame,
            key,
        });
    }
    ingestion_versions.insert("keyframes".into(), KEYFRAMES_VERSION.into());

    let manifest = RecordingIngestionManifest {
        contract_version: IngestionContractVersion::V1,
        tenant_id: request.tenant_id.clone(),
        recording_id: request.recording_id.clone(),
        job_id: request.job_id.clone(),
        source: request.source.clone(),
        metadata: prepared.metadata,
        artifacts: IngestionArtifacts {
            hls_playlist_key,
            audio_key,
            waveform_key,
            keyframes,
            silence_intervals,
        },
        ingestion_versions,
    };
    manifest
        .validate_against(request)
        .map_err(|message| anyhow::anyhow!("{message}"))?;

    // This is the commit record for successful processing. The Step Functions
    // job may only report success after the manifest PUT has completed.
    let manifest_key = format!("{root}/result.json");
    let result = s3
        .put_object()
        .bucket(&config.artifacts_bucket)
        .key(&manifest_key)
        .if_none_match("*")
        .content_type("application/json")
        .body(ByteStream::from(serde_json::to_vec(&manifest)?))
        .send()
        .await;
    // The artifact role is write-only: don't claim success for an existing
    // manifest we cannot validate against this request. The host can reconcile
    // a lost completion by validating the committed manifest itself.
    result.map_err(|error| {
        let exists = error
            .raw_response()
            .is_some_and(|reply| reply.status().as_u16() == 412);
        let context = if exists {
            "result manifest already committed; host reconciliation required"
        } else {
            "failed to write result manifest"
        };
        anyhow::Error::new(error).context(context)
    })?;
    Ok(manifest_key)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let mut args = env::args();
    let _program = args.next();
    let request_json = args
        .next()
        .context("usage: recording_ingestor '<request-json>'")?;
    if args.next().is_some() {
        bail!("expected exactly one JSON request argument");
    }
    let request: RecordingIngestionRequest =
        serde_json::from_str(&request_json)
            .context("invalid ingestion request")?;
    let config = Config::from_env()?;
    let aws_config =
        aws_config::defaults(BehaviorVersion::latest()).load().await;
    let s3 = S3Client::new(&aws_config);

    let manifest_key = process(&s3, &config, &request).await?;
    tracing::info!(
        job_id = %request.job_id,
        manifest_key = %manifest_key,
        "recording preparation completed"
    );
    Ok(())
}

#[cfg(test)]
mod media_tests;

#[cfg(test)]
mod publication_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use types::ingestion::IngestionSource;

    fn config() -> Config {
        Config {
            source_bucket: "incoming".to_string(),
            artifacts_bucket: "processed".to_string(),
            source_prefix: "uploads".to_string(),
            artifacts_prefix: "jobs".to_string(),
        }
    }

    fn request() -> RecordingIngestionRequest {
        RecordingIngestionRequest {
            contract_version: IngestionContractVersion::V1,
            tenant_id: "tenant-1".to_string(),
            recording_id: "recording-1".to_string(),
            job_id: "job-1".to_string(),
            source: IngestionSource {
                key: "uploads/tenant-1/recording-1/source.mkv".to_string(),
                size_bytes: 100,
                etag: "\"etag\"".to_string(),
            },
        }
    }

    #[test]
    fn refuses_unsafe_job_ids_and_source_namespace_escape() {
        assert_eq!(
            artifact_root(&config(), &request()).unwrap(),
            "jobs/tenant-1/recording-1/job-1"
        );
        let mut input = request();
        input.job_id = "../other".to_string();
        assert!(artifact_root(&config(), &input).is_err());

        let mut input = request();
        input.source.key = "other/tenant-1/file.mkv".to_string();
        assert!(artifact_root(&config(), &input).is_err());
    }

    #[test]
    fn prefixes_must_be_safe_and_nonempty() {
        for invalid in
            ["", "/", "uploads/", "/uploads", "a//b", "a/../b", "a\\b"]
        {
            assert!(!safe_prefix(invalid), "{invalid}");
        }
        assert!(safe_prefix("uploads"));
        assert!(safe_prefix("artifacts/jobs"));
        assert!(safe_key_component("ten-ant_123"));
        assert!(!safe_key_component("tenant/123"));
        assert!(!safe_key_component("abc.def"));
    }
}
