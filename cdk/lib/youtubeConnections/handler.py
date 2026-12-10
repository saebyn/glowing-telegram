"""Internal, tenant-scoped YouTube connection operations.

The caller is an IAM-authorized backend, not an end user. Never log invocation
payloads, provider response bodies, tokens, authorization URLs or OAuth codes.
"""
import base64
import hashlib
import hmac
import json
import logging
import os
import re
import secrets
import time
import uuid
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import HTTPRedirectHandler, Request, build_opener

import boto3
from botocore.exceptions import ClientError

SCOPES = (
    "https://www.googleapis.com/auth/youtube.upload",
    "https://www.googleapis.com/auth/youtube.readonly",
)
AUTH_URL = "https://accounts.google.com/o/oauth2/v2/auth"
TOKEN_URL = "https://oauth2.googleapis.com/token"
CHANNEL_URL = "https://www.googleapis.com/youtube/v3/channels"
AUTH_TTL = 900
TOKEN_BUFFER = 300
LEASE_TTL = 90
PUBLIC_FIELDS = (
    "id", "tenantId", "channelId", "channelTitle", "status",
    "grantedScopes", "revision", "connectedAt", "updatedAt",
)
LOG = logging.getLogger(__name__)


class Fault(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.code = code


def now():
    return int(time.time())


def timestamp(epoch=None):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now() if epoch is None else epoch))


def require_text(value, maximum=8192):
    if not isinstance(value, str) or not value or len(value) > maximum:
        raise Fault("INVALID_REQUEST")
    return value


def tenant_id(value):
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9_-]{1,128}", value):
        raise Fault("INVALID_REQUEST")
    return value


def identifier(value):
    value = require_text(value, 36)
    try:
        if str(uuid.UUID(value)) != value:
            raise ValueError()
    except ValueError:
        raise Fault("INVALID_REQUEST") from None
    return value


def keys(tenant, kind, record_id):
    return {"pk": "TENANT#" + tenant, "sk": kind + "#" + record_id}


def public(item):
    result = {field: item[field] for field in PUBLIC_FIELDS}
    result["revision"] = int(result["revision"])
    return result


def digest(value):
    return hashlib.sha256(value.encode()).hexdigest()


def challenge(verifier):
    return base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).decode().rstrip("=")


def required_scopes(value):
    if not isinstance(value, str) or not set(SCOPES).issubset(value.split()):
        raise Fault("INSUFFICIENT_SCOPES")
    return sorted(set(value.split()))


def token_fields(data):
    token = data.get("access_token")
    expires = data.get("expires_in")
    if not isinstance(token, str) or not token or type(expires) is not int or expires <= 0:
        raise Fault("PROVIDER_UNAVAILABLE")
    return token, now() + expires


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def google_json(url, form=None, token=None, *, refresh=False):
    headers = {"Accept": "application/json"}
    if token is not None:
        headers["Authorization"] = "Bearer " + token
    body = None
    if form is not None:
        headers["Content-Type"] = "application/x-www-form-urlencoded"
        body = urlencode(form).encode()
    try:
        with build_opener(NoRedirect()).open(Request(url, data=body, headers=headers), timeout=10) as response:
            data = json.load(response)
            if not isinstance(data, dict):
                raise Fault("PROVIDER_UNAVAILABLE")
            return data
    except HTTPError as exc:
        try:
            error = json.loads(exc.read(65536))
            reason = error.get("error") if isinstance(error, dict) else None
        except (ValueError, OSError):
            reason = None
        if reason in ("invalid_client", "unauthorized_client", "redirect_uri_mismatch"):
            raise Fault("OAUTH_CONFIGURATION_ERROR") from None
        if reason == "invalid_grant":
            raise Fault("REAUTHORIZATION_REQUIRED" if refresh else "AUTHORIZATION_INVALID") from None
        if reason == "invalid_scope":
            raise Fault("OAUTH_CONFIGURATION_ERROR") from None
        if exc.code == 401 and token is not None:
            raise Fault("AUTHORIZATION_INVALID") from None
        raise Fault("PROVIDER_UNAVAILABLE") from None
    except (URLError, OSError, ValueError):
        raise Fault("PROVIDER_UNAVAILABLE") from None


