//! Versioned, application-independent contract for preparing one recording.
//!
//! These types describe the *wire format* between an authorized host and a
//! media-processing construct. They do not perform S3 operations, dispatch
//! jobs, or persist application state. See docs/recording-ingestion-contract.md.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Largest exact integer representable by JavaScript's `number` type.
pub const MAX_SAFE_FRAME_COUNT: u64 = 9_007_199_254_740_991;

/// The accepted major version of this recording-preparation contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IngestionContractVersion {
    #[serde(rename = "1.0.0")]
    V1,
}

/// The source is selected and authorized by the host, not the processing worker.
///
/// The bucket itself is a deployment-time construct property, and is not
/// selected by a request. An ETag is an object identity check, not a checksum
/// of the bytes (in particular, multipart ETags are not MD5 digests).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngestionSource {
    pub key: String,
    pub size_bytes: u64,
    pub etag: String,
}

/// One attempt to prepare an individual recording, not a logical stream.
///
/// Host-issued IDs are opaque and must be checked against the authenticated
/// job before submitting work or accepting a completion notification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordingIngestionRequest {
    pub contract_version: IngestionContractVersion,
    pub tenant_id: String,
    pub recording_id: String,
    pub job_id: String,
    pub source: IngestionSource,
}

impl RecordingIngestionRequest {
    /// Structural checks only. The host must additionally authorize the source
    /// prefix and object against the job and tenant; the worker must HEAD the
    /// source and check its size and ETag before reading.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.tenant_id.trim().is_empty()
            || self.recording_id.trim().is_empty()
            || self.job_id.trim().is_empty()
        {
            return Err("tenant, recording, and job IDs are required");
        }
        if !safe_object_key(&self.source.key) {
            return Err("invalid source object key");
        }
        if self.source.size_bytes == 0 {
            return Err("source size must be positive");
        }
        if self.source.etag.trim().is_empty() {
            return Err("source ETag is required");
        }
        Ok(())
    }
}

/// Frame-accurate metadata measured from the original recording, not from
/// duration, nominal frame rate, or preview output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngestionMetadata {
    pub frame_count: u64,
    pub duration_seconds: Option<f64>,
    pub ffprobe_metadata: serde_json::Value,
}

/// A keyframe image and its position in the source recording's native frame
/// coordinates. The value is zero-based and must be less than frame_count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngestionKeyframe {
    pub frame: u64,
    pub key: String,
}

/// Silence interval in recording-local elapsed seconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngestionSilenceInterval {
    pub start_seconds: f64,
    pub end_seconds: f64,
}

/// Object keys are relative to the output bucket supplied to the construct.
/// This data does not contain public URLs or application database identifiers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngestionArtifacts {
    pub hls_playlist_key: String,
    pub audio_key: Option<String>,
    pub waveform_key: Option<String>,
    #[serde(default)]
    pub keyframes: Vec<IngestionKeyframe>,
    #[serde(default)]
    pub silence_intervals: Vec<IngestionSilenceInterval>,
}

/// Successful result written to a durable manifest object in the output bucket.
///
/// An emitted success event is a pointer to this manifest, *not* proof that
/// the receiving application has committed the result to its own database.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordingIngestionManifest {
    pub contract_version: IngestionContractVersion,
    pub tenant_id: String,
    pub recording_id: String,
    pub job_id: String,
    pub source: IngestionSource,
    pub metadata: IngestionMetadata,
    pub artifacts: IngestionArtifacts,
    /// Completed step versions, with the same step names used by legacy
    /// ingestion (e.g. metadata, transcode_hls, audio_upload, peaks).
    pub ingestion_versions: BTreeMap<String, String>,
}

