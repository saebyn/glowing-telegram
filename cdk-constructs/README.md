# Reusable CDK constructs

This is a standalone TypeScript library for AWS CDK v2, used through its public
entry point, `@saebyn/glowing-telegram-cdk-constructs`. Glowing Telegram and
other host applications use the same interface. The CDK app in `../cdk/` may
depend on this package; this package must never depend on the app.

The package is intended for public distribution on npm. Constructs are added
incrementally.

## AssetProcessingJob

Process one uploaded video independently of recording ingestion. The construct
creates a Fargate Batch job definition, its roles and logs. The host supplies
the queue, buckets and worker image, chooses authorized keys, submits jobs and
tracks their status. The worker needs no database or ingestion state Lambda.

```ts
import {
  AssetProcessingJob, type AssetProcessingParameters,
} from '@saebyn/glowing-telegram-cdk-constructs';
import { ContainerImage } from 'aws-cdk-lib/aws-ecs';
import { Repository } from 'aws-cdk-lib/aws-ecr';

const processor = new AssetProcessingJob(stack, 'Assets', {
  inputBucket: originalsBucket,
  outputBucket: mediaBucket,
  inputKeyPattern: 'uploads/*',
  outputKeyPattern: 'tenants/*/assets/*',
  image: ContainerImage.fromEcrRepository(
    Repository.fromRepositoryName(stack, 'AssetImage', 'glowing-telegram/asset-processor'),
    releaseTag,
  ),
});
processor.jobDefinition.grantSubmitJob(submitter, queue);

// At submission time, pass the definition ARN, queue ARN and these parameters.
const parameters: AssetProcessingParameters = {
  inputKey: 'uploads/123/source.mov',
  previewKey: 'tenants/1/assets/456/v1/preview.webm',
  metadataKey: 'tenants/1/assets/456/v1/metadata.json',
};
```

Use the `asset_processor` image target from the same release. The job runs
with 4 vCPUs, 8 GiB RAM, a 45-minute timeout and one attempt. Set
`assignPublicIp` to suit the queue's network and size `ephemeralStorageSize`
for the image, original and preview together (20 GiB by default). Input and
output IAM key patterns default to all objects in the respective buckets.
Restrict submission to a trusted service that validates ownership of all keys.

The worker probes a self-contained MOV, MP4, MKV or WebM, counts decoded
frames and encodes the first video track as VP9 at up to 480 pixels high.
It preserves native transparency, leaves color keying to the consumer and
includes stereo Opus from the first audio track when present. The worker
checks the preview's decoded frame count and audio presence against the
source before uploading it with content type `video/webm`.

The last write is `application/json` at `metadataKey`. The exported
`AssetProcessingResult` describes this document. It contains `schemaVersion`
(1), `inputKey`, `previewKey`, `frameCount`, `frameRate` (numerator and
denominator), `hasAudio` and normalized source `ffprobeMetadata`. The rate
uses the first video stream's average rate with its nominal rate as a
fallback. The original is retained. Use distinct output keys per revision
and consume results on Batch success. A failed metadata write can leave a
preview in the bucket. Both outputs use single S3 PutObject requests.

Run the optional local transparency test with
`cargo test -p asset_processor -- --ignored` on a machine with FFmpeg,
ffprobe and libvpx. It requires no AWS access.

## StreamIngestionPipeline

The host supplies an ingestion state Lambda, originals and derived media buckets,
a Fargate CPU queue, an EC2 GPU queue, an OpenAI secret and four ECR images.
The pipeline creates the three Batch job definitions, summarization Lambda,
Standard state machine, lifecycle reporting, logs and IAM grants. It neither
copies nor expires originals. It can request restoration of archived originals.
The host controls retention, recording discovery and the order of playback.

```ts
import {
  StreamIngestionPipeline, ingestionImagesFromRelease,
} from '@saebyn/glowing-telegram-cdk-constructs';

const images = ingestionImagesFromRelease(stack, {
  repositoryPrefix: 'example', version: 'v1',
});
const pipeline = new StreamIngestionPipeline(stack, 'Processing', {
  ingestionState, originalsBucket, mediaBucket, cpuJobQueue, gpuJobQueue,
  openaiSecret, images,
});
pipeline.stateMachine.grantStartExecution(caller);
```

