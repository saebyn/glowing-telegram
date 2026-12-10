# Reusable recording ingestion contract (v1)

Status: **proposed wire contract**. The versioned Rust types live in
[`types/src/ingestion.rs`](../types/src/ingestion.rs), with serialization and
validation tests. This document is a contract for future infrastructure and
worker changes; the deployed ingestion state machine, Batch worker, and
transcriber **do not yet implement this contract**.

## Purpose and boundary

A consuming application supplies an already-uploaded **individual recording**.
The reusable ingestion construct processes it and reports results without
depending on that application's domain database, HTTP API, multipart upload
implementation, or retention policy.

- **Host application**: authenticates users; authorizes tenant, job, and
  object ownership; owns upload and source storage; tracks ingestion jobs;
  starts processing; consumes results; persists metadata; controls retention.
- **Reusable construct**: takes the host's S3 buckets and completion
  destination as CDK properties; creates **new, isolated** functions, Batch
  job definitions, orchestration, IAM roles, durable retries, and completion
  notifications. It does not repurpose or reconfigure legacy resources.
- **Processing worker**: reads a designated S3 source, creates media artifacts,
  and publishes a versioned result manifest. No DynamoDB or PostgreSQL access
  is required by the worker in this design.
- **Host completion handler**: checks the persisted job and notification
  identity, reads and validates the manifest and artifact namespace, and writes
  results to its own persistence system. It is the only authoritative writer of
  the host's application metadata.

**Legacy deployments remain untouched.** Existing Lambda functions, Batch jobs,
Step Functions, event triggers, DynamoDB persistence, and invocation contracts
continue operating exactly as before. They are not migrated or switched to new
adapters as part of this work. New reusable constructs create **separate runtime
resources and worker entrypoints**. Their implementations may copy useful
existing processing code or extract narrowly scoped libraries, provided that
legacy behavior remains unchanged. Do not introduce a compatibility framework
around the old application merely to share code.

**The first scope is recording media preparation**: counted source metadata,
frame-preserving standalone HLS, audio extraction, waveform peaks, keyframes,
and silence intervals. Stream-wide transcription, summarization, embeddings,
and editorial lifecycle transitions are separate follow-up contracts. The
request deliberately has no logical stream ID or application-specific status.

## Deployment configuration and permissions

The eventual CDK construct should accept at least:

| Property | Purpose |
| --- | --- |
| `sourceBucket: s3.IBucket` | Host-owned storage containing uploaded source recordings |
| `artifactsBucket: s3.IBucket` | Destination for generated artifacts and result manifests |
| `completionQueue: sqs.IQueue` | Host-owned durable notification destination |
| `sourcePrefix` / `artifactPrefix` | Construct-level allowed key namespaces |
| Processing settings | Explicit versioned settings for audio selection, HLS, silence, etc. |

The construct should expose its own processing state machine (or an equivalent
narrowly scoped invoker) for trusted backend callers. It need not expose an HTTP
endpoint. Its resources must be separately instantiated instead of attaching
new triggers or permissions to the legacy deployment. Neither S3 bucket nor
completion destination is selected by an untrusted runtime request.

The host establishes an immutable, non-overwriting source key for every
upload. Its authenticated backend validates that the source key, job, and
recording belong to the tenant **before** dispatch. Prefixes constrain what
processing roles can read/write, but prefixes alone are not tenant
authorization. The worker uses `HeadObject` to check the expected size and ETag
before reading bytes. S3 ETags, especially for multipart uploads, are not
checksums; applications needing end-to-end integrity must also use an
appropriate checksum. The source object must not be replaced while a job
runs. Bucket policies, application ownership checks, and unique object keys
all matter.

The construct needs S3 read access only to authorized source prefixes, S3
write access only to its output prefixes, and SQS send permission only on the
configured completion queue. No blanket permission to enumerate arbitrary
buckets, write another application's database, or delete source objects.

## Wire format

