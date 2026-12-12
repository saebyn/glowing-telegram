# Reusable YouTube connections

The public CDK construct runs the Rust image built from `youtube_connections/`.
The release workflow provisions the ECR repository in RepoStack before building
the `youtube_connections` target in batch 1. Supply the deployed image explicitly.

## Composition

```ts
import { YouTubeConnections } from '@saebyn/glowing-telegram-cdk-constructs';
import { DockerImageCode } from 'aws-cdk-lib/aws-lambda';

const connections = new YouTubeConnections(this, 'YouTubeConnections', {
  oauthClientSecret, // JSON with client_id and client_secret
  redirectUri: 'https://example.com/oauth/youtube/callback',
  image: DockerImageCode.fromEcr(repository, { tagOrDigest }),
});
connections.management.grantInvoke(hostApi);
connections.credentials.grantInvoke(uploadWorker);
```

Use distinct IAM roles for the host and workers. The host establishes the
authenticated owner, actor permissions, and session-bound callback context.
The construct trusts IAM-authorized callers to supply that owner context. It
cannot independently authenticate end users. It scopes all stored connection
and authorization-attempt reads and writes to that owner. It never provides
an HTTP endpoint. Do not expose raw invocation or credential responses to
browsers. Disable request/response body logging at the host and worker.

The OAuth client must have the YouTube Data API enabled, appropriate consent
configuration, and the exact configured redirect URI registered. Every
instance has its own credential key and table, and accepts one OAuth client
configuration. Do not replace an OAuth client secret with credentials for a
different client without planning reconnection. Use separate OAuth clients
as appropriate for distinct deployments.

## Invocation contract v1

Invoke the relevant function synchronously with a JSON object containing
`operation` and `ownerId`, for example
`{"operation":"listConnections","ownerId":"owner-a"}`. The response
is either `{"ok":true,"result":...}` or
`{"ok":false,"error":{"code":"..."}}`. Handle invocation failures separately.
All operations require `ownerId` (1–128 ASCII letters, digits, underscores,
or hyphens). Connection and attempt IDs are UUID strings.

| Management operation | Additional input | Result |
| --- | --- | --- |
| beginAuthorization | connectionId (optional, for reconnect) | authorizationUrl, attemptId, connectionId, expiresAt |
| completeAuthorization | attemptId, state, code | Connection |
| checkConnection | connectionId | channelId, revision after verifying offline access with a refresh |
| getConnection | connectionId | Connection |
| listConnections | cursor (optional, opaque returned connection UUID) | connections, cursor (null at end) |
| disconnectConnection | connectionId | Connection |

Connection fields: id, ownerId, channelId, channelTitle, status,
grantedScopes, revision, connectedAt, updatedAt. Timestamps are ISO UTC.
Statuses are connected, reauthorization_required, and disconnected.
Multiple connections per owner are supported. Host policy may limit them.

Only the credentials function accepts `getAccessToken` with connectionId
and optional boolean forceRefresh (defaults false). Its result includes
accessToken, expiresAt, channelId and revision. Never expose it to the host UI
or include it in job payloads, tracing, logs, events or errors.

## OAuth flow and recovery

1. Authenticate the host user and authorize connection management.
2. Invoke beginAuthorization using the resolved owner. Save attemptId,
   the initiating user/session, and any application-specific return context
   server-side. Redirect to authorizationUrl.
3. After Google redirects, validate that the callback belongs to the initiating
   host session and owner. Invoke completeAuthorization with the saved attemptId
   and returned code and state. Redirect to the appropriate host page.
4. On success, persist or display the returned connection reference. On denial
   or callback failure, retain the old connection and allow a new attempt.

Authorization attempts expire after 15 minutes. The service checks expiry explicitly. TTL is
cleanup only. PKCE uses S256 and a random verifier encrypted with KMS.
The state is random and only its hash is stored. An attempt is conditionally
consumed before exchanging its code. Retrying a failed or interrupted exchange
requires starting authorization again. Existing credentials are not cleared
by beginning or abandoning authorization. The service requests offline access
and checks both youtube.upload and youtube.readonly scopes. A successful
connection requires an unambiguous authenticated YouTube channel and a nonempty
refresh token. If Google omits the refresh token, the attempt fails without
replacing existing credentials. Reconnect must target the same channel.
Connecting a different channel requires a new connection ID.