The helper imports the video-ingestor, audio-transcription, embedding-service and
summarize-transcription-lambda repositories under the supplied prefix. Reuse the
returned references for multiple pipelines or provide individual
`{ repository, tagOrDigest }` entries for `videoIngestor`, `audioTranscriber`,
`embeddingService` and `summarizeTranscription`. The host builds and publishes
compatible images. The state function implements the ingestion state protocol,
including associate_recording, get_recording_ingestion_info and
set_recording_start_time, plus worker persistence operations.

### Ingestion state Lambda types

Import the generated wire types from the type-only subpath. The host can
implement its adapter without loading the CDK at runtime or installing Rust.

```ts
import type {
  IngestionStateRequest, IngestionStateResponse, Transcription,
} from '@saebyn/glowing-telegram-cdk-constructs/ingestion-state';

type ReadTranscript = Extract<IngestionStateRequest, { operation: 'get_transcription' }>;

async function getTranscript(
  request: ReadTranscript,
  load: (id: string) => Promise<Transcription>,
): Promise<IngestionStateResponse> {
  return { operation: request.operation, transcription: await load(request.recording_id) };
}
```

Both unions narrow on `operation`. The definitions describe serialized JSON
and provide compile-time checking only. Omitted video and embedding results
preserve existing data. Other optional Rust values serialize as explicit
`null`. Counts use JSON numbers and must fit JavaScript's safe integer range.
Use TypeScript module resolution that supports package exports (Node16,
NodeNext or Bundler).

### Execution contract

The package exports the processing workflow input types. The host discovers
the source objects and supplies an ordered list of recordings.

```ts
import type { StreamIngestionInput } from '@saebyn/glowing-telegram-cdk-constructs';

const input: StreamIngestionInput = {
  stream_id: 'session-1',
  speech_track_number: 0,
  recordings: [
    { recording_id: 'r1', input_key: 'uploads/a.mkv', output_key: 'recordings/r1' },
    { recording_id: 'r2', input_key: 'uploads/b.mkv', output_key: 'recordings/r2' },
  ],
  initial_context: { transcription: 'Project vocabulary' },
};
```

Supply at least one recording. Each recording ID and each output key must be
unique within the request. Use stable host IDs for state operations and keys
relative to the configured originals and media buckets.
Speech track numbers are zero-based audio indices
and apply to every recording. Optional transcription and summarization context
strings default to empty. Array order determines the sequential processing order.

Set deployment defaults with `transcription.language` (English by default),
`summarization.model` (gpt-6-luna) and `summarization.instructions`. Optional
nonempty input strings `language` and `summarization_instructions` override
their defaults for all recordings in that execution. Instructions replace the
system prompt. Hosts should control which callers can supply them. Existing
worker version checks still apply when reprocessing recordings.

Successful executions return `StreamIngestionOutput` containing only
`stream_id`, `recording_count` and `duration` (sum of recording durations in
seconds including fractions). Processing failures propagate to the caller.

### Media object layout

Set `outputLayout: 'recording-first'` on `StreamIngestionPipeline` to group
all generated objects under each recording's existing `output_key`. Use a
video ingestor image supporting `OUTPUT_LAYOUT` when opting in. Older images
ignore this setting. The default is `'media-first'`.

For example, a host can supply `output_key: 'accounts/a/streams/s/recordings/r'`.
In the table, `<base>` stands for that entire key, without a trailing slash.

| Artifact | Media-first (default) | Recording-first |
| --- | --- | --- |
| Audio | `audio/<base>` | `<base>/audio` |
| Waveform | `peaks/<base>.json` | `<base>/peaks.json` |
| Keyframes | `keyframes/<base>/<file>` | `<base>/keyframes/<file>` |
| HLS playlist and segments | `transcode/<base>/<version>/<file>` | `<base>/transcode/<version>/<file>` |

