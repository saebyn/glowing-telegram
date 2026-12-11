# Isolated recording-ingestion implementation (first runtime slice)

This work adds a **new worker** (\`recording_ingestor\`) and **new reusable
construct** (\`RecordingIngestion\` in \`cdk/lib/recordingIngestion.ts\`).
Neither is instantiated by the legacy application stack, and neither calls,
rewrites, or replaces an existing Lambda or Batch job.

This is the first operational slice of the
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

Source keys must be under the configured \`sourcePrefix/\`. Artifact keys
are under:

\`\`\`text
{artifactsPrefix}/{tenantId}/{recordingId}/{jobId}/
  hls/v1.3.0/*.ts
  hls/v1.3.0/index.m3u8
  result.json
\`\`\`

Tenant, recording, and job ID components are restricted to ASCII letters,
digits, hyphens, and underscores for safe output paths. The host should use
immutable, unique source keys and should not authorize overlapping jobs that
mutate the same source. IAM scope limits the worker to the configured
source and artifact prefixes. The worker cannot write either DynamoDB or
PostgreSQL.

The worker invokes the existing \`gt_ffmpeg\` FFprobe full source-frame
count and HLS encode, checks that HLS preserves the independently measured
frame count, uploads all segments before the playlist, and uploads the
versioned manifest **last**.

In this first iteration, the manifest contains:
- source count, optional duration, and FFprobe metadata;
- a frame-accurate standalone HLS playlist;
- completed \`metadata: v1.1.0\` and \`transcode_hls: v1.3.0\` step versions.

The optional audio extraction, waveform, keyframes, and silence fields are
absent/empty. Separate audio and transcription capability is follow-up work.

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

## Packaging the CDK construct for other hosts

From `cdk/` at a reviewed revision, run `npm ci` and then
`npm run pack:recording-ingestion -- --pack-destination /absolute/existing/artifact-dir`.
The tarball is `saebyn-recording-ingestion-cdk-0.1.0.tgz`. It contains compiled
JavaScript, declarations, source and license for the existing
`lib/recordingIngestion.ts`; it does not package the GT app or the worker image.
Install the tarball as `@saebyn/recording-ingestion-cdk` in the host's CDK app.
The package uses the host's `aws-cdk-lib` and `constructs` through peer dependencies.

Record the source revision and tarball checksum when distributing a release.
Packaging is a local operation; distributing the tarball and building/publishing
the compatible `recording_ingestor` container image are separate release steps.