The service uses separate Serde request enums for management and credentials.
It reuses cached access tokens until five minutes before expiration. Refresh
is coordinated with a 90-second lease and optimistic conditional writes.
Lifecycle revisions advance on connection, reconnect, grant failure, and
disconnect. Internal write versions also advance during refreshes. An
intervening reconnect/disconnect fences stale refresh responses. A worker
receiving a provider 401 may request one forced refresh before treating
persistent authorization failure as a recovery condition.

Disconnect invalidates the connection and removes active token ciphertext
from the current record.
It does not yet revoke Google's grant or invalidate already issued access
tokens. Google-side revocation and retained backup/stream data deletion policy
must be reviewed before production use. Workers must obtain authorization
before starting or resuming transfer and respect connection changes. A token
already in memory may remain valid until expiry.

### Errors

| Code | Meaning / action |
| --- | --- |
| INVALID_REQUEST | Fix the request or use the proper function |
| CONNECTION_NOT_FOUND | Unknown connection for this owner |
| CONNECTION_DISCONNECTED | Require explicit reconnect |
| REAUTHORIZATION_REQUIRED, INSUFFICIENT_SCOPES | Request authorization. Preserve pending application work |
| AUTHORIZATION_INVALID | Start a new authorization attempt |
| REFRESH_TOKEN_MISSING | Authorization did not return an offline grant. start a new attempt |
| CHANNEL_MISMATCH, CHANNEL_UNAVAILABLE | Reject reconnect / select a valid channel |
| REFRESH_IN_PROGRESS, CONFLICT | Re-read state. Retry with bounded backoff, or restart stale authorization |
| PROVIDER_UNAVAILABLE, SERVICE_UNAVAILABLE | Retry transient failures with bounded backoff |
| OAUTH_CONFIGURATION_ERROR, CREDENTIAL_TOO_LARGE | Investigate configuration/provider contract |

## Events

DynamoDB Streams emits only committed lifecycle revision changes on the
instance's EventBridge bus. Match `connections.eventSource`, the exported
`YOUTUBE_CONNECTION_EVENT_TYPES` and `detail.version` equal to 1. The example
source below is illustrative. The event version describes the schema, while
revision orders changes to one connection.

```json
{
  "source": "youtube.connections.example",
  "detail-type": "YouTubeConnectionChanged",
  "detail": {
    "version": 1,
    "ownerId": "owner-a",
    "connectionId": "connection UUID",
    "channelId": "YouTube channel ID",
    "revision": 2,
    "status": "connected"
  }
}
```

Delivery is at least once within the bounded stream retry window. Consumers
must deduplicate and compare revisions, re-read authoritative connection state
before resuming jobs, and reconcile missed notifications. A failed stream batch
goes to the failure queue. Its CloudWatch alarm is exposed for host notification
configuration. The queue contains stream failure metadata, not plaintext
credentials. Connection tables and KMS keys are retained on stack deletion.
No credentials or OAuth codes belong in lifecycle event payloads.

## Validation

From the repository root:

```sh
cargo fmt -p youtube_connections -- --check
cargo test -p youtube_connections
cargo clippy -p youtube_connections --all-targets
cd cdk-constructs
npm ci
npm run build
npm test
```

The Rust tests use local fakes for AWS and Google. the CDK test synthesizes
two instances and checks resource and invocation isolation. Before production
use, validate real KMS context binding, DynamoDB conditional writes and stream
delivery in a non-production deployment, with an authorized test Google
OAuth client/channel. Exercise normal consent, refresh, revoked grant,
wrong-channel reconnect, disconnect, and provider/stream failure recovery.

The upload job construct and host-specific publishing workflow are separate
follow-up work.
