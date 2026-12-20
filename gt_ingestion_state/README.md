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
| `get_transcription_metadata` | `recording_id` | `metadata` containing `silence` and optional `duration` in seconds |
| `save_transcription` | `recording_id`, `transcription` | No additional fields |
| `get_transcription` | `recording_id` | `transcription` |
| `save_summary` | `recording_id`, `summary` | No additional fields |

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