The host chooses the namespace and controls access. The layout affects only
derived media. Source keys, recording IDs and the state protocol stay the same.
Switching layouts refreshes those four outputs on the next ingestion and
leaves old objects in place. Use the keys reported by the worker for playback.

### Optional stream HLS playlist

To publish a single VOD playlist for a stream, set `includeStreamPlaylist: true`
in `ingestionImagesFromRelease` or supply `images.generateStreamPlaylist`
directly. This provisions a dedicated Lambda with permission to invoke the
state function and read and write `*.m3u8` objects in the media bucket.

For each execution that needs a playlist, include a destination in the input,
for example `stream_playlist_key: 'accounts/a/streams/s/index.m3u8'`. Choose
a key distinct from the recording playlists. Omitting the key skips generation.
Providing a key without configuring the image fails input validation.

After video processing, the Lambda calls `get_recording_playlists` once with
the recording IDs. The host must return a playlist key for each ID. The
Lambda reads the video ingestor's MPEG-TS VOD manifests in playback order
from the input, rewrites relative segment paths and inserts discontinuities
between recordings. It writes the combined manifest only after all inputs
succeed. Segments stay in place and playlist contents stay outside workflow
state. A lookup, parsing or write failure prevents `IngestionMediaReady`.

### Lifecycle events

Subscribe on the supplied `eventBus` or the default bus. Match source
`glowing-telegram.ingestion` and filter by `detail.state_machine_arn`.
Version 1 details include `version`, `state_machine_arn`, `execution_arn` and
`stream_id` (when available for invalid input).

| Detail type | Timing and additional fields |
| --- | --- |
| IngestionStarted | After validation, with recording_count |
| IngestionMediaReady | After all recording offsets are saved, before transcription. Includes recording_count, duration in seconds and, only after successful playlist generation, stream_playlist_key |
| IngestionCompleted | Successful execution, with recording_count and duration |
| IngestionFailed | Terminal failure, with status FAILED, TIMED_OUT or ABORTED |

The first two publishes are workflow tasks. Subscribers run independently.
Terminal notifications use native execution status events and are best effort.
The reporting Lambda can describe this pipeline's executions if EventBridge
omits a large input. Handle duplicates and out-of-order delivery using the
execution ARN and event type. Use the execution result for authoritative status.

## ServiceLambda

`ServiceLambda` runs an ECR image with JSON logging, a dedicated CloudWatch log
group, and active X-Ray tracing. Pass the ECR repository name as a string.
Supply an image tag or digest explicitly, or set a default in CDK context;
the construct does not assume `latest`.

```ts
import { ServiceLambda } from '@saebyn/glowing-telegram-cdk-constructs';

new ServiceLambda(stack, 'Worker', {
  repository: 'worker',
  tagOrDigest: 'v1',
});
```

To configure defaults once, add the following to `cdk.json`, or set the exported
`SERVICE_LAMBDA_CONTEXT` key on a parent scope before creating its children:

```json
{
  "context": {
    "@saebyn/glowing-telegram-cdk-constructs:serviceLambda": {
      "repositoryPrefix": "example",
      "tagOrDigest": "v1",
      "logGroupPrefix": "/example/lambda",
      "logRetentionDays": 7,
      "logGroupRemovalPolicy": "retain",
      "environment": { "LOG_LEVEL": "info" }
    }
  }
}
```

All context fields are optional. Omit trailing slashes in prefixes. The
repository prefix is prepended to the supplied name. When a log prefix is set,
the full log group name defaults to `<prefix>/<supplied-repository-name>-<construct-id>`
and must be unique in the account and region. Explicit settings take
precedence; environment variables merge by key, with `lambdaOptions.environment`
winning. Keep secrets out of context. Without a log prefix or an explicit name,
CloudFormation generates the log group name. Unless overridden, the group uses
CDK's default retention period and is retained on stack deletion.

## RenderPipeline

