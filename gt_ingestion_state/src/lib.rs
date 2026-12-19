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

/// One transcription segment, with timestamps in seconds in the recording.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct TranscriptionSegment {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// A highlighted range or a range needing attention in the summary.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct SummaryHighlight {
    pub timestamp_start: f64,
    pub timestamp_end: f64,
    pub description: String,
    pub reasoning: String,
}

/// A possible transcription error identified during summarization.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct SummaryTranscriptionError {
    pub timestamp_start: f64,
    pub description: String,
    pub reasoning: String,
}

/// The complete structured result produced by transcription summarization.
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
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Request {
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
/// `SaveSummary` acknowledges completed persistence. A handler must return an
/// error through its Lambda runtime if the write has not succeeded.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Response {
    GetTranscription { segments: Vec<TranscriptionSegment> },
    SaveSummary {},
}

impl Response {
    const fn operation(&self) -> &'static str {
        match self {
            Self::GetTranscription { .. } => "get_transcription",
            Self::SaveSummary {} => "save_summary",
        }
    }
}

/// The diagnostic returned by a failed direct-invocation Lambda handler.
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

    /// Retrieve all transcription segments for a recording.
    ///
    /// # Errors
    /// Returns an error if invocation, the host operation, or response
    /// validation fails.
    pub async fn get_transcription(
        &self,
        recording_id: &str,
    ) -> Result<Vec<TranscriptionSegment>, Error> {
        match self
            .invoke(Request::GetTranscription {
                recording_id: recording_id.to_owned(),
            })
            .await?
        {
            Response::GetTranscription { segments } => Ok(segments),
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
