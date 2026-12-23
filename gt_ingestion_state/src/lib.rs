//! Shared ingestion state contracts and a synchronous AWS Lambda client.
//!
//! A host implements [`Request`] operations and returns [`Response`] directly
//! from its Lambda runtime. Recording identifiers are opaque to the client;
//! database models and storage choices belong to the host.

use aws_sdk_lambda::{
    error::SdkError,
    operation::invoke::{InvokeError, InvokeOutput},
    primitives::Blob,
    types::InvocationType,
};
use serde::{Deserialize, Serialize};

mod embeddings;
pub use embeddings::*;
mod video;
pub use video::*;
mod workflow;
pub use workflow::*;

/// One transcription segment, with timestamps in seconds in the recording.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct TranscriptionSegment {
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub tokens: Vec<f64>,
    pub temperature: f64,
    pub avg_logprob: f64,
    pub compression_ratio: f64,
    pub no_speech_prob: f64,
}

/// Complete transcription shared by the producer and consumers.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Transcription {
    pub text: String,
    pub language: String,
    pub segments: Vec<TranscriptionSegment>,
}

/// A silence interval in seconds.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Silence {
    pub start: Option<f64>,
    pub end: Option<f64>,
}

/// Optional timing data used to select audio for transcription.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Default, Clone, PartialEq, Deserialize, Serialize)]
pub struct TranscriptionMetadata {
    pub silence: Vec<Silence>,
    pub duration: Option<f64>,
}

/// A highlighted range or a range needing attention in the summary.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct SummaryHighlight {
    pub timestamp_start: f64,
    pub timestamp_end: f64,
    pub description: String,
    pub reasoning: String,
}

/// A possible transcription error identified during summarization.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct SummaryTranscriptionError {
    pub timestamp_start: f64,
    pub description: String,
    pub reasoning: String,
}

/// The complete structured result produced by transcription summarization.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct SummarizationOutput {
    pub summary_context: String,
    pub summary_main_discussion: String,
    pub title: String,
    pub keywords: Vec<String>,
    pub highlights: Vec<SummaryHighlight>,
    pub attentions: Vec<SummaryHighlight>,
    pub transcription_errors: Vec<SummaryTranscriptionError>,
}

/// Operations accepted by a host's ingestion state Lambda.
///
/// Add further operations as new workers adopt the interface. The recording
/// identifier does not prescribe a database key or any other storage model.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
#[cfg_attr(feature = "typescript", ts(rename = "IngestionStateRequest"))]
pub enum Request {
    GetRecordingPlaylists {
        recording_ids: Vec<String>,
    },
    GetStreamIngestionSource {
        stream_id: String,
    },
    SetRecordingCount {
        stream_id: String,
        count: u64,
    },
    AssociateRecording {
        stream_id: String,
        recording_id: String,
    },
    GetRecordingIngestionInfo {
        recording_id: String,
    },
    SetRecordingStartTime {
        recording_id: String,
        start_time: f64,
    },
    GetEmbeddingInput {
        recording_id: String,
    },
    SaveEmbeddings {
        recording_id: String,
        results: EmbeddingResults,
    },
    GetIngestionVersions {
        recording_id: String,
    },
    SaveVideoIngestionResults {
        recording_id: String,
        results: Box<VideoIngestionResults>,
    },
    GetTranscriptionMetadata {
        recording_id: String,
    },
    SaveTranscription {
        recording_id: String,
        transcription: Transcription,
    },
    GetTranscription {
        recording_id: String,
    },
    SaveSummary {
        recording_id: String,
        summary: SummarizationOutput,
    },
}

/// Successful responses from a host's ingestion state Lambda.
///
/// Save operations acknowledge completed persistence. A handler must return an
/// error through its Lambda runtime if the write has not succeeded.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
#[cfg_attr(feature = "typescript", ts(rename = "IngestionStateResponse"))]
pub enum Response {
    GetRecordingPlaylists { playlists: Vec<RecordingPlaylist> },
    GetStreamIngestionSource { source: StreamIngestionSource },
    SetRecordingCount {},
    AssociateRecording {},
    GetRecordingIngestionInfo { info: RecordingIngestionInfo },
    SetRecordingStartTime {},
    GetEmbeddingInput { input: Box<EmbeddingInput> },
    SaveEmbeddings {},
    GetIngestionVersions { versions: IngestionVersions },
    SaveVideoIngestionResults {},
    GetTranscriptionMetadata { metadata: TranscriptionMetadata },
    SaveTranscription {},
    GetTranscription { transcription: Transcription },
    SaveSummary {},
}

impl Response {
    const fn operation(&self) -> &'static str {
        match self {
            Self::GetRecordingPlaylists { .. } => "get_recording_playlists",
            Self::GetStreamIngestionSource { .. } => {
                "get_stream_ingestion_source"
            }
            Self::SetRecordingCount { .. } => "set_recording_count",
            Self::AssociateRecording { .. } => "associate_recording",
            Self::GetRecordingIngestionInfo { .. } => {
                "get_recording_ingestion_info"
            }
            Self::SetRecordingStartTime { .. } => "set_recording_start_time",
            Self::GetEmbeddingInput { .. } => "get_embedding_input",
            Self::SaveEmbeddings {} => "save_embeddings",
            Self::GetIngestionVersions { .. } => "get_ingestion_versions",
            Self::SaveVideoIngestionResults {} => {
                "save_video_ingestion_results"
            }
            Self::GetTranscriptionMetadata { .. } => {
                "get_transcription_metadata"
            }
            Self::SaveTranscription {} => "save_transcription",
            Self::GetTranscription { .. } => "get_transcription",
            Self::SaveSummary {} => "save_summary",
        }
    }
}

