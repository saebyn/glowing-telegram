# Isolated recording-ingestion implementation

This work adds a **new worker** (\`recording_ingestor\`) and **new reusable
construct** (\`RecordingIngestion\` in \`cdk/lib/recordingIngestion.ts\`).
Neither is instantiated by the legacy application stack, and neither calls,
rewrites, or replaces an existing Lambda or Batch job.

This implements the media-preparation scope of the
[recording-ingestion contract](recording-ingestion-contract.md).
It is **not** a completed upload-to-publish workflow: the host must still
provision its own upload bucket, start jobs, consume notifications, persist
their results, and supply a means to use the resulting media. No infrastructure
is deployed by this PR.

## Deploying in a consuming CDK application

Supply a private source bucket, output/artifact bucket, a Standard SQS
completion queue, an AWS Batch **Fargate** queue, and a container image
built from the newly introduced \`recording_ingestor\` Docker target.
The construct does not create or require an application-facing HTTP API or
application database.

\`\`\`typescript
import { RecordingIngestion } from "./lib/recordingIngestion";

const ingestion = new RecordingIngestion(this, "RecordingIngestion", {
  sourceBucket,
  artifactsBucket,
  completionQueue,
  jobQueue,
  workerImage,
  sourcePrefix: "incoming",
  artifactsPrefix: "prepared",
});

ingestion.stateMachine.grantStartExecution(apiTaskRole);
artifactsBucket.grantRead(completionConsumerRole, "prepared/*");
completionQueue.grantConsumeMessages(completionConsumerRole);
\`\`\`

The first two lines of the snippet are schematic: use the exported
construct from the reusable package/source checkout when integrating into
an actual CDK project. The host supplies the named constructs and roles.
Use a unique Standard Step Functions execution name derived from the
persistent ingestion job identity for admission idempotency.

## Worker inputs and outputs

The state machine expects the v1 JSON request described in
\`types::ingestion::RecordingIngestionRequest\` as its execution input.
The host must authorize and verify the source S3 object before starting an
execution. The worker independently compares \`HeadObject\` size and ETag
against the request and issues a conditional \`GetObject\` to prevent reading
an unexpectedly replaced source.

Source keys must be under the configured `sourcePrefix/`. Artifact keys
are under:

```text
{artifactsPrefix}/{tenantId}/{recordingId}/{jobId}/
  result.json
  attempt-{opaque-id}/
    hls/v1.3.0/*.ts
    hls/v1.3.0/index.m3u8
    audio/v1.0.0/audio.wav
    peaks/v1.0.0/peaks.json
    keyframes/v1.0.0/frame-*.png
```

Tenant, recording, and job ID components are restricted to ASCII letters,
digits, hyphens, and underscores for safe output paths. The host should use
immutable, unique source keys and should not authorize overlapping jobs that
mutate the same source. IAM scope limits the worker to the configured
source and artifact prefixes. The worker cannot write either DynamoDB or
PostgreSQL.

Consumers use the manifest's explicit artifact keys, not paths derived from
the source key. The worker publishes `result.json` **last**. It records:

| Step | Version | Result |
| --- | --- | --- |
| `metadata` | `v1.1.0` | Exact decoded source video count, optional container duration, and FFprobe metadata |
| `transcode_hls` | `v1.3.0` | Standalone VOD HLS with relative MPEG-TS segment URIs; count checked against the source; segments written before playlist |
| `audio_upload` | `v1.0.0` | First audio stream, downmixed to mono, 16 kHz signed PCM16 WAV |
| `peaks` | `v1.0.0` | JSON `{ "peaks": [...], "duration": seconds }`: one normalized linear peak `[0,1]` per second, including any partial final second; `duration` is measured from PCM samples |
| `silence` | `v1.0.0` | Manifest intervals `[{ "startSeconds": 0, "endSeconds": 1.5 }]` relative to recording start; at or below -60 dBFS for at least 0.5 s on the extracted audio timeline |
| `keyframes` | `v1.0.0` | PNGs scaled to 200 pixels wide; manifest entries `[{ "frame": 0, "key": "…" }]` use zero-based decoded ordinals of the same video track used by HLS, not timestamps or assumed FPS |

If there is no audio stream, `audioKey` and `waveformKey` are null,
`silenceIntervals` is empty, and the three audio-dependent versions are
absent. A present audio stream that fails to decode fails the attempt. An
audio stream with no detected silence still records the completed silence
version with an empty array. Transcription is separate follow-up work.

### Scratch capacity

The source is streamed to a single local file, not buffered in memory.
The current construct provides 150 GiB of Fargate ephemeral storage. Budget
for the source, the entire 480p HLS, PNGs, the WAV (about 110 MiB per hour),
and the container image and filesystem overhead concurrently. A 100 GiB input
fits only when all outputs and overhead fit in the remaining **less than 50
GiB**. Preview size depends on duration and content; dense GOPs increase PNG
count. There is no unconditional 100 GiB input guarantee or spill to S3.
A full disk fails preparation without committing a manifest. WAV and each
other artifact must also fit S3's single-PUT limit.

## Completion and failure

The Step Functions Batch integration waits for worker success/failure.
On successful completion it sends a result-manifest location to the
configured SQS queue. On Batch failure it sends a terminal failure message
and fails the execution. The output queue is **not** a grant of automatic
host-side persistence: the consuming application must check the matching
tenant-owned job, download and validate the manifest, validate its output
key namespace, and idempotently update its own state. SQS can redeliver.

A lost notification, queue failure, or state-machine timeout must be
reconciled by the host from execution state and the immutable manifest
rather than silently assuming success. The current failure notification
uses a generic \`PROCESSING_FAILED\` status; the source-expiry and
retryability error taxonomy will be expanded with orchestration.

Each worker run writes its own artifact subprefix with create-only S3 PUTs.
The final `result.json` key is also create-only: competing or retried runs
cannot overwrite the original manifest or the artifacts it references.
If a retry encounters an already committed manifest, the worker fails
closed because it has no artifact read permission. The host may read that
manifest, verify its exact request and artifacts, and reconcile the job as
prepared even if the worker lost its original success acknowledgment.
Interrupted and losing runs can leave unreferenced objects. Host cleanup
must retain the attempt referenced by every live manifest.

The source may disappear because of a host-defined short S3 lifecycle.
This worker does not archive it, copy it into a permanent source bucket,
or silently retain it for rendering. HLS is a preview artifact, **not** a
replacement for a renderable original recording.

## Validation and rollout

Run:

\`\`\`sh
cargo fmt --check
cargo test --workspace
cargo clippy --workspace --all-features --all-targets
cd cdk
npm run build
npm test
\`\`\`

With a compatible ECR repository and account access, build the new
\`recording_ingestor\` image using the new Docker/bake target. Image
publication and AWS deployment are intentionally separate steps requiring
explicit authorization.

Legacy GT resources, event triggers, step definitions, metadata storage,
and user-facing flows are unchanged.
