use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use super::*;
use aws_sdk_s3::{
    config::{
        Credentials, Region, RequestChecksumCalculation, retry::RetryConfig,
    },
    primitives::SdkBody,
};
use aws_smithy_runtime_api::client::{
    http::{
        HttpConnector, HttpConnectorFuture, SharedHttpConnector,
        http_client_fn,
    },
    orchestrator::{HttpRequest, HttpResponse},
};

const ETAG: &str = "\"fixture-etag\"";
const ROOT: &str = "/processed/jobs/tenant-1/recording-1/job-1/";
const RESULT: &str = "/processed/jobs/tenant-1/recording-1/job-1/result.json";

#[derive(Debug, Default)]
struct Uploads {
    order: Vec<String>,
    objects: BTreeMap<String, Vec<u8>>,
    fail_waveform: bool,
}

#[derive(Clone, Debug)]
struct MemoryS3 {
    source: Arc<Vec<u8>>,
    uploads: Arc<Mutex<Uploads>>,
}

fn response(status: u16, body: SdkBody) -> HttpResponse {
    HttpResponse::new(status.try_into().unwrap(), body)
}

impl HttpConnector for MemoryS3 {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        let store = self.clone();
        HttpConnectorFuture::new(async move {
            let method = request.method().to_owned();
            let uri = request
                .uri()
                .strip_prefix("https://offline.invalid")
                .unwrap();
            let path = uri.split('?').next().unwrap().to_owned();
            match method.as_str() {
                "HEAD" | "GET" => {
                    assert_eq!(path, "/incoming/uploads/source.mkv");
                    let is_get = method == "GET";
                    if is_get {
                        assert_eq!(
                            request.headers().get("if-match"),
                            Some(ETAG)
                        );
                    }
                    let body = if is_get {
                        SdkBody::from(store.source.to_vec())
                    } else {
                        SdkBody::empty()
                    };
                    let mut reply = response(200, body);
                    reply.headers_mut().insert("etag", ETAG);
                    reply.headers_mut().insert(
                        "content-length",
                        store.source.len().to_string(),
                    );
                    Ok(reply)
                }
                "PUT" => {
                    assert!(
                        path.starts_with(ROOT),
                        "unauthorized artifact path {path}"
                    );
                    let create_only =
                        request.headers().get("if-none-match") == Some("*");
                    let bytes = ByteStream::new(request.into_body())
                        .collect()
                        .await
                        .unwrap()
                        .into_bytes();
                    let mut uploads = store.uploads.lock().unwrap();
                    if uploads.fail_waveform && path.ends_with("/peaks.json") {
                        return Ok(response(
                            500,
                            SdkBody::from(
                                "<Error><Code>InternalError</Code></Error>",
                            ),
                        ));
                    }
                    if create_only && uploads.objects.contains_key(&path) {
                        return Ok(response(
                            412,
                            SdkBody::from(
                                "<Error><Code>PreconditionFailed</Code></Error>",
                            ),
                        ));
                    }
                    uploads.order.push(path.clone());
                    uploads.objects.insert(path, bytes.to_vec());
                    Ok(response(200, SdkBody::empty()))
                }
                _ => panic!("unexpected S3 operation {method} {path}"),
            }
        })
    }
}