impl RecordingIngestionManifest {
    /// Validate the result before publishing it or committing it to host state.
    /// The host must also check that each artifact key belongs to the authorized
    /// job's output prefix and that the objects actually exist.
    pub fn validate_against(
        &self,
        request: &RecordingIngestionRequest,
    ) -> Result<(), &'static str> {
        request.validate()?;
        if self.contract_version != request.contract_version
            || self.tenant_id != request.tenant_id
            || self.recording_id != request.recording_id
            || self.job_id != request.job_id
            || self.source != request.source
        {
            return Err("result does not belong to the requested recording and source");
        }
        if self.metadata.frame_count == 0 || self.metadata.frame_count > MAX_SAFE_FRAME_COUNT {
            return Err("frame count must be positive and safely representable");
        }
        if !self.metadata.ffprobe_metadata.is_object() {
            return Err("ffprobe metadata must be an object");
        }
        if self
            .metadata
            .duration_seconds
            .is_some_and(|seconds| !seconds.is_finite() || seconds <= 0.0)
        {
            return Err("invalid duration");
        }
        if !safe_object_key(&self.artifacts.hls_playlist_key) {
            return Err("missing or invalid HLS playlist key");
        }
        for key in [&self.artifacts.audio_key, &self.artifacts.waveform_key]
            .into_iter()
            .flatten()
        {
            if !safe_object_key(key) {
                return Err("invalid output artifact key");
            }
        }
        for frame in &self.artifacts.keyframes {
            if frame.frame >= self.metadata.frame_count || !safe_object_key(&frame.key) {
                return Err("invalid source keyframe");
            }
        }
        for interval in &self.artifacts.silence_intervals {
            if !interval.start_seconds.is_finite()
                || !interval.end_seconds.is_finite()
                || interval.start_seconds < 0.0
                || interval.end_seconds <= interval.start_seconds
            {
                return Err("invalid silence interval");
            }
        }
        for step in ["metadata", "transcode_hls"] {
            if self.ingestion_versions.get(step).is_none_or(|v| v.trim().is_empty()) {
                return Err("required ingestion step version is missing");
            }
        }
        if self
            .ingestion_versions
            .iter()
            .any(|(step, version)| step.trim().is_empty() || version.trim().is_empty())
        {
            return Err("invalid ingestion step version");
        }
        Ok(())
    }
}

