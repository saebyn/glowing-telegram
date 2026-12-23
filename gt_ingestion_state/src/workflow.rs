use super::{Client, Error, Request, Response};
use serde::{Deserialize, Serialize};

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct StreamIngestionSource {
    pub prefix: String,
}

#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct RecordingIngestionInfo {
    pub audio_key: String,
    /// Recording duration in seconds, including fractional seconds.
    pub duration: f64,
}

/// Persisted media-bucket key for one recording. Response order is unspecified.
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RecordingPlaylist {
    pub recording_id: String,
    pub playlist_key: String,
}

impl Client {
    /// Fetch recording playlist locations in one host invocation.
    ///
    /// # Errors
    /// Returns an error on invocation, handler or protocol failure.
    pub async fn get_recording_playlists(
        &self,
        recording_ids: &[String],
    ) -> Result<Vec<RecordingPlaylist>, Error> {
        match self
            .invoke(Request::GetRecordingPlaylists {
                recording_ids: recording_ids.to_vec(),
            })
            .await?
        {
            Response::GetRecordingPlaylists { playlists } => Ok(playlists),
            response => Err(Error::UnexpectedResponse {
                expected: "get_recording_playlists",
                actual: response.operation(),
            }),
        }
    }

    /// Retrieve the source object prefix for a stream.
    ///
    /// # Errors
    /// Returns an error on invocation, handler or protocol failure.
    pub async fn get_stream_ingestion_source(
        &self,
        stream_id: &str,
    ) -> Result<StreamIngestionSource, Error> {
        match self
            .invoke(Request::GetStreamIngestionSource {
                stream_id: stream_id.to_owned(),
            })
            .await?
        {
            Response::GetStreamIngestionSource { source } => Ok(source),
            response => Err(Error::UnexpectedResponse {
                expected: "get_stream_ingestion_source",
                actual: response.operation(),
            }),
        }
    }

    /// Persist the number of recordings discovered for a stream.
    ///
    /// # Errors
    /// Returns an error on invocation, handler or protocol failure.
    pub async fn set_recording_count(
        &self,
        stream_id: &str,
        count: u64,
    ) -> Result<(), Error> {
        match self
            .invoke(Request::SetRecordingCount {
                stream_id: stream_id.to_owned(),
                count,
            })
            .await?
        {
            Response::SetRecordingCount {} => Ok(()),
            response => Err(Error::UnexpectedResponse {
                expected: "set_recording_count",
                actual: response.operation(),
            }),
        }
    }

    /// Associate a processed recording with its stream.
    ///
    /// # Errors
    /// Returns an error on invocation, handler or protocol failure.
    pub async fn associate_recording(
        &self,
        stream_id: &str,
        recording_id: &str,
    ) -> Result<(), Error> {
        match self
            .invoke(Request::AssociateRecording {
                stream_id: stream_id.to_owned(),
                recording_id: recording_id.to_owned(),
            })
            .await?
        {
            Response::AssociateRecording {} => Ok(()),
            response => Err(Error::UnexpectedResponse {
                expected: "associate_recording",
                actual: response.operation(),
            }),
        }
    }

    /// Read the audio object key and duration needed by the workflow.
    ///
    /// # Errors
    /// Returns an error on invocation, handler or protocol failure.
    pub async fn get_recording_ingestion_info(
        &self,
        recording_id: &str,
    ) -> Result<RecordingIngestionInfo, Error> {
        match self
            .invoke(Request::GetRecordingIngestionInfo {
                recording_id: recording_id.to_owned(),
            })
            .await?
        {
            Response::GetRecordingIngestionInfo { info } => Ok(info),
            response => Err(Error::UnexpectedResponse {
                expected: "get_recording_ingestion_info",
                actual: response.operation(),
            }),
        }
    }

    /// Persist the recording offset in seconds within its stream.
    ///
    /// # Errors
    /// Returns an error on invocation, handler or protocol failure.
    pub async fn set_recording_start_time(
        &self,
        recording_id: &str,
        start_time: f64,
    ) -> Result<(), Error> {
        match self
            .invoke(Request::SetRecordingStartTime {
                recording_id: recording_id.to_owned(),
                start_time,
            })
            .await?
        {
            Response::SetRecordingStartTime {} => Ok(()),
            response => Err(Error::UnexpectedResponse {
                expected: "set_recording_start_time",
                actual: response.operation(),
            }),
        }
    }
}
