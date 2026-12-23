//! Combine completed recording manifests without reading or copying media.
use anyhow::{Context, Result, ensure};
use aws_sdk_s3::primitives::ByteStream;
use gt_ingestion_state::RecordingPlaylist;
use lambda_runtime::{Error, LambdaEvent, service_fn};
use serde::Deserialize;
use std::collections::HashMap;

mod manifest;

#[derive(Deserialize)]
struct Config {
    media_bucket: String,
    ingestion_state_function_arn: String,
}

struct App {
    bucket: String,
    s3: aws_sdk_s3::Client,
    state: gt_ingestion_state::Client,
}

impl gt_app::ContextProvider<Config> for App {
    async fn new(config: Config, aws: aws_config::SdkConfig) -> Self {
        Self {
            bucket: config.media_bucket,
            s3: aws_sdk_s3::Client::new(&aws),
            state: gt_ingestion_state::Client::new(
                aws_sdk_lambda::Client::new(&aws),
                config.ingestion_state_function_arn,
            ),
        }
    }
}

#[derive(Deserialize)]
struct Request {
    recording_ids: Vec<String>,
    stream_playlist_key: String,
}

impl Request {
    fn ordered_keys(
        &self,
        playlists: Vec<RecordingPlaylist>,
    ) -> Result<Vec<String>> {
        let mut by_id = HashMap::new();
        for RecordingPlaylist {
            recording_id,
            playlist_key,
        } in playlists
        {
            ensure!(
                playlist_key != self.stream_playlist_key,
                "destination would overwrite a recording playlist"
            );
            ensure!(
                by_id.insert(recording_id, playlist_key).is_none(),
                "duplicate playlist response"
            );
        }
        ensure!(
            by_id.len() == self.recording_ids.len(),
            "unexpected playlist count"
        );
        self.recording_ids
            .iter()
            .map(|id| by_id.remove(id).context("missing recording playlist"))
            .collect()
    }
}

async fn generate(app: &App, request: Request) -> Result<()> {
    ensure!(!request.recording_ids.is_empty(), "no recordings");
    let locations = app
        .state
        .get_recording_playlists(&request.recording_ids)
        .await?;
    let keys = request.ordered_keys(locations)?;
    let mut playlist = manifest::Playlist::default();
    for key in keys {
        let prefix =
            manifest::relative_prefix(&request.stream_playlist_key, &key)?;
        let object = app
            .s3
            .get_object()
            .bucket(&app.bucket)
            .key(key)
            .send()
            .await?;
        let bytes = object.body.collect().await?.into_bytes();
        playlist.append(&prefix, std::str::from_utf8(&bytes)?)?;
    }
    // Publish only after every recording was loaded and verified.
    app.s3
        .put_object()
        .bucket(&app.bucket)
        .key(request.stream_playlist_key)
        .content_type("application/vnd.apple.mpegurl")
        .cache_control("no-cache")
        .body(ByteStream::from(playlist.finish().into_bytes()))
        .send()
        .await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let app: &App = &gt_app::create_app_context().await?;
    lambda_runtime::run(service_fn(
        move |event: LambdaEvent<Request>| async move {
            generate(app, event.payload).await.map_err(Error::from)
        },
    ))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_input_order_and_rejects_bad_responses() {
        let request = Request {
            recording_ids: vec!["a".into(), "b".into()],
            stream_playlist_key: "stream.m3u8".into(),
        };
        let item = |id: &str| RecordingPlaylist {
            recording_id: id.into(),
            playlist_key: format!("{id}.m3u8"),
        };
        assert_eq!(
            request.ordered_keys(vec![item("b"), item("a")]).unwrap(),
            ["a.m3u8", "b.m3u8"]
        );
        for invalid in [
            vec![item("a")],
            vec![item("b"), item("b")],
            vec![item("c"), item("b")],
            vec![item("a"), item("stream")],
        ] {
            assert!(request.ordered_keys(invalid).is_err());
        }
    }
}
