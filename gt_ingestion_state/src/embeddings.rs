use super::{Client, Error, Request, Response, SummarizationOutput};
use serde::{Deserialize, Serialize};

/// The exact source texts of existing vectors, if any.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct EmbeddedContent {
    pub transcription: Option<String>,
    pub summary: Option<String>,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum EmbeddingSummary {
    Complete(SummarizationOutput),
    /// A host may have only part of the original summary.
    Partial {
        summary_main_discussion: Option<String>,
        title: Option<String>,
    },
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct EmbeddingInput {
    pub transcription_text: String,
    pub summary: Option<EmbeddingSummary>,
    pub existing: EmbeddedContent,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Embedding {
    pub content: String,
    pub vector: Vec<f32>,
}

/// Omitted results leave the corresponding embeddings untouched.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Default, Clone, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "typescript", ts(optional_fields))]
pub struct EmbeddingResults {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcription: Option<Embedding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<Embedding>,
}

impl Client {
    /// Retrieve current sources and the text previously embedded.
    ///
    /// # Errors
    /// Returns an error on invocation, handler or protocol failure.
    pub async fn get_embedding_input(
        &self,
        recording_id: &str,
    ) -> Result<EmbeddingInput, Error> {
        match self
            .invoke(Request::GetEmbeddingInput {
                recording_id: recording_id.to_owned(),
            })
            .await?
        {
            Response::GetEmbeddingInput { input } => Ok(*input),
            response => Err(Error::UnexpectedResponse {
                expected: "get_embedding_input",
                actual: response.operation(),
            }),
        }
    }

    /// Wait for the host to persist all changed embeddings together.
    ///
    /// # Errors
    /// Returns an error on invocation, handler or protocol failure.
    pub async fn save_embeddings(
        &self,
        recording_id: &str,
        results: EmbeddingResults,
    ) -> Result<(), Error> {
        match self
            .invoke(Request::SaveEmbeddings {
                recording_id: recording_id.to_owned(),
                results,
            })
            .await?
        {
            Response::SaveEmbeddings {} => Ok(()),
            response => Err(Error::UnexpectedResponse {
                expected: "save_embeddings",
                actual: response.operation(),
            }),
        }
    }
}