/// The diagnostic returned by a failed direct-invocation Lambda handler.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionDiagnostic {
    pub error_type: String,
    pub error_message: String,
}

/// Failure to invoke the host or receive a successful, matching response.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to serialize ingestion state request")]
    Serialization(#[source] serde_json::Error),
    #[error("failed to invoke ingestion state Lambda")]
    Invocation(#[source] Box<SdkError<InvokeError>>),
    #[error("ingestion state Lambda failed ({kind})")]
    Function {
        kind: String,
        diagnostic: Option<FunctionDiagnostic>,
    },
    #[error("unexpected ingestion state invocation status: {0}")]
    UnexpectedStatus(i32),
    #[error("ingestion state Lambda returned no payload")]
    MissingPayload,
    #[error("invalid ingestion state response")]
    Deserialization(#[source] serde_json::Error),
    #[error("expected {expected} response, received {actual}")]
    UnexpectedResponse {
        expected: &'static str,
        actual: &'static str,
    },
}

/// Typed client for the host-provided ingestion state Lambda.
#[derive(Debug, Clone)]
pub struct Client {
    lambda: aws_sdk_lambda::Client,
    function_arn: String,
}

impl Client {
    #[must_use]
    pub fn new(
        lambda: aws_sdk_lambda::Client,
        function_arn: impl Into<String>,
    ) -> Self {
        Self {
            lambda,
            function_arn: function_arn.into(),
        }
    }

    /// Retrieve silence intervals and duration for a recording.
    ///
    /// # Errors
    /// Returns an error on invocation, handler or protocol failure.
    pub async fn get_transcription_metadata(
        &self,
        recording_id: &str,
    ) -> Result<TranscriptionMetadata, Error> {
        match self
            .invoke(Request::GetTranscriptionMetadata {
                recording_id: recording_id.to_owned(),
            })
            .await?
        {
            Response::GetTranscriptionMetadata { metadata } => Ok(metadata),
            response => Err(Error::UnexpectedResponse {
                expected: "get_transcription_metadata",
                actual: response.operation(),
            }),
        }
    }

    /// Store the full transcription and wait for the host to acknowledge it.
    ///
    /// # Errors
    /// Returns an error on invocation, handler or protocol failure.
    pub async fn save_transcription(
        &self,
        recording_id: &str,
        transcription: Transcription,
    ) -> Result<(), Error> {
        match self
            .invoke(Request::SaveTranscription {
                recording_id: recording_id.to_owned(),
                transcription,
            })
            .await?
        {
            Response::SaveTranscription {} => Ok(()),
            response => Err(Error::UnexpectedResponse {
                expected: "save_transcription",
                actual: response.operation(),
            }),
        }
    }

    /// Retrieve the complete transcription for a recording.
    ///
    /// # Errors
    /// Returns an error if invocation, the host operation, or response
    /// validation fails.
    pub async fn get_transcription(
        &self,
        recording_id: &str,
    ) -> Result<Transcription, Error> {
        match self
            .invoke(Request::GetTranscription {
                recording_id: recording_id.to_owned(),
            })
            .await?
        {
            Response::GetTranscription { transcription } => Ok(transcription),
            response => Err(Error::UnexpectedResponse {
                expected: "get_transcription",
                actual: response.operation(),
            }),
        }
    }

    /// Persist the complete structured summary for a recording.
    ///
    /// Success means the host acknowledged persistence, not merely that AWS
    /// accepted the invocation.
    ///
    /// # Errors
    /// Returns an error if invocation, the host operation, or response
    /// validation fails.
    pub async fn save_summary(
        &self,
        recording_id: &str,
        summary: &SummarizationOutput,
    ) -> Result<(), Error> {
        match self
            .invoke(Request::SaveSummary {
                recording_id: recording_id.to_owned(),
                summary: summary.clone(),
            })
            .await?
        {
            Response::SaveSummary {} => Ok(()),
            response => Err(Error::UnexpectedResponse {
                expected: "save_summary",
                actual: response.operation(),
            }),
        }
    }

    async fn invoke(&self, request: Request) -> Result<Response, Error> {
        let payload =
            serde_json::to_vec(&request).map_err(Error::Serialization)?;
        let output = self
            .lambda
            .invoke()
            .function_name(&self.function_arn)
            .invocation_type(InvocationType::RequestResponse)
            .payload(Blob::new(payload))
            .send()
            .await
            .map_err(|error| Error::Invocation(Box::new(error)))?;

        decode_response(&output)
    }
}

fn decode_response(output: &InvokeOutput) -> Result<Response, Error> {
    // A failed Lambda handler normally still produces HTTP 200. Check the
    // function error before interpreting any payload as a successful response.
    if let Some(kind) = output.function_error() {
        let diagnostic = output
            .payload()
            .and_then(|payload| serde_json::from_slice(payload.as_ref()).ok());
        return Err(Error::Function {
            kind: kind.to_owned(),
            diagnostic,
        });
    }
    if output.status_code() != 200 {
        return Err(Error::UnexpectedStatus(output.status_code()));
    }
    let payload = output
        .payload()
        .filter(|payload| !payload.as_ref().is_empty())
        .ok_or(Error::MissingPayload)?;
    serde_json::from_slice(payload.as_ref()).map_err(Error::Deserialization)
}

#[cfg(test)]
mod tests;
