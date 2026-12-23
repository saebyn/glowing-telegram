# Ingestion state interface

This crate defines storage-independent Rust types and a typed client for a
host-provided ingestion state Lambda. The host owns persistence, including the
meaning of the opaque `recording_id` string. This crate has no database models
or database dependencies.

## Protocol

Both requests and successful responses are JSON objects tagged by `operation`.
The interface supports these operations:

| Operation | Request fields | Successful response fields |
| --- | --- | --- |
| `get_recording_playlists` | `recording_ids` | `playlists`, one `{recording_id, playlist_key}` per recording in any order. Required for static stream playlists. |
| `get_stream_ingestion_source` | `stream_id` | `source.prefix` |
| `set_recording_count` | `stream_id`, `count` | No additional fields |
| `associate_recording` | `stream_id`, `recording_id` | No additional fields |
| `get_recording_ingestion_info` | `recording_id` | `info.audio_key`, `info.duration` in seconds |
| `set_recording_start_time` | `recording_id`, `start_time` | No additional fields |
| `get_embedding_input` | `recording_id` | `input` containing transcription text, optional structured summary and previously embedded text |
| `save_embeddings` | `recording_id`, `results` | No additional fields |
| `get_ingestion_versions` | `recording_id` | `versions` mapping processing steps to version strings |
| `save_video_ingestion_results` | `recording_id`, `results` | No additional fields |
| `get_transcription_metadata` | `recording_id` | `metadata` containing `silence` and optional `duration` in seconds |
| `save_transcription` | `recording_id`, `transcription` | No additional fields |
| `get_transcription` | `recording_id` | `transcription` |
| `save_summary` | `recording_id`, `summary` | No additional fields |

The GT parent workflow reads the stream prefix, lists S3 objects and saves
the count. It passes the archive key as the recording ID, input key and
output key, along with speech track 1, to the processing workflow and waits
for completion. The child associates each recording after its video job
succeeds. The sequential loop
reads the audio key and duration together and saves the current start time
in seconds before transcription. The iterator, duration arithmetic and rolling
context stay in the workflow. The host must fail a lookup when required
source or recording fields are missing.

The embedding worker compares exact input strings independently against
`existing.transcription` and `existing.summary`. Missing vectors have no
previous text. Each supplied result pairs the input `content` with a `vector`
of floats. The host saves supplied results together, preserves omitted types
and resolves recording associations internally.

The video worker compares stored versions with its own step versions before
downloading the recording. A new recording returns an empty map. Lookup
errors fail the job. When every step is current, the worker exits immediately.
An HLS refresh also refreshes source metadata and the exact video frame count.

Existing GT inputs keep their original version strings. For other inputs,
affected step versions include a digest of their source, destination and
audio selection. A track change refreshes audio, peaks and silence. A changed
output key refreshes published media. A changed source key refreshes every
step. Replacing bytes under the same source key still requires explicit
invalidation.

Each supplied result carries its own `version` and `value`. The host updates
these together and leaves omitted steps untouched. A peaks-only save looks
like this.

```json
{
  "operation": "save_video_ingestion_results",
  "recording_id": "recording.mkv",
  "results": {
    "peaks": { "version": "v1.0.0", "value": "peaks/recording.mkv" }
  }
}
```

The `audio` and `transcode` results correspond to the `audio_upload` and
`transcode_hls` steps. The other result names match their step names.
An empty `silence` list replaces previous detections. The worker sends a
single save after all selected tasks succeed and waits for acknowledgement.
S3 uploads can already exist if a task or the save fails.

Both transcription operations use the same complete `Transcription`. It contains
`text`, `language`, and ordered `segments`. Each segment requires `start`, `end`,
`text`, `tokens`, `temperature`, `avg_logprob`, `compression_ratio`, and
`no_speech_prob`. The summarizer selects only start, end and text for its prompt.

The audio worker uses the recording ID for both operations and reads the audio
directly from S3 using its separate object key. Missing silence intervals or
duration are independent fallbacks. If the metadata call fails, the worker
transcribes the complete audio. Failed writes fail the job.

The `summary` is a complete `SummarizationOutput`: `summary_context`,
`summary_main_discussion`, `title`, `keywords`, `highlights`, `attentions`, and
`transcription_errors`. Timestamps retain the summarizer's recording-relative
seconds representation. The JSON field names and structured summary contents
are unchanged from the existing summarization worker.

The host returns the matching save operation tag only after persistence
succeeds. Errors are returned through the direct-invocation Lambda runtime,
which sets the invocation's `FunctionError` and returns a diagnostic payload.
This is not an API Gateway HTTP response envelope.

## Client

Construct `Client::new(aws_sdk_lambda::Client::new(&aws_config), function_arn)`
using a host-provided function ARN. Each call uses synchronous
`RequestResponse` invocation and awaits completion.

The client distinguishes SDK invocation failures, Lambda handler failures,
unexpected status codes, missing or malformed payloads, and responses for the
wrong operation. An HTTP 200 response with `FunctionError` is a failure. When
available, `Error::Function` exposes the runtime's `errorType` and
`errorMessage` as a `FunctionDiagnostic`.

Processing payloads pass directly between the worker and state Lambda; they
must fit Lambda's synchronous request and response payload limits. They must
not be put in Step Functions execution state. This increment adds no paging,
chunking, or storage fallback. S3 operations remain direct AWS SDK operations
using host-provided bucket configuration and permissions.

Future operations can add request and response variants as workers adopt the
interface. They do not require changing the client transport or prescribing a
host's persistence model.

## TypeScript bindings

The Rust request, response and diagnostic types are the source of truth.
After changing the protocol, regenerate the committed bindings from the
workspace root and test the packed npm consumer.

```sh
cargo run --locked -p gt_ingestion_state --features typescript --example export_typescript
(cd cdk-constructs && npm ci && npm test)
```

The optional `typescript` feature enables ts-rs for generation. Normal worker
builds do not depend on ts-rs. The Rust workflow checks that regeneration leaves
`cdk-constructs/src/generated/ingestion-state/index.ts` unchanged.