class Service:
    def __init__(self, table=None, kms=None, secrets_manager=None, provider=google_json):
        self.table = table if table is not None else boto3.resource("dynamodb").Table(os.environ["TABLE_NAME"])
        self.kms = kms if kms is not None else boto3.client("kms")
        self.secrets_manager = secrets_manager if secrets_manager is not None else boto3.client("secretsmanager")
        self.provider = provider
        self.key_id = os.environ["TOKEN_KEY_ID"]
        self.redirect_uri = os.environ["REDIRECT_URI"]
        self.secret_id = os.environ["OAUTH_CLIENT_SECRET_ARN"]

    def client_config(self):
        try:
            data = json.loads(self.secrets_manager.get_secret_value(SecretId=self.secret_id)["SecretString"])
            client_id = require_text(data["client_id"])
            client_secret = require_text(data["client_secret"])
        except (KeyError, TypeError, ValueError, Fault):
            raise Fault("OAUTH_CONFIGURATION_ERROR") from None
        return {"client_id": client_id, "client_secret": client_secret}

    def encryption_context(self, tenant, record_id, purpose):
        return {"tenantId": tenant, "recordId": record_id, "purpose": purpose, "service": "youtube-connections"}

    def encrypt(self, value, tenant, record_id, purpose):
        data = value.encode()
        if len(data) > 4096:
            raise Fault("CREDENTIAL_TOO_LARGE")
        result = self.kms.encrypt(KeyId=self.key_id, Plaintext=data,
                                  EncryptionContext=self.encryption_context(tenant, record_id, purpose))
        return base64.b64encode(result["CiphertextBlob"]).decode()

    def decrypt(self, value, tenant, record_id, purpose):
        result = self.kms.decrypt(KeyId=self.key_id, CiphertextBlob=base64.b64decode(value),
                                  EncryptionContext=self.encryption_context(tenant, record_id, purpose))
        return result["Plaintext"].decode()

    def get(self, tenant, kind, record_id):
        return self.table.get_item(Key=keys(tenant, kind, record_id), ConsistentRead=True).get("Item")

    def connection(self, tenant, connection_id):
        result = self.get(tenant, "CONNECTION", connection_id)
        if result is None:
            raise Fault("CONNECTION_NOT_FOUND")
        return result

    def put(self, item, previous=None, *, deadline=False):
        """Single-item optimistic CAS; writeVersion fences all concurrent writes."""
        if previous is None:
            kwargs = {"ConditionExpression": "attribute_not_exists(pk)"}
            item = {**item, "writeVersion": 1}
        else:
            condition = "#v = :old"
            values = {":old": previous["writeVersion"]}
            names = {"#v": "writeVersion"}
            if deadline:
                condition += " AND #expiry > :now"
                names["#expiry"] = "expiresAt"
                values[":now"] = now()
            kwargs = {"ConditionExpression": condition, "ExpressionAttributeNames": names,
                      "ExpressionAttributeValues": values}
            item = {**item, "writeVersion": int(previous["writeVersion"]) + 1}
        try:
            self.table.put_item(Item=item, **kwargs)
        except ClientError as exc:
            if exc.response.get("Error", {}).get("Code") == "ConditionalCheckFailedException":
                raise Fault("CONFLICT") from None
            raise
        return item

    def begin(self, tenant, connection_id=None):
        existing = self.connection(tenant, identifier(connection_id)) if connection_id is not None else None
        connection_id = existing["id"] if existing else str(uuid.uuid4())
        attempt_id = str(uuid.uuid4())
        state = secrets.token_urlsafe(32)
        verifier = secrets.token_urlsafe(64)
        client = self.client_config()
        expires = now() + AUTH_TTL
        self.put({
            **keys(tenant, "AUTH", attempt_id), "id": attempt_id, "tenantId": tenant,
            "connectionId": connection_id, "expectedRevision": int(existing["revision"]) if existing else 0,
            "stateHash": digest(state), "verifier": self.encrypt(verifier, tenant, attempt_id, "pkce"),
            "expiresAt": expires, "consumed": False,
        })
        params = {"client_id": client["client_id"], "redirect_uri": self.redirect_uri,
                  "response_type": "code", "scope": " ".join(SCOPES), "state": state,
                  "access_type": "offline", "prompt": "consent", "code_challenge": challenge(verifier),
                  "code_challenge_method": "S256"}
        return {"authorizationUrl": AUTH_URL + "?" + urlencode(params), "attemptId": attempt_id,
                "connectionId": connection_id, "expiresAt": timestamp(expires)}

    def complete(self, tenant, attempt_id, state, code):
        attempt = self.get(tenant, "AUTH", attempt_id)
        if attempt is None or attempt["consumed"] or int(attempt["expiresAt"]) <= now():
            raise Fault("AUTHORIZATION_INVALID")
        if not hmac.compare_digest(attempt["stateHash"], digest(state)):
            raise Fault("AUTHORIZATION_INVALID")
        # Consume before sending the single-use code to Google. A failed exchange
        # requires a fresh authorization attempt; it never destroys old credentials.
        consumed = {**attempt, "consumed": True}
        consumed.pop("verifier")
        try:
            self.put(consumed, attempt, deadline=True)
        except Fault as exc:
            if exc.code == "CONFLICT":
                raise Fault("AUTHORIZATION_INVALID") from None
            raise
        cid = attempt["connectionId"]
        verifier = self.decrypt(attempt["verifier"], tenant, attempt_id, "pkce")
        data = self.provider(TOKEN_URL, form={
            **self.client_config(), "grant_type": "authorization_code", "code": code,
            "redirect_uri": self.redirect_uri, "code_verifier": verifier,
        })
        token, expires = token_fields(data)
        scopes = required_scopes(data.get("scope"))
        refresh = data.get("refresh_token")
        if not isinstance(refresh, str) or not refresh:
            # Do not replace a working connection with a grant that cannot refresh.
            raise Fault("REFRESH_TOKEN_MISSING")
        channel_data = self.provider(CHANNEL_URL + "?" + urlencode({
            "part": "id,snippet", "mine": "true", "maxResults": 50,
        }), token=token)
        channels = channel_data.get("items")
        if not isinstance(channels, list) or len(channels) != 1 or channel_data.get("nextPageToken"):
            raise Fault("CHANNEL_UNAVAILABLE")
        try:
            channel_id = require_text(channels[0]["id"], 128)
            channel_title = require_text(channels[0]["snippet"]["title"], 1024)
        except (KeyError, TypeError, Fault):
            raise Fault("CHANNEL_UNAVAILABLE") from None
        encrypted = {
            "accessToken": self.encrypt(token, tenant, cid, "access"),
            "refreshToken": self.encrypt(refresh, tenant, cid, "refresh"),
            "tokenExpiresAt": expires,
        }
        expected = int(attempt["expectedRevision"])
        for _ in range(4):
            existing = self.get(tenant, "CONNECTION", cid)
            if (int(existing["revision"]) if existing else 0) != expected:
                raise Fault("CONFLICT")
            if existing and existing["channelId"] != channel_id:
                raise Fault("CHANNEL_MISMATCH")
            item = {
                **keys(tenant, "CONNECTION", cid), "id": cid, "tenantId": tenant,
                "channelId": channel_id, "channelTitle": channel_title,
                "status": "connected", "grantedScopes": scopes, "revision": expected + 1,
                "connectedAt": existing["connectedAt"] if existing else timestamp(),
                "updatedAt": timestamp(), **encrypted,
            }
            try:
                return public(self.put(item, existing))
            except Fault as exc:
                if exc.code != "CONFLICT":
                    raise
        raise Fault("CONFLICT")

    def list_connections(self, tenant, cursor=None):
        kwargs = {
            "KeyConditionExpression": "#pk = :pk AND begins_with(#sk, :prefix)",
            "ExpressionAttributeNames": {"#pk": "pk", "#sk": "sk"},
            "ExpressionAttributeValues": {":pk": "TENANT#" + tenant, ":prefix": "CONNECTION#"},
            "Limit": 50, "ConsistentRead": True,
        }
        if cursor is not None:
            kwargs["ExclusiveStartKey"] = keys(tenant, "CONNECTION", identifier(cursor))
        result = self.table.query(**kwargs)
        next_key = result.get("LastEvaluatedKey")
        return {"connections": [public(item) for item in result.get("Items", [])],
                "cursor": next_key["sk"].split("#", 1)[1] if next_key else None}

    def disconnect(self, tenant, cid):
        for _ in range(4):
            current = self.connection(tenant, cid)
            if current["status"] == "disconnected":
                return public(current)
            updated = {**current, "status": "disconnected", "revision": int(current["revision"]) + 1,
                       "updatedAt": timestamp()}
            for field in ("accessToken", "refreshToken", "tokenExpiresAt", "refreshLease", "failureReason"):
                updated.pop(field, None)
            try:
                return public(self.put(updated, current))
            except Fault as exc:
                if exc.code != "CONFLICT":
                    raise
        raise Fault("CONFLICT")

    def access_token(self, tenant, cid, force=False):
        item = self.connection(tenant, cid)
        if item["status"] == "disconnected":
            raise Fault("CONNECTION_DISCONNECTED")
        if item["status"] != "connected":
            raise Fault("REAUTHORIZATION_REQUIRED")
        if not force and int(item.get("tokenExpiresAt", 0)) > now() + TOKEN_BUFFER:
            token = self.decrypt(item["accessToken"], tenant, cid, "access")
            return {"accessToken": token, "expiresAt": timestamp(int(item["tokenExpiresAt"])),
                    "channelId": item["channelId"], "revision": int(item["revision"])}
        if int(item.get("refreshLease", {}).get("expiresAt", 0)) > now():
            raise Fault("REFRESH_IN_PROGRESS")
        lease = self.put({**item, "refreshLease": {"id": str(uuid.uuid4()), "expiresAt": now() + LEASE_TTL}}, item)
        # Only the holder of this exact writeVersion may commit a refresh. A
        # reconnect, disconnect or replacement lease fences any late response.
        updated = dict(lease)
        updated.pop("refreshLease", None)
        try:
            if not item.get("refreshToken"):
                raise Fault("REAUTHORIZATION_REQUIRED")
            refresh = self.decrypt(item["refreshToken"], tenant, cid, "refresh")
            data = self.provider(TOKEN_URL, form={
                **self.client_config(), "grant_type": "refresh_token", "refresh_token": refresh,
            }, refresh=True)
            token, expires = token_fields(data)
            if "scope" in data:
                updated["grantedScopes"] = required_scopes(data["scope"])
            new_refresh = data.get("refresh_token")
            if isinstance(new_refresh, str) and new_refresh:
                updated["refreshToken"] = self.encrypt(new_refresh, tenant, cid, "refresh")
            updated["accessToken"] = self.encrypt(token, tenant, cid, "access")
            updated["tokenExpiresAt"] = expires
        except Fault as exc:
            # Only authorization failures change the public connection state.
            # Other failures leave the original credential material intact.
            restored = dict(lease)
            restored.pop("refreshLease", None)
            if exc.code in ("REAUTHORIZATION_REQUIRED", "INSUFFICIENT_SCOPES"):
                restored.update(status="reauthorization_required", revision=int(lease["revision"]) + 1,
                                updatedAt=timestamp(), failureReason=exc.code)
                for field in ("accessToken", "refreshToken", "tokenExpiresAt"):
                    restored.pop(field, None)
            self.put(restored, lease)
            raise
        # Unexpected AWS errors leave a bounded lease; the next caller retries
        # after expiry. Never return a token whose refresh failed to commit.
        committed = self.put(updated, lease)
        return {"accessToken": token, "expiresAt": timestamp(expires), "channelId": item["channelId"],
                "revision": int(committed["revision"])}

    def management(self, event):
        tenant = tenant_id(event.get("tenantId"))
        operation = event.get("operation")
        if operation == "beginAuthorization":
            return self.begin(tenant, event.get("connectionId"))
        if operation == "completeAuthorization":
            return self.complete(tenant, identifier(event.get("attemptId")),
                                 require_text(event.get("state")), require_text(event.get("code")))
        if operation == "getConnection":
            return public(self.connection(tenant, identifier(event.get("connectionId"))))
        if operation == "listConnections":
            return self.list_connections(tenant, event.get("cursor"))
        if operation == "disconnectConnection":
            return self.disconnect(tenant, identifier(event.get("connectionId")))
        raise Fault("INVALID_OPERATION")

    def credentials(self, event):
        if event.get("operation") != "getAccessToken":
            raise Fault("INVALID_OPERATION")
        force = event.get("forceRefresh", False)
        if type(force) is not bool:
            raise Fault("INVALID_REQUEST")
        return self.access_token(tenant_id(event.get("tenantId")), identifier(event.get("connectionId")), force)


