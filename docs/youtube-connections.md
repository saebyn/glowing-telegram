# Reusable YouTube connections

`YouTubeConnections` (CDK: `lib/youtubeConnections.ts`) provides independent
YouTube OAuth connection management. It is not instantiated in the existing
application stack. It uses one Rust Lambda container image with distinct management, credential
and event-publisher roles. The legacy OAuth and upload services are unchanged.
Provision the new image repository in RepoStack before publishing the image;
the opt-in docker-bake target is intentionally outside existing default groups
until the image repository is available.

## Composition

```ts
const connections = new YouTubeConnections(this, 'YouTubeConnections', {
  oauthClientSecret, // JSON: {"client_id": "...", "client_secret": "..."}
  redirectUri: 'https://example.com/oauth/youtube/callback',
  eventBus,
  tagOrDigest: 'published-immutable-tag',
});
connections.grantManageConnections(hostApi);
connections.grantUseConnection(uploadWorker);
```

Use distinct IAM roles for the host and workers. The host establishes the
authenticated tenant, actor permissions, and session-bound callback context.
The construct trusts IAM-authorized callers to supply that tenant context; it
cannot independently authenticate end users. It scopes all stored connection
and authorization-attempt reads and writes to that tenant. It never provides
an HTTP endpoint. Do not expose raw invocation or credential responses to
browsers. Disable request/response body logging at the host and worker.

The OAuth client must have the YouTube Data API enabled, appropriate consent
configuration, and the exact configured redirect URI registered. Every
instance has its own credential key and table, and accepts one OAuth client
configuration. Do not replace an OAuth client secret with credentials for a
different client without planning reconnection. Use separate OAuth clients
as appropriate for distinct deployments.

## Invocation contracts

Invoke the relevant function synchronously with a JSON object. The response
is either `{"ok":true,"result":...}` or
`{"ok":false,"error":{"code":"..."}}`. Handle invocation failures separately.
All operations require `tenantId` (1–128 ASCII letters, digits, underscores,
or hyphens). Connection and attempt IDs are UUID strings.

| Management operation | Additional input | Result |
| --- | --- | --- |
| beginAuthorization | connectionId (optional, for reconnect) | authorizationUrl, attemptId, connectionId, expiresAt |
| completeAuthorization | attemptId, state, code | Connection |
| getConnection | connectionId | Connection |
| listConnections | cursor (optional, opaque returned connection UUID) | connections, cursor (null at end) |
| disconnectConnection | connectionId | Connection |

Connection fields: id, tenantId, channelId, channelTitle, status,
grantedScopes, revision, connectedAt, updatedAt. Timestamps are ISO UTC.
Statuses are connected, reauthorization_required, and disconnected.
Multiple connections per tenant are supported; host policy may limit them.

Only the credentials function accepts `getAccessToken` with connectionId
and optional boolean forceRefresh (defaults false). Its result includes
accessToken, expiresAt, channelId and revision. Never expose it to the host UI
or include it in job payloads, tracing, logs, events or errors.

## OAuth flow and recovery

1. Authenticate the host user and authorize connection management.
2. Invoke beginAuthorization using the resolved tenant. Save attemptId,
   the initiating user/session, and any application-specific return context
   server-side. Redirect to authorizationUrl.
3. After Google redirects, validate that the callback belongs to the initiating
   host session and tenant. Invoke completeAuthorization with the saved attemptId
   and returned code and state. Redirect to the appropriate host page.
4. On success, persist or display the returned connection reference. On denial
   or callback failure, retain the old connection and allow a new attempt.

Authorization attempts expire after 15 minutes (checked explicitly; TTL is
cleanup only). PKCE uses S256 and a random verifier encrypted with KMS.
The state is random and only its hash is stored. An attempt is conditionally
consumed before exchanging its code; retrying a failed or interrupted exchange
requires starting authorization again. Existing credentials are not cleared
by beginning or abandoning authorization. The service requests offline access
and checks both youtube.upload and youtube.readonly scopes. A successful
connection requires an unambiguous authenticated YouTube channel and a nonempty
refresh token. If Google omits the refresh token, the attempt fails without
replacing existing credentials. Reconnect must target the same channel.
Connecting a different channel requires a new connection ID.

The request and persistence schemas use Serde types; management and credential invocations are distinct request enums. Cached access tokens are reused until five minutes before expiration. Refresh
is coordinated with a 90-second lease and optimistic conditional writes.
Lifecycle revisions advance on connection, reconnect, grant failure, and
disconnect; internal write versions also advance during refreshes. An
intervening reconnect/disconnect fences stale refresh responses. A worker
receiving a provider 401 may request one forced refresh before treating
persistent authorization failure as a recovery condition.

Disconnect is local in this initial implementation: it invalidates the
connection and removes active token ciphertext from the current record.
It does not yet revoke Google's grant or invalidate already issued access
tokens. Google-side revocation and retained backup/stream data deletion policy
must be reviewed before production use. Workers must obtain authorization
before starting or resuming transfer and respect connection changes; a token
already in memory may remain valid until expiry.

### Errors

| Code | Meaning / action |
| --- | --- |
| INVALID_REQUEST | Fix the request or use the proper function |
| CONNECTION_NOT_FOUND | Unknown connection in this tenant |
| CONNECTION_DISCONNECTED | Require explicit reconnect |
| REAUTHORIZATION_REQUIRED, INSUFFICIENT_SCOPES | Request authorization; preserve pending application work |
| AUTHORIZATION_INVALID | Start a new authorization attempt |
| REFRESH_TOKEN_MISSING | Authorization did not return an offline grant; start a new attempt |
| CHANNEL_MISMATCH, CHANNEL_UNAVAILABLE | Reject reconnect / select a valid channel |
| REFRESH_IN_PROGRESS, CONFLICT | Re-read state; retry with bounded backoff, or restart stale authorization |
| PROVIDER_UNAVAILABLE, SERVICE_UNAVAILABLE | Retry transient failures with bounded backoff |
| OAUTH_CONFIGURATION_ERROR, CREDENTIAL_TOO_LARGE | Investigate configuration/provider contract |

## Events

DynamoDB Streams emits only committed lifecycle revision changes on the
configured EventBridge bus:

```json
{
  "source": "glowing-telegram.youtube-connections",
  "detail-type": "YouTubeConnectionChanged",
  "detail": {
    "tenantId": "tenant-a",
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
goes to the failure queue; its CloudWatch alarm is exposed for host notification
configuration. The queue contains stream failure metadata, not plaintext
credentials. Connection tables and KMS keys are retained on stack deletion.
No credentials or OAuth codes belong in lifecycle event payloads.

## Validation

From the repository root:

```sh
cargo fmt -p youtube_connections -- --check
cargo test -p youtube_connections
cargo clippy -p youtube_connections --all-targets
cd cdk
npm ci
npm run build
npm test -- --runInBand youtubeConnections.test.ts
```

The Rust tests use local fakes for AWS and Google; the CDK test synthesizes
two instances and checks resource and invocation isolation. Before production
use, validate real KMS context binding, DynamoDB conditional writes and stream
delivery in a non-production deployment, with an authorized test Google
OAuth client/channel. Exercise normal consent, refresh, revoked grant,
wrong-channel reconnect, disconnect, and provider/stream failure recovery.

The upload job construct and host-specific publishing workflow are separate
follow-up work.