`RenderPipeline` runs an AWS Batch renderer and reports its lifecycle on a
dedicated EventBridge bus. It owns the starter and status Lambdas, a private
manifest bucket with 14-day expiry, the job definition, and a failure queue
with a CloudWatch alarm. It has no database dependency. Supply a Fargate job
queue, a compatible Batch worker image (`image`), Lambda container images
(`startImage` and `reporterImage`), input and output buckets, and an output
prefix (for example `renders/`). The npm package does not contain or build the
images. Glowing Telegram builds the two Rust Lambda binaries in `render_pipeline/`
using its normal Docker build. The worker subnets must be able to reach S3 and
the Lambda Invoke API. Enable `assignPublicIp` only when your network requires it.

Invoke `pipeline.start` synchronously with `{ renderId, cutList }`. The cut
list uses the version `1.0.0` render format with `inputMedia` and `outputTrack`.
An accepted request returns `{ batchJobId }`; invalid inputs return
`{ rejected }` with a reason. The same function accepts
`{ operation: "cancel", batchJobId }` for jobs belonging to this pipeline.
If the invocation response is lost, don't blindly resubmit: Batch submission
does not provide an idempotency token.

### Rendering from multiple buckets

Existing jobs use `inputBucket` for every input. To mix recordings from several
buckets, configure `additionalInputBuckets: { archive: archiveBucket }` on
`RenderPipeline`. A trusted host can then submit these entries in the same
`cutList.inputMedia` array:

```json
[
  { "s3Location": "day/clip.mkv", "sections": [{ "startFrame": 0, "endFrame": 60 }] },
  { "bucketAlias": "archive", "s3Location": "day/clip.mkv", "sections": [{ "startFrame": 0, "endFrame": 60 }] }
]
```

Omitting `bucketAlias` or using the reserved alias `default` selects `inputBucket`.
Additional aliases are case-sensitive, start with an ASCII letter and contain
up to 64 ASCII letters, digits, underscores or hyphens. The starter rejects
unknown aliases before staging. The worker resolves aliases independently and
downloads each distinct bucket/key pair once. It never searches other buckets
for missing keys.

The worker has read access to all configured input buckets. The host must
authorize each recording and derive both the alias and key from trusted
metadata before invoking the starter. Deploy compatible starter and worker
images before sending aliases.

### Worker contract

The worker gets an attempt ID as its sole argument and reads
`inputs/<attemptId>.json` from `STAGING_BUCKET`. That version-1 manifest
contains `renderId`, `cutList` and `outputKey`. Resolve source objects using
`INPUT_BUCKET` and the optional JSON alias-to-bucket map `ADDITIONAL_INPUT_BUCKETS`.
Upload the MP4 to `outputKey` in `OUTPUT_BUCKET`, and write
`results/<attemptId>/<AWS_BATCH_JOB_ID>.json` to `STAGING_BUCKET` before
exiting successfully. The result is `{ "version": 1, "renderSeconds": 42 }`.
To report progress, invoke `REPORTER_FUNCTION` asynchronously with
`{ renderId, batchJobId, percent }` and a percentage from 1 to 99.

Subscribe to `pipeline.eventBus` using `pipeline.eventSource` and the
exported `RENDER_EVENT_TYPES`. All events carry `version: 1`, `renderId`
and `batchJobId` in `detail`. `RenderProgress` also has `percent`,
`RenderCompleted` has `outputKey` and `renderSeconds`, and `RenderFailed`
has `reason`. Batch terminal events drive completion and failure, including
failures that prevent the worker from starting. Consumers must tolerate
duplicate and out-of-order delivery.

## YouTubeConnections

`YouTubeConnections` manages offline Google OAuth grants for one or more
YouTube channels per opaque owner ID. Supply `image` (a compatible
`lambda.DockerImageCode`), `oauthClientSecret` (an `ISecret` with JSON
`client_id` and `client_secret`) and a registered `redirectUri`. The Rust
image is built separately. Each instance owns a retained DynamoDB table and
KMS key, a stream publisher, a dedicated event bus, `failureQueue` and
`failureAlarm`.

