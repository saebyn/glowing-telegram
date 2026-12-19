# Ingestion state interface

This crate defines storage-independent Rust types and a typed client for a
host-provided ingestion state Lambda. The host owns persistence, including the
meaning of the opaque `recording_id` string. This crate has no database models
or database dependencies.

## Protocol

Both requests and successful responses are JSON objects tagged by `operation`.
The initial interface implements only these operations:

| Operation | Request fields | Successful response fields |
| --- | --- | --- |
| `get_transcription` | `recording_id` | `segments` |
| `save_summary` | `recording_id`, `summary` | No additional fields |

For example, `{"operation":"get_transcription","recording_id":"recording-1"}`
returns
`{"operation":"get_transcription","segments":[{"start":0.0,"end":1.5,"text":"Hello"}]}`.

The `summary` is a complete `SummarizationOutput`: `summary_context`,
`summary_main_discussion`, `title`, `keywords`, `highlights`, `attentions`, and
`transcription_errors`. Timestamps retain the summarizer's recording-relative
seconds representation. The JSON field names and structured summary contents
are unchanged from the existing summarization worker.

The host returns `{"operation":"save_summary"}` only after persistence
succeeds. Errors are returned through the direct-invocation Lambda runtime,
which sets the invocation's `FunctionError` and returns a diagnostic payload.
This is not an API Gateway HTTP response envelope.

## Client

Construct `Client::new(aws_sdk_lambda::Client::new(&aws_config), function_arn)`
using a host-provided function ARN. Call `get_transcription(recording_id)` or
`save_summary(recording_id, &summary)`. Each call uses synchronous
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
