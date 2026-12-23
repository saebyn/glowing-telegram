use super::{Client, Error, Request, Response};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::Duration};

pub const STEP_AUDIO_UPLOAD: &str = "audio_upload";
pub const STEP_KEYFRAMES: &str = "keyframes";
pub const STEP_METADATA: &str = "metadata";
pub const STEP_SILENCE: &str = "silence";
pub const STEP_TRANSCODE_HLS: &str = "transcode_hls";
pub const STEP_PEAKS: &str = "peaks";

/// Stored processing versions keyed by step. Missing steps need processing.
pub type IngestionVersions = HashMap<String, String>;

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Versioned<T> {
    pub version: String,
    pub value: T,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SourceMetadata {
    /// Normalized ffprobe document, including format and stream information.
    pub probe: serde_json::Value,
    pub video_frame_count: u64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct DetectedSilence {
    #[cfg_attr(
        feature = "typescript",
        ts(type = "{ secs: number; nanos: number }")
    )]
    pub start: Duration,
    #[cfg_attr(
        feature = "typescript",
        ts(type = "{ secs: number; nanos: number }")
    )]
    pub end: Duration,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct HlsSegment {
    pub path: String,
    /// Segment duration in seconds.
    pub duration: f64,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct HlsUpload {
    pub playlist_key: String,
    pub segments: Vec<HlsSegment>,
}

/// Save only completed steps. Omitted results preserve both output and version.
/// Audio, keyframes and peaks contain object keys in the output bucket.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Default, Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct VideoIngestionResults {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Versioned<SourceMetadata>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<Versioned<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyframes: Option<Versioned<Vec<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub silence: Option<Versioned<Vec<DetectedSilence>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcode: Option<Versioned<HlsUpload>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peaks: Option<Versioned<String>>,
}

impl Client {
    /// Read versions before selecting which steps to run.
    ///
    /// # Errors
    /// Returns an error on invocation, handler or protocol failure.
    pub async fn get_ingestion_versions(
        &self,
        recording_id: &str,
    ) -> Result<IngestionVersions, Error> {
        match self
            .invoke(Request::GetIngestionVersions {
                recording_id: recording_id.to_owned(),
            })
            .await?
        {
            Response::GetIngestionVersions { versions } => Ok(versions),
            response => Err(Error::UnexpectedResponse {
                expected: "get_ingestion_versions",
                actual: response.operation(),
            }),
        }
    }

    /// Wait for the host to persist all supplied outputs and their versions.
    ///
    /// # Errors
    /// Returns an error on invocation, handler or protocol failure.
    pub async fn save_video_ingestion_results(
        &self,
        recording_id: &str,
        results: VideoIngestionResults,
    ) -> Result<(), Error> {
        match self
            .invoke(Request::SaveVideoIngestionResults {
                recording_id: recording_id.to_owned(),
                results: Box::new(results),
            })
            .await?
        {
            Response::SaveVideoIngestionResults {} => Ok(()),
            response => Err(Error::UnexpectedResponse {
                expected: "save_video_ingestion_results",
                actual: response.operation(),
            }),
        }
    }
}
