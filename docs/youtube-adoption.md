# Using YouTube connections in Glowing Telegram

GT supports one YouTube channel per Cognito user. The API obtains the owner from
the verified Cognito `sub`. The management Lambda receives only that owner.
The worker receives its own invoke grant for the credentials Lambda. See the
[service contract](youtube-connections.md) for refresh and lifecycle semantics.

## Before deployment

1. Build and publish the matching Lambda and worker images with the release
   workflow. Keep the existing `YoutubeAppSecret` resource. It must contain
   `client_id` and `client_secret`. Register the exact deployed frontend URL
   with path `/youtube/callback` on the Google OAuth client. The CDK app sets
   this URI from the frontend domain. The old `redirect_url` field is ignored.
2. Pause new submissions and drain the old queue, including throttled jobs.
   Reconcile any existing resumable sessions with YouTube before switching.
   A legacy upload with an unbound resume URL cannot safely be reassigned.
3. Roll out the backend and status-based frontend together. Existing users
   must reconnect once in Profile and verify the displayed channel. Each new
   connection needs fresh consent for upload and read-only channel access.
   Existing per-user secrets remain untouched. The old grant did not pin a
   channel ID, so the adapter never guesses an identity or imports a token.
4. Requeue unfinished work only after checking the downstream result. Old
   queue entries without a binding fail closed. Connection failures return to
   the existing upload failure path. Check the failure reason before retrying.
5. For rollback, pause submissions, reconcile in-flight work, and restore the
   previous backend and frontend releases together. Retain the connection
   table and key. Legacy credentials may need fresh authorization. Retire
   old secrets separately after verifying the migration and rollback window.

## Adapter behavior

- `POST /auth/youtube/url` starts consent. The host keeps the latest attempt
  ID per user with the Cognito `origin_jti` in a temporary table. Token
  revocation is enabled for the user pool client. An ID token missing either
  required claim is rejected. A newer authorization supersedes a pending one.
- `POST /auth/youtube/callback` checks the initiating session and forwards
  the stored attempt ID, state and code. The service checks expiry, single use
  and channel identity. Success returns `/profile`.
- `GET /auth/youtube/connection` returns public profile information. The old
  token route is removed. Both profile and queue admission reject ambiguous
  connection lists.
- `POST /upload/youtube` verifies offline access once per request and atomically
  queues up to 100 distinct episodes, saving the owner, connection and channel.
  The worker checks the channel before sending any media and obtains fresh
  credentials after backoff. The ordinary episode API ignores writes to the
  binding, queue controls and upload session URL.

## Validation

Run the Rust workspace tests and the CDK build, tests and synthesis. With
Python 3.11+ and boto3 installed, run
`python3 -m unittest discover -s youtube_uploader_lambda`. In an isolated
deployment verify the Cognito claims, new consent, denied and wrong-channel
reconnections, upload preflight, revoked access and a private test upload.
Confirm the selected channel and resulting video ID directly with YouTube.