All objects use camelCase JSON and `contractVersion: "1.0.0"`. The Rust
types reject unknown fields and unsupported contract versions. The host and
worker must also invoke the supplied semantic validators; Serde deserialization
alone does not check IDs, safe S3 keys, positive frame counts, and so on.

### Trusted start request

```json
{
  "contractVersion": "1.0.0",
  "tenantId": "tenant-1",
  "recordingId": "recording-1",
  "jobId": "job-1",
  "source": {
    "key": "tenant-1/recording-1/upload-1.mkv",
    "sizeBytes": 1024,
    "etag": "\"example-multipart-etag\""
  }
}
```

IDs are opaque to the worker and must not be interpreted as application
database keys. A job ID identifies one attempt. A retry of an interrupted
execution may reuse that ID; a new logical processing attempt uses a new job ID.
The source key, size, and ETag bind results to the exact expected upload.
Bucket names are configured by the construct, not supplied in the request.

### Successful result manifest

The worker writes a JSON manifest in the configured artifact bucket, under an
immutable job-specific prefix, **after** all required objects have been written
and validated. The `ingestionVersions` map uses completed **per-step**
versions, not the legacy singular ingestion version.

```json
{
  "contractVersion": "1.0.0",
  "tenantId": "tenant-1",
  "recordingId": "recording-1",
  "jobId": "job-1",
  "source": {
    "key": "tenant-1/recording-1/upload-1.mkv",
    "sizeBytes": 1024,
    "etag": "\"example-multipart-etag\""
  },
  "metadata": {
    "frameCount": 600,
    "durationSeconds": 10.0,
    "ffprobeMetadata": { "streams": [], "format": {} }
  },
  "artifacts": {
    "hlsPlaylistKey": "jobs/job-1/hls/index.m3u8",
    "audioKey": "jobs/job-1/audio.wav",
    "waveformKey": "jobs/job-1/peaks.json",
    "keyframes": [
      { "frame": 120, "key": "jobs/job-1/keyframes/120.jpg" }
    ],
    "silenceIntervals": [
      { "startSeconds": 2.0, "endSeconds": 3.0 }
    ]
  },
  "ingestionVersions": {
    "metadata": "v1.1.0",
    "transcode_hls": "v1.3.0"
  }
}
```

The JSON is illustrative; `frameCount` must be the *measured* source video
frame count. Successful HLS must preserve that count and pass the existing
completed-encode checks. It cannot be derived from duration or nominal FPS.
Frame numbers are recording-local, zero-based, and less than `frameCount`.
The native source frame rate is **not** inferred or declared by this v1
contract; the host's frame-rate policy remains independent.

`durationSeconds` may be null if the source duration is unknown; when
present it is finite and positive. `audioKey` and `waveformKey` may be null
for media without usable audio. `keyframes` and `silenceIntervals` may be
empty. The manifest requires positive, JSON-safe `frameCount`,
`metadata` and `transcode_hls` completed step versions, and a nonempty
HLS playlist key. S3 object keys are relative to the configured **artifact**
bucket, not URLs.

The existing worker publishes keyframe S3 keys and a legacy HLS segment
array. The adapter will have to obtain recording-local frame numbers for the
new `keyframes` shape while preserving compatibility with legacy consumers.
Existing output paths and the render input contract must not silently change.

### Completion notification

On success, the construct sends a small, retryable notification pointing to
the manifest:

```json
{
  "contractVersion": "1.0.0",
  "tenantId": "tenant-1",
  "recordingId": "recording-1",
  "jobId": "job-1",
  "outcome": {
    "status": "succeeded",
    "manifest": { "key": "jobs/job-1/result.json" }
  }
}
```

On terminal failure, it sends:

```json
{
  "contractVersion": "1.0.0",
  "tenantId": "tenant-1",
  "recordingId": "recording-1",
  "jobId": "job-1",
  "outcome": {
    "status": "failed",
    "error": {
      "code": "SOURCE_UNAVAILABLE",
      "message": "source object is no longer available",
      "retryable": false
    }
  }
}
```