def invoke(event, method):
    try:
        if not isinstance(event, dict):
            raise Fault("INVALID_REQUEST")
        return {"ok": True, "result": getattr(Service(), method)(event)}
    except Fault as exc:
        return {"ok": False, "error": {"code": exc.code}}
    except Exception as exc:  # Never include exception text or invocation payload in logs.
        LOG.error("Connection operation failed: %s", type(exc).__name__)
        return {"ok": False, "error": {"code": "SERVICE_UNAVAILABLE"}}


def management_handler(event, context):
    return invoke(event, "management")


def credentials_handler(event, context):
    return invoke(event, "credentials")


def event_detail(record):
    """Project only public connection lifecycle fields; ignore refresh-only changes."""
    if record.get("eventName") not in ("INSERT", "MODIFY"):
        return None
    stream = record["dynamodb"]
    image = stream.get("NewImage", {})
    if not image.get("sk", {}).get("S", "").startswith("CONNECTION#"):
        return None
    old_revision = stream.get("OldImage", {}).get("revision", {}).get("N")
    revision = image["revision"]["N"]
    if old_revision == revision:
        return None
    return {"tenantId": image["tenantId"]["S"], "connectionId": image["id"]["S"],
            "channelId": image["channelId"]["S"], "revision": int(revision), "status": image["status"]["S"]}


def events_handler(event, context):
    client = boto3.client("events")
    for record in event["Records"]:
        try:
            detail = event_detail(record)
            if detail is None:
                continue
            result = client.put_events(Entries=[{
                "EventBusName": os.environ["EVENT_BUS_NAME"], "Source": "glowing-telegram.youtube-connections",
                "DetailType": "YouTubeConnectionChanged", "Detail": json.dumps(detail),
            }])
            if result["FailedEntryCount"]:
                raise Fault("EVENT_DELIVERY_FAILED")
        except Exception as exc:
            LOG.error("Connection event delivery failed: %s", type(exc).__name__)
            # Stop at the first failed record; Lambda retries it and later records.
            return {"batchItemFailures": [{"itemIdentifier": record["dynamodb"]["SequenceNumber"]}]}
    return {"batchItemFailures": []}