#[tokio::test]
async fn publishes_verified_recording_last_without_overwriting_on_retry() {
    use types::ingestion::IngestionSource;

    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("recording.mkv");
    super::media_tests::audio_fixture(&file);
    let source = std::fs::read(file).unwrap();
    let config = Config {
        source_bucket: "incoming".into(),
        source_prefix: "uploads".into(),
        artifacts_bucket: "processed".into(),
        artifacts_prefix: "jobs".into(),
    };
    let mut request = RecordingIngestionRequest {
        contract_version: IngestionContractVersion::V1,
        tenant_id: "tenant-1".into(),
        recording_id: "recording-1".into(),
        job_id: "job-1".into(),
        source: IngestionSource {
            key: "uploads/source.mkv".into(),
            size_bytes: source.len() as u64,
            etag: ETAG.into(),
        },
    };
    let uploads = Arc::new(Mutex::new(Uploads::default()));
    let store = MemoryS3 {
        source: Arc::new(source),
        uploads: uploads.clone(),
    };
    let client = S3Client::from_conf(
        aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new(
                "fake", "secret", None, None, "test",
            ))
            .endpoint_url("https://offline.invalid")
            .force_path_style(true)
            .request_checksum_calculation(
                RequestChecksumCalculation::WhenRequired,
            )
            .retry_config(RetryConfig::disabled())
            .http_client(http_client_fn(move |_, _| {
                SharedHttpConnector::new(store.clone())
            }))
            .build(),
    );

    request.source.etag = "\"different-etag\"".into();
    let identity_error =
        process(&client, &config, &request).await.unwrap_err();
    assert!(identity_error.to_string().contains("ETag changed"));
    assert!(uploads.lock().unwrap().objects.is_empty());
    request.source.etag = ETAG.into();

    uploads.lock().unwrap().fail_waveform = true;
    assert!(process(&client, &config, &request).await.is_err());
    let partial = {
        let state = uploads.lock().unwrap();
        assert!(!state.objects.contains_key(RESULT));
        assert!(!state.objects.is_empty());
        state.objects.clone()
    };

    uploads.lock().unwrap().fail_waveform = false;
    assert_eq!(
        process(&client, &config, &request).await.unwrap(),
        RESULT.trim_start_matches("/processed/")
    );
    let committed = {
        let state = uploads.lock().unwrap();
        assert_eq!(state.order.last().unwrap(), RESULT);
        for path in partial.keys() {
            assert_eq!(
                state.order.iter().filter(|key| *key == path).count(),
                1
            );
        }
        let manifest: RecordingIngestionManifest =
            serde_json::from_slice(&state.objects[RESULT]).unwrap();
        manifest.validate_against(&request).unwrap();
        assert_eq!(manifest.metadata.frame_count, 18);
        assert_eq!(
            manifest.ingestion_versions,
            BTreeMap::from([
                ("metadata".into(), "v1.1.0".into()),
                ("transcode_hls".into(), "v1.3.0".into()),
                ("audio_upload".into(), "v1.0.0".into()),
                ("peaks".into(), "v1.0.0".into()),
                ("silence".into(), "v1.0.0".into()),
                ("keyframes".into(), "v1.0.0".into()),
            ]),
        );
        let playlist =
            format!("/processed/{}", manifest.artifacts.hls_playlist_key);
        for segment in std::str::from_utf8(&state.objects[&playlist])
            .unwrap()
            .lines()
            .filter(|line| !line.starts_with('#'))
        {
            let segment_path =
                format!("{}/{segment}", playlist.rsplit_once('/').unwrap().0);
            assert!(
                state
                    .order
                    .iter()
                    .position(|key| key == &segment_path)
                    .unwrap()
                    < state
                        .order
                        .iter()
                        .position(|key| key == &playlist)
                        .unwrap()
            );
        }
        assert_eq!(
            manifest
                .artifacts
                .keyframes
                .iter()
                .map(|image| image.frame)
                .collect::<Vec<_>>(),
            [0, 5, 10, 15]
        );
        for key in manifest
            .artifacts
            .audio_key
            .iter()
            .chain(&manifest.artifacts.waveform_key)
            .chain(manifest.artifacts.keyframes.iter().map(|image| &image.key))
        {
            let path = format!("/processed/{key}");
            assert!(
                !partial.contains_key(&path),
                "published manifest points to a failed attempt"
            );
            assert!(!state.objects[&path].is_empty());
        }
        state.objects.clone()
    };

    // A lost completion must be reconciled against the original manifest;
    // a worker with write-only artifact access cannot claim duplicate success.
    assert!(process(&client, &config, &request).await.is_err());
    let state = uploads.lock().unwrap();
    for (path, bytes) in committed {
        assert_eq!(state.objects[&path], bytes, "retry overwrote {path}");
    }
    assert_eq!(state.order.iter().filter(|key| *key == RESULT).count(), 1);
}