`PROCESSING_FAILED` and `ARTIFACT_WRITE_FAILED` are other potential
failure codes. Precise retryability and error taxonomy will be implemented
alongside the orchestration. Notifications contain no credentials, presigned
URLs, or full media payloads.

## Execution and failure semantics

1. The host durably creates a tenant-owned pending job and confirms that the
   upload is complete. Authorization, quotas, and object key selection happen
   here, not inside the shared worker.
2. Its backend dispatches the request to the construct's trusted invoker.
   Invocation admission is **not** a claim that processing has finished.
3. The orchestration records the job attempt and validates object identity,
   then runs and retries individual media-preparation tasks under an
   immutable job-specific output prefix.
4. After a successful source probe, transcode, and artifact upload, the
   worker writes the result manifest **last**. It must not publish a successful
   completion for incomplete outputs.
5. The construct delivers completion through the supplied durable queue.
   A queue consumer verifies that the notification's tenant, recording,
   and job IDs match its own persisted job; on success it fetches the manifest,
   checks its binding to the original request, checks artifact prefixes and
   readiness, and applies one idempotent metadata update.
6. Failure notifications mark only the matching active attempt failed.
   Newer attempts and existing editorial data must not be overwritten by
   delayed notifications from older attempts.

Expect **at-least-once** completion delivery. Consumers must safely process
duplicates and out-of-order messages. A successful processing execution does
not imply successful host database persistence. The host needs reconciliation
for missing/delayed notifications and a way to replay a valid manifest.
Completion-delivery failures must be retried and surfaced (for example through
SQS redrive and Step Functions failure reporting), never silently dropped.

The v1 worker may initially reprocess all recording-preparation steps for a new
attempt. A later optimization may use a host-provided, verified previous
manifest to plan incremental reruns. **New reusable workers must not fetch their step-version
plan from DynamoDB implicitly.** Legacy workers retain their current behavior.
New artifacts should use immutable,
attempt/version-scoped keys so an unsuccessful retry cannot replace already
published results.

## Source retention and rendering

The host owns source retention. A source bucket may contain only temporary
objects with a short, automatic lifecycle; the construct must not archive or
copy them indefinitely. It also must not delete source uploads on behalf of
the host.

A source may expire before processing begins or during a retry. In that case,
report failure; the existence of some preview artifacts is not proof that a
complete result is available. Automatically resuming processing after source
expiration is impossible unless an independent usable source was retained.

Current rendering workflows that read the original media directly still need
that source for later renders. A prepared HLS preview is **not** automatically
an equivalent rendering master. The consuming application must decide when
editing and rendering stop being available, or provide a future renderable
intermediate or re-upload workflow. The reusable ingestion construct should
not make this product decision.

## New implementation path (not implemented in this PR)

1. **Create new worker entrypoints** for reusable recording preparation. Copy
   the needed media-processing logic from existing workers where appropriate,
   or extract narrowly scoped shared libraries without altering legacy
   behavior. New workers accept explicit inputs and produce versioned results;
   they do not depend on legacy DynamoDB records.
2. **Create a new reusable CDK ingestion construct** that instantiates its own
   isolated worker runtime, queue or state machine, permissions, artifact
   storage integration, retries, and completion delivery. No existing Lambda
   contract, trigger, Batch definition, or deployment is changed.
3. **Connect an adopting host** by supplying its storage and result destination;
   the host persists results in its own data model. New processing does not
   perform DynamoDB/PostgreSQL dual writes.
4. **Extend the new processing path** with independently scoped transcription,
   summarization, and indexing as follow-up capabilities, reusing code where
   useful rather than migrating legacy workers.

The existing application's video ingester, transcription handler, and metadata
writers **must not be edited or redirected** as part of this project. They keep
their current deployment and storage behavior until the existing application
is intentionally retired through a separate decision. Contract changes must
update the Rust types, this document, and serialization fixtures/tests
together.