Grant the authenticated host API invoke access to `management` and give
trusted workers access to `credentials` for short-lived tokens. Both are
synchronous Lambda functions. The host must resolve the owner and bind the
OAuth attempt to the initiating session. Subscribe on `eventBus` with
`eventSource`, `YOUTUBE_CONNECTION_EVENT_TYPES` and `detail.version` 1.
See the [invocation and event contracts](https://github.com/saebyn/glowing-telegram/blob/main/docs/youtube-connections.md).

## YouTubeUploadPipeline

`YouTubeUploadPipeline` uploads an MP4 from S3 using a pinned connection from
`YouTubeConnections`. Supply a Fargate queue, a source bucket and key prefix,
the credentials function, the upload worker image and separate starter and reporter Lambda images.
Invoke `start` from a trusted backend and subscribe to `eventBus` using
`eventSource` and `YOUTUBE_UPLOAD_EVENT_TYPES`. The host authorizes the object
and channel and stores the result. Only a confirmed video ID signals completion.
See the [deployment and event contract](https://github.com/saebyn/glowing-telegram/blob/main/docs/youtube-upload-pipeline.md).

## What belongs here

- **Reusable infrastructure behavior:** a construct should own a meaningful
  piece of wiring or policy that callers would otherwise have to reproduce.
  Don't wrap a CDK construct just to forward its props.
- **Media-specific capabilities with a host-neutral contract:** a construct can
  own job submission, retries, permissions, and failure routing. If it needs a
  particular event format or data schema, that contract must be intentionally
  shared, documented, and versioned. Turning a host's table names into props
  does not make its schema part of a shared contract.
- **Construct-owned runtime assets only:** small handlers that implement the
  construct's infrastructure behavior may be packaged with it. Workload
  implementations and their builds stay outside the package; accept compatible
  images or code assets from the caller.

Application stacks, environment discovery, deployment workflows, frontends,
host-specific schemas and migrations, and identity and tenancy policy stay
with the host. Use neutral names in shared code, docs, examples, and fixtures;
don't name specific external host applications.

## Implementation rules

1. **Make dependencies explicit.** Accept CDK interfaces for host-owned
   resources (e.g. `IBucket`, `IVpc`, `ISecret`) and props for image references
   and deployment settings. A construct may use a documented, namespaced CDK
   context key for optional defaults. Don't infer settings from environment
   variables, naming conventions, or checkout paths. Synthesis must not require
   AWS lookups, a repository checkout, or a workload build.
2. **Keep the public interface small.** Export constructs and their props from
   `src/index.ts`. Expose the resource handles callers actually need for
   composition. Prefer stable CDK v2 modules and keep CDK and `constructs` as
   peer dependencies.
3. **Use safe, composable defaults.** Use least-privilege grants, generated
   physical names by default, and stable child IDs. Allow explicit physical
   names where needed to adopt existing resources. Document resource ownership,
   grants, and other side effects. Don't silently add endpoints to a supplied
   VPC, open public access, or opt persistent data into deletion.
4. **Keep the npm artifact self-contained.** Include compiled JavaScript,
   declarations, and any library-owned runtime assets in the tarball. Resolve
   those assets from the installed package, not from the current directory or a
   path into the monorepo.

## Extracting a construct

- Move one construct (or just its reusable part) at a time. Leave host policy
  at the original call site or in a host-local adapter.
- Add synthesis assertions through the public interface. Cover multiple
  instances in the same stack where applicable. Extend the standalone consumer
  fixture as public constructs are added.
- Update existing call sites to import through the package's public entry
  point. Compare the before and after CloudFormation templates: preserve logical
  IDs, physical names, and behavior unless an explicit migration is part of the
  change. Treat resource replacements, new required permissions, and
  incompatible workload contracts as compatibility changes.

## Local validation

From this directory, run `npm ci`, `npm run build`, and `npm test`. The test
packs the library, installs the tarball into a temporary standalone app with
the CDK peers, and type-checks and synthesizes that app. It does not deploy
anything or require AWS credentials.
