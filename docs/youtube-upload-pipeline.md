# YouTube upload pipeline

`YouTubeUploadPipeline` publishes one existing MP4 to an authorized channel. The
host authenticates users, checks their permission to publish that render, and
stores upload status. The pipeline has no access to the host database.

## Deployment

Use the matching stable release of the npm package and all three container images.
The release workflow creates the ECR repositories before building the images.
Use the release tag or an immutable digest for each image.

```ts
import { YouTubeUploadPipeline } from '@saebyn/glowing-telegram-cdk-constructs';
import { ContainerImage } from 'aws-cdk-lib/aws-ecs';
import { DockerImageCode } from 'aws-cdk-lib/aws-lambda';

const uploads = new YouTubeUploadPipeline(stack, 'Uploads', {
  jobQueue,
  inputBucket: renderOutputBucket,
  inputPrefix: 'renders/',
  credentials: connections.credentials,
  image: ContainerImage.fromEcrRepository(workerRepo, release),
  startImage: DockerImageCode.fromEcr(startRepo, { tagOrDigest: release }),
  reporterImage: DockerImageCode.fromEcr(reporterRepo, { tagOrDigest: release }),
  assignPublicIp: true, // Only for a public subnet without NAT.
});
uploads.start.grantInvoke(hostBackend);
```

- `workerRepo` is `glowing-telegram/upload-video`. The worker runs with
  `--pipeline <uploadId>`. The existing single episode ID command continues to
  use the original application queue and episode store.
- `startRepo` is `glowing-telegram/youtube-upload-pipeline-start`.
- `reporterRepo` is `glowing-telegram/youtube-upload-pipeline-reporter`.
  The two Lambda binaries live in the `youtube_upload_pipeline` Rust workspace
  member. Run `cargo test -p youtube_upload_pipeline` to test both handlers.
- The Fargate queue needs outbound access to S3, Lambda and YouTube. Leave room
  for the image and downloaded MP4 within 100 GiB of ephemeral storage. Jobs
  time out after two hours. Drain running jobs before changing the job definition
  because the terminal event rule matches its revision.
- Supply the credentials function from [YouTubeConnections](youtube-connections.md).
  Grant the host backend access to the management function for preflight.
  Only the worker invokes the credentials function. Keep access tokens,
  session URLs and raw provider replies out of logs, job parameters and events.

## Start an upload

Persist a fresh UUID for this publishing attempt. Resolve the authenticated
owner, the exact stored output key and the authorized connection on the server.
Call `checkConnection` for this owner and connection and verify the intended
channel. Never copy these identifiers from an untrusted publish request. The
prefix limits bucket access across the pipeline, not between individual owners.

Invoke `uploads.start` synchronously with a request like the following.

```json
{
  "uploadId": "9382c7f4-28e5-406f-a669-b434e74fe4be",
  "ownerId": "owner-1",
  "connectionId": "678d4829-9b2a-4af2-b760-f91b1f048fb0",
  "channelId": "UCexample",
  "inputKey": "renders/episode.mp4",
  "metadata": {
    "title": "Example episode",
    "description": "A private test",
    "tags": ["demo"],
    "categoryId": "20",
    "privacyStatus": "private",
    "notifySubscribers": false
  }
}
```

Require a title, a category ID as a positive decimal string and an explicit
`private`, `unlisted` or `public` privacy choice. Description and tags default
to empty values. Subscriber notifications default to false. The host must keep
the MP4 immutable for the lifetime of the upload.

| Response | Host action |
| --- | --- |
| `{ "batchJobId": "…" }` | Record the accepted job and wait for a terminal event. |
| `{ "rejected": "INVALID_REQUEST" }` | Correct the request. Validation failed before submission. |
| `{ "unconfirmed": "UPLOAD_ID_ALREADY_USED" }`, invocation error or lost response | Reconcile the original submission and check the channel before issuing another request. |

The starter reserves `inputs/<uploadId>.json` with a conditional S3 write.
Batch receives only the upload ID. A second call with that ID cannot replace
the manifest or submit a second job during retention. Staging objects expire
after 14 days. Keep a durable record of used IDs in the host. An interrupted
submission can leave a manifest without a Batch job.

## Handle results

Subscribe to `uploads.eventBus` with `uploads.eventSource`, the exported
`YOUTUBE_UPLOAD_EVENT_TYPES` and detail version 1. Every event includes
`version`, `uploadId` and `batchJobId` in its detail. Match both IDs, tolerate
duplicate and out-of-order events and never regress a terminal state.

| Event | Meaning |
| --- | --- |
| `YouTubeUploadSubmitted` | Batch accepted the job. |
| `YouTubeUploadCompleted` | YouTube confirmed a video ID in `videoId`. Processing and public availability may still be pending. |
| `YouTubeUploadFailed` | Inspect `failureCode` and show the appropriate recovery action. |

The worker checks the pinned channel on every token request. After a 401 it
requests one forced refresh. It can resume the same session inside a running
job. It never restarts a whole upload automatically. The reporter reads
`results/<uploadId>/<batchJobId>.json` after Batch exits. A successful process
exit alone cannot establish a successful upload.

- `REAUTHORIZATION_REQUIRED` or `CHANNEL_MISMATCH` requires reconnecting or
  verifying the selected channel.
- `CREDENTIALS_UNAVAILABLE` or `MEDIA_UNAVAILABLE` requires checking the
  credential service or the source object.
- `UPLOAD_REJECTED` requires checking the metadata and channel permissions.
- `OUTCOME_UNKNOWN` means the result could not be confirmed. Check YouTube
  Studio before retrying to avoid creating a duplicate video.

Monitor `failureQueue` and `failureAlarm` for delivery failures. Attach failure
handling to the host's event consumer as well. This version has no user-facing
cancel operation or cross-job resume.
