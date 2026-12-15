use super::*;
use std::collections::VecDeque;
use std::future::ready;

#[tokio::test]
async fn worker_context_requires_only_pipeline_and_batch_settings() {
    use gt_app::ContextProvider;

    let config = serde_json::from_value(json!({
        "aws_batch_job_id": "batch-1",
        "staging_bucket": "private",
        "input_bucket": "videos",
        "input_prefix": "renders/",
        "youtube_credentials_function": "credentials"
    }))
    .unwrap();
    let aws = aws_config::SdkConfig::builder()
        .behavior_version(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new("us-west-2"))
        .build();
    let context = PipelineContext::new(config, aws).await;
    assert_eq!(context.config.aws_batch_job_id, "batch-1");
    assert_eq!(context.s3.config().region().unwrap().as_ref(), "us-west-2");
    assert_eq!(
        context.lambda.config().region().unwrap().as_ref(),
        "us-west-2"
    );
}

fn input() -> Value {
    json!({
        "version":1, "uploadId":"job", "inputKey":"renders/a.mp4",
        "ownerId":"owner", "connectionId":"conn", "channelId":"channel",
        "metadata": {
            "title":"Title", "description":"Text", "categoryId":"20", "tags":["one","two"],
            "notifySubscribers":true, "privacyStatus":"private",
        }
    })
}

#[test]
fn binds_input_and_preserves_explicit_privacy() {
    for privacy in ["private", "unlisted", "public"] {
        let mut request = input();
        request["metadata"]["privacyStatus"] = json!(privacy);
        let manifest: Manifest = serde_json::from_value(request).unwrap();
        assert!(manifest.matches("job", "renders/"));
        assert!(!manifest.matches("other", "renders/"));
        assert!(!manifest.matches("job", "other/"));
        assert!(manifest.metadata.notify_subscribers);
        assert_eq!(
            manifest.metadata.video(),
            json!({
                "snippet": {"title":"Title", "description":"Text","categoryId":"20","tags":["one","two"]},
                "status":{"privacyStatus":privacy}
            })
        );
    }
    for invalid in [json!("hidden"), Value::Null] {
        let mut request = input();
        request["metadata"]["privacyStatus"] = invalid;
        assert!(serde_json::from_value::<Manifest>(request).is_err());
    }
}

type Reply = Result<UploadStatus, YouTubeError>;

#[derive(Default)]
struct Fake {
    calls: Vec<String>,
    replies: VecDeque<Reply>,
    disconnected: bool,
}

const URL: &str =
    "https://www.googleapis.com/upload/youtube/v3/videos?upload_id=session";

impl Upload for Fake {
    fn token(
        &mut self,
        refresh: bool,
    ) -> impl Future<Output = Result<String, Failure>> + Send {
        self.calls.push(format!("token {refresh}"));
        if self.disconnected {
            return ready(Err(Failure::ReauthorizationRequired));
        }
        ready(Ok(if refresh { "renewed" } else { "checked" }.into()))
    }

    fn initiate(
        &mut self,
        token: &str,
        metadata: &Metadata,
        _: &File,
    ) -> impl Future<Output = Result<String, YouTubeError>> + Send {
        assert_eq!(metadata.title, "Title");
        self.calls.push(format!("start {token}"));
        ready(Ok(URL.into()))
    }

    fn send(
        &mut self,
        url: &str,
        token: &str,
        _: &mut File,
        offset: i64,
        _: i64,
    ) -> impl Future<Output = Reply> + Send {
        assert_eq!(url, URL);
        self.calls.push(format!("send {offset} {token}"));
        ready(self.replies.pop_front().unwrap())
    }

    fn probe(
        &mut self,
        url: &str,
        token: &str,
        size: u64,
        _: i64,
    ) -> impl Future<Output = Reply> + Send {
        assert_eq!(url, URL);
        assert_eq!(size, 16);
        self.calls.push(format!("probe {token}"));
        ready(self.replies.pop_front().unwrap())
    }
}

impl Fake {
    async fn run(&mut self, replies: Vec<Reply>) -> Result<String, Failure> {
        self.replies.extend(replies);
        let manifest: Manifest = serde_json::from_value(input()).unwrap();
        let mut file = File::from_std(tempfile::tempfile().unwrap());
        file.set_len(16).await.unwrap();
        transfer(self, &manifest.metadata, &mut file).await
    }
}

#[tokio::test]
async fn refreshes_the_pinned_connection_and_resumes_the_same_session() {
    let mut fake = Fake::default();
    assert_eq!(
        fake.run(vec![
            Ok(UploadStatus::Unauthorized),
            Ok(UploadStatus::TemporaryFailure {
                start_byte: 7,
                wait_time_ms: 0
            }),
            Ok(UploadStatus::Success {
                video_id: "confirmed".into()
            }),
        ])
        .await
        .unwrap(),
        "confirmed"
    );
    assert_eq!(
        fake.calls,
        [
            "token false",
            "start checked",
            "send 0 checked",
            "token true",
            "probe renewed",
            "token false",
            "send 7 checked",
        ]
    );
}

#[tokio::test]
async fn missing_or_expired_access_stops_the_upload() {
    let mut fake = Fake {
        disconnected: true,
        ..Fake::default()
    };
    assert_eq!(
        fake.run(vec![]).await,
        Err(Failure::ReauthorizationRequired)
    );
    assert_eq!(fake.calls, ["token false"]);
    fake.disconnected = false;
    assert_eq!(
        fake.run(vec![
            Ok(UploadStatus::Unauthorized),
            Ok(UploadStatus::Unauthorized)
        ])
        .await,
        Err(Failure::ReauthorizationRequired)
    );
}

#[tokio::test]
async fn a_lost_reply_never_starts_a_second_upload() {
    let mut fake = Fake::default();
    assert_eq!(
        fake.run(vec![
            Err(YouTubeError::UploadProcess),
            Err(YouTubeError::UploadProcess),
        ])
        .await,
        Err(Failure::OutcomeUnknown)
    );
    assert_eq!(
        fake.calls,
        [
            "token false",
            "start checked",
            "send 0 checked",
            "probe checked"
        ]
    );
    assert_eq!(
        fake.run(vec![
            Err(YouTubeError::UploadProcess),
            Ok(UploadStatus::Success {
                video_id: "confirmed".into()
            }),
        ])
        .await
        .unwrap(),
        "confirmed"
    );
}