/// Success and failure are separate from the host's application persistence.
/// Notifications can be repeated, delayed, or delivered out of order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum IngestionOutcome {
    Succeeded { manifest: IngestionManifestLocation },
    Failed { error: IngestionFailure },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngestionManifestLocation {
    /// Manifest key relative to the construct's configured output bucket.
    pub key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngestionFailure {
    /// Machine-readable error code, e.g. SOURCE_UNAVAILABLE or PROCESSING_FAILED.
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordingIngestionCompletion {
    pub contract_version: IngestionContractVersion,
    pub tenant_id: String,
    pub recording_id: String,
    pub job_id: String,
    pub outcome: IngestionOutcome,
}

impl RecordingIngestionCompletion {
    /// The receiver must still verify the matching durable job and, on
    /// success, download and validate the referenced manifest.
    pub fn validate_against(
        &self,
        request: &RecordingIngestionRequest,
    ) -> Result<(), &'static str> {
        request.validate()?;
        if self.contract_version != request.contract_version
            || self.tenant_id != request.tenant_id
            || self.recording_id != request.recording_id
            || self.job_id != request.job_id
        {
            return Err("completion does not belong to the requested job");
        }
        match &self.outcome {
            IngestionOutcome::Succeeded { manifest } if !safe_object_key(&manifest.key) => {
                Err("invalid result manifest key")
            }
            IngestionOutcome::Failed { error }
                if error.code.trim().is_empty() || error.message.trim().is_empty() =>
            {
                Err("failure requires a code and message")
            }
            _ => Ok(()),
        }
    }
}

fn safe_object_key(key: &str) -> bool {
    !key.is_empty()
        && !key.contains(['\\', '\0'])
        && key.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> RecordingIngestionRequest {
        RecordingIngestionRequest {
            contract_version: IngestionContractVersion::V1,
            tenant_id: "tenant-1".to_string(),
            recording_id: "recording-1".to_string(),
            job_id: "job-1".to_string(),
            source: IngestionSource {
                key: "tenant-1/recording-1/upload-1.mkv".to_string(),
                size_bytes: 1024,
                etag: "\"multipart-etag\"".to_string(),
            },
        }
    }

    fn manifest() -> RecordingIngestionManifest {
        let request = request();
        RecordingIngestionManifest {
            contract_version: request.contract_version,
            tenant_id: request.tenant_id,
            recording_id: request.recording_id,
            job_id: request.job_id,
            source: request.source,
            metadata: IngestionMetadata {
                frame_count: 600,
                duration_seconds: Some(10.0),
                ffprobe_metadata: serde_json::json!({"streams": [], "format": {}}),
            },
            artifacts: IngestionArtifacts {
                hls_playlist_key: "jobs/job-1/hls/index.m3u8".to_string(),
                audio_key: Some("jobs/job-1/audio.wav".to_string()),
                waveform_key: Some("jobs/job-1/peaks.json".to_string()),
                keyframes: vec![IngestionKeyframe {
                    frame: 120,
                    key: "jobs/job-1/keyframes/120.jpg".to_string(),
                }],
                silence_intervals: vec![IngestionSilenceInterval {
                    start_seconds: 2.0,
                    end_seconds: 3.0,
                }],
            },
            ingestion_versions: BTreeMap::from([
                ("metadata".to_string(), "v1.1.0".to_string()),
                ("transcode_hls".to_string(), "v1.3.0".to_string()),
            ]),
        }
    }

    #[test]
    fn request_serializes_camel_case_and_rejects_unknown_versions_and_fields() {
        let request = request();
        assert!(request.validate().is_ok());
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["contractVersion"], "1.0.0");
        assert_eq!(value["source"]["sizeBytes"], 1024);
        assert_eq!(
            serde_json::from_value::<RecordingIngestionRequest>(value.clone()).unwrap(),
            request
        );
        let mut wrong_version = value.clone();
        wrong_version["contractVersion"] = serde_json::json!("2.0.0");
        assert!(serde_json::from_value::<RecordingIngestionRequest>(wrong_version).is_err());
        let mut extra_field = value;
        extra_field["untrustedBucket"] = serde_json::json!("other-bucket");
        assert!(serde_json::from_value::<RecordingIngestionRequest>(extra_field).is_err());
    }

    #[test]
    fn request_rejects_invalid_source_and_empty_identifiers() {
        let mut value = request();
        value.tenant_id = " ".to_string();
        assert!(value.validate().is_err());
        let mut value = request();
        value.source.key = "tenant-1/../other-file".to_string();
        assert!(value.validate().is_err());
        let mut value = request();
        value.source.size_bytes = 0;
        assert!(value.validate().is_err());
        let mut value = request();
        value.source.etag.clear();
        assert!(value.validate().is_err());
    }

    #[test]
    fn manifest_round_trips_and_binds_to_exact_request() {
        let result = manifest();
        assert!(result.validate_against(&request()).is_ok());
        let json = serde_json::to_string(&result).unwrap();
        assert_eq!(
            serde_json::from_str::<RecordingIngestionManifest>(&json).unwrap(),
            result
        );
        let mut wrong_job = result.clone();
        wrong_job.job_id = "other-job".to_string();
        assert!(wrong_job.validate_against(&request()).is_err());
        let mut wrong_tenant = result.clone();
        wrong_tenant.tenant_id = "other-tenant".to_string();
        assert!(wrong_tenant.validate_against(&request()).is_err());
        let mut wrong_source = result;
        wrong_source.source.etag = "replaced".to_string();
        assert!(wrong_source.validate_against(&request()).is_err());
    }

    #[test]
    fn manifest_requires_safe_frame_count_and_complete_preview() {
        let mut value = manifest();
        value.metadata.frame_count = MAX_SAFE_FRAME_COUNT + 1;
        assert!(value.validate_against(&request()).is_err());
        let mut value = manifest();
        value.metadata.frame_count = 0;
        assert!(value.validate_against(&request()).is_err());
        let mut value = manifest();
        value.ingestion_versions.remove("transcode_hls");
        assert!(value.validate_against(&request()).is_err());
        let mut value = manifest();
        value.artifacts.keyframes[0].frame = 600;
        assert!(value.validate_against(&request()).is_err());
        let mut value = manifest();
        value.artifacts.silence_intervals[0].end_seconds = 1.0;
        assert!(value.validate_against(&request()).is_err());
    }

    #[test]
    fn completion_round_trips_and_validates_job_identity() {
        let completed = RecordingIngestionCompletion {
            contract_version: IngestionContractVersion::V1,
            tenant_id: "tenant-1".to_string(),
            recording_id: "recording-1".to_string(),
            job_id: "job-1".to_string(),
            outcome: IngestionOutcome::Succeeded {
                manifest: IngestionManifestLocation {
                    key: "jobs/job-1/result.json".to_string(),
                },
            },
        };
        assert!(completed.validate_against(&request()).is_ok());
        let json = serde_json::to_value(&completed).unwrap();
        assert_eq!(json["outcome"]["status"], "succeeded");
        assert_eq!(
            serde_json::from_value::<RecordingIngestionCompletion>(json).unwrap(),
            completed
        );
        let mut foreign = completed;
        foreign.recording_id = "other-recording".to_string();
        assert!(foreign.validate_against(&request()).is_err());

        let failed = RecordingIngestionCompletion {
            contract_version: IngestionContractVersion::V1,
            tenant_id: "tenant-1".to_string(),
            recording_id: "recording-1".to_string(),
            job_id: "job-1".to_string(),
            outcome: IngestionOutcome::Failed {
                error: IngestionFailure {
                    code: "SOURCE_UNAVAILABLE".to_string(),
                    message: "source object expired".to_string(),
                    retryable: false,
                },
            },
        };
        assert!(failed.validate_against(&request()).is_ok());
        assert_eq!(
            serde_json::to_value(&failed).unwrap()["outcome"]["status"],
            "failed"
        );
    }
}
