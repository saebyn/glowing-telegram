"""Unit tests for the internal connection service; no live AWS or Google calls."""
import base64
import copy
import importlib.util
import os
from pathlib import Path
import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlparse

from botocore.exceptions import ClientError

SPEC = importlib.util.spec_from_file_location(
    "youtube_connections_handler",
    Path(__file__).resolve().parents[1] / "lib" / "youtubeConnections" / "handler.py",
)
handler = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(handler)


class Table:
    def __init__(self):
        self.items = {}

    @staticmethod
    def key(item):
        return item["pk"], item["sk"]

    def get_item(self, Key, ConsistentRead):
        assert ConsistentRead
        return {"Item": copy.deepcopy(self.items.get(self.key(Key)))}

    def put_item(self, Item, ConditionExpression, **kwargs):
        old = self.items.get(self.key(Item))
        if ConditionExpression == "attribute_not_exists(pk)":
            valid = old is None
        else:
            values = kwargs["ExpressionAttributeValues"]
            valid = old is not None and old["writeVersion"] == values[":old"]
            if ":now" in values:
                valid = valid and old["expiresAt"] > values[":now"]
        if not valid:
            raise ClientError({"Error": {"Code": "ConditionalCheckFailedException"}}, "PutItem")
        self.items[self.key(Item)] = copy.deepcopy(Item)
        return {}

    def query(self, **kwargs):
        tenant = kwargs["ExpressionAttributeValues"][":pk"]
        return {"Items": [copy.deepcopy(i) for i in self.items.values()
                          if i["pk"] == tenant and i["sk"].startswith("CONNECTION#")]}


class Kms:
    """Test double: validates context binding; not a cryptographic implementation."""
    def __init__(self):
        self.values = {}

    def encrypt(self, KeyId, Plaintext, EncryptionContext):
        blob = str(len(self.values)).encode()
        self.values[blob] = (Plaintext, EncryptionContext)
        return {"CiphertextBlob": blob}

    def decrypt(self, KeyId, CiphertextBlob, EncryptionContext):
        value, context = self.values[CiphertextBlob]
        assert context == EncryptionContext
        return {"Plaintext": value}


class ClientSecret:
    def get_secret_value(self, SecretId):
        return {"SecretString": '{"client_id":"test-client","client_secret":"test-secret"}'}


class Provider:
    def __init__(self):
        self.channel_id = "UC-test-channel"
        self.scope = " ".join(handler.SCOPES)
        self.refresh_fault = None
        self.on_refresh = None
        self.refresh_count = 0
        self.refresh_token = "initial-refresh"

    def __call__(self, url, form=None, token=None, refresh=False):
        if url == handler.TOKEN_URL:
            if refresh:
                self.refresh_count += 1
                if self.on_refresh:
                    self.on_refresh()
                if self.refresh_fault:
                    raise handler.Fault(self.refresh_fault)
                return {"access_token": "refreshed", "expires_in": 3600}
            assert form["code_verifier"]
            return {"access_token": "initial-access", "refresh_token": self.refresh_token,
                    "expires_in": 3600, "scope": self.scope}
        assert url.startswith(handler.CHANNEL_URL + "?")
        assert token
        return {"items": [{"id": self.channel_id, "snippet": {"title": "Test Channel"}}]}


class ConnectionsTest(unittest.TestCase):
    def setUp(self):
        env = patch.dict(os.environ, {
            "TOKEN_KEY_ID": "key", "REDIRECT_URI": "https://host.example/callback",
            "OAUTH_CLIENT_SECRET_ARN": "secret",
        })
        env.start()
        self.addCleanup(env.stop)
        self.table = Table()
        self.provider = Provider()
        self.service = handler.Service(self.table, Kms(), ClientSecret(), self.provider)
        self.tenant = "tenant-a"

    def fault(self, code, action):
        with self.assertRaises(handler.Fault) as caught:
            action()
        self.assertEqual(caught.exception.code, code)

    def begin(self, cid=None):
        result = self.service.begin(self.tenant, cid)
        query = parse_qs(urlparse(result["authorizationUrl"]).query)
        self.assertEqual(query["access_type"], ["offline"])
        self.assertEqual(query["code_challenge_method"], ["S256"])
        self.assertEqual(query["redirect_uri"], ["https://host.example/callback"])
        return result, query["state"][0], query["code_challenge"][0]

    def finish(self, attempt, state):
        return self.service.complete(self.tenant, attempt["attemptId"], state, "test-code")

    def connect(self):
        attempt, state, _ = self.begin()
        return self.finish(attempt, state)

    def record(self, cid):
        return self.service.connection(self.tenant, cid)

    def expire_access(self, cid):
        record = self.record(cid)
        self.service.put({**record, "tokenExpiresAt": handler.now() - 1}, record)

    def test_new_connection_and_pkce(self):
        attempt, state, challenge = self.begin()
        raw = self.service.get(self.tenant, "AUTH", attempt["attemptId"])
        self.assertNotEqual(raw["stateHash"], state)
        verifier = self.service.decrypt(raw["verifier"], self.tenant, attempt["attemptId"], "pkce")
        self.assertEqual(handler.challenge(verifier), challenge)
        connection = self.finish(attempt, state)
        self.assertEqual(connection["channelId"], self.provider.channel_id)
        self.assertEqual(connection["status"], "connected")
        self.assertEqual(connection["revision"], 1)
        self.assertNotIn("accessToken", connection)
        self.assertNotIn("refreshToken", connection)
        self.assertNotEqual(self.record(connection["id"])["refreshToken"], "initial-refresh")
        self.assertEqual(self.service.access_token(self.tenant, connection["id"])["accessToken"],
                         "initial-access")
        self.assertEqual(self.provider.refresh_count, 0)
        self.fault("AUTHORIZATION_INVALID", lambda: self.finish(attempt, state))

    def test_wrong_state_expired_attempt_and_tenant(self):
        attempt, state, _ = self.begin()
        self.fault("AUTHORIZATION_INVALID", lambda: self.finish(attempt, "wrong"))
        self.fault("AUTHORIZATION_INVALID", lambda: self.service.complete(
            "tenant-b", attempt["attemptId"], state, "test-code"))
        raw = self.service.get(self.tenant, "AUTH", attempt["attemptId"])
        self.service.put({**raw, "expiresAt": handler.now() - 1}, raw)
        self.fault("AUTHORIZATION_INVALID", lambda: self.finish(attempt, state))

    def test_cross_tenant_operations(self):
        cid = self.connect()["id"]
        for op in ("getConnection", "disconnectConnection", "beginAuthorization"):
            self.fault("CONNECTION_NOT_FOUND", lambda: self.service.management({
                "operation": op, "tenantId": "tenant-b", "connectionId": cid,
            }))
        self.fault("CONNECTION_NOT_FOUND", lambda: self.service.access_token("tenant-b", cid))
        self.assertEqual(self.service.list_connections("tenant-b")["connections"], [])
        self.assertEqual(len(self.service.list_connections(self.tenant)["connections"]), 1)
        self.fault("INVALID_OPERATION", lambda: self.service.management({
            "operation": "getAccessToken", "tenantId": self.tenant, "connectionId": cid,
        }))
        self.fault("INVALID_OPERATION", lambda: self.service.credentials({
            "operation": "disconnectConnection", "tenantId": self.tenant, "connectionId": cid,
        }))

    def test_abandoned_and_mismatched_reconnect_preserve_connection(self):
        cid = self.connect()["id"]
        before = self.record(cid)
        attempt, state, _ = self.begin(cid)
        self.assertEqual(before, self.record(cid))
        self.provider.channel_id = "different"
        self.fault("CHANNEL_MISMATCH", lambda: self.finish(attempt, state))
        self.assertEqual(before, self.record(cid))

    def test_missing_scope_or_refresh_token_does_not_replace(self):
        cid = self.connect()["id"]
        before = self.record(cid)
        attempt, state, _ = self.begin(cid)
        self.provider.scope = handler.SCOPES[0]
        self.fault("INSUFFICIENT_SCOPES", lambda: self.finish(attempt, state))
        self.assertEqual(before, self.record(cid))
        attempt, state, _ = self.begin(cid)
        self.provider.scope = " ".join(handler.SCOPES)
        self.provider.refresh_token = None
        self.fault("REFRESH_TOKEN_MISSING", lambda: self.finish(attempt, state))
        self.assertEqual(before, self.record(cid))

    def test_expired_token_refreshes_and_is_cached(self):
        cid = self.connect()["id"]
        old_refresh = self.record(cid)["refreshToken"]
        self.expire_access(cid)
        self.assertEqual(self.service.access_token(self.tenant, cid)["accessToken"], "refreshed")
        self.assertEqual(self.service.access_token(self.tenant, cid)["accessToken"], "refreshed")
        self.assertEqual(self.provider.refresh_count, 1)
        self.assertEqual(self.record(cid)["refreshToken"], old_refresh)
        self.assertNotIn("refreshLease", self.record(cid))
        self.assertEqual(self.record(cid)["revision"], 1)

    def test_invalid_grant_reauthorization_recovers_same_connection(self):
        cid = self.connect()["id"]
        self.expire_access(cid)
        self.provider.refresh_fault = "REAUTHORIZATION_REQUIRED"
        self.fault("REAUTHORIZATION_REQUIRED", lambda: self.service.access_token(self.tenant, cid))
        self.assertEqual(self.record(cid)["status"], "reauthorization_required")
        self.assertNotIn("refreshToken", self.record(cid))
        attempt, state, _ = self.begin(cid)
        restored = self.finish(attempt, state)
        self.assertEqual(restored["id"], cid)
        self.assertEqual(restored["revision"], 3)
        self.assertEqual(restored["status"], "connected")

    def test_transient_failure_preserves_grant(self):
        cid = self.connect()["id"]
        self.expire_access(cid)
        before = self.record(cid)
        self.provider.refresh_fault = "PROVIDER_UNAVAILABLE"
        self.fault("PROVIDER_UNAVAILABLE", lambda: self.service.access_token(self.tenant, cid))
        after = self.record(cid)
        self.assertEqual(after["status"], "connected")
        self.assertEqual(after["refreshToken"], before["refreshToken"])
        self.assertNotIn("refreshLease", after)

    def test_refresh_lease_and_disconnect_fence_late_result(self):
        cid = self.connect()["id"]
        self.expire_access(cid)

        def concurrent():
            self.fault("REFRESH_IN_PROGRESS", lambda: self.service.access_token(self.tenant, cid))
            self.service.disconnect(self.tenant, cid)

        self.provider.on_refresh = concurrent
        self.fault("CONFLICT", lambda: self.service.access_token(self.tenant, cid))
        self.assertEqual(self.record(cid)["status"], "disconnected")
        self.assertNotIn("refreshToken", self.record(cid))
        self.fault("CONNECTION_DISCONNECTED", lambda: self.service.access_token(self.tenant, cid))

    def test_reconnect_fences_late_refresh_and_other_attempts(self):
        cid = self.connect()["id"]
        first, first_state, _ = self.begin(cid)
        second, second_state, _ = self.begin(cid)
        self.expire_access(cid)
        self.provider.on_refresh = lambda: self.finish(first, first_state)
        self.fault("CONFLICT", lambda: self.service.access_token(self.tenant, cid))
        self.assertEqual(self.record(cid)["revision"], 2)
        self.assertEqual(self.service.access_token(self.tenant, cid)["accessToken"], "initial-access")
        self.fault("CONFLICT", lambda: self.finish(second, second_state))

    def test_event_projection_excludes_sensitive_fields(self):
        image = {"sk": {"S": "CONNECTION#x"}, "tenantId": {"S": self.tenant},
                 "id": {"S": "x"}, "channelId": {"S": "channel"}, "revision": {"N": "2"},
                 "status": {"S": "connected"}, "accessToken": {"S": "ciphertext"},
                 "refreshToken": {"S": "ciphertext"}}
        record = {"eventName": "MODIFY", "dynamodb": {
            "NewImage": image, "OldImage": {"revision": {"N": "1"}}}}
        self.assertEqual(handler.event_detail(record), {
            "tenantId": self.tenant, "connectionId": "x", "channelId": "channel",
            "revision": 2, "status": "connected",
        })
        record["dynamodb"]["OldImage"]["revision"]["N"] = "2"
        self.assertIsNone(handler.event_detail(record))
        image["sk"]["S"] = "AUTH#x"
        self.assertIsNone(handler.event_detail(record))


if __name__ == "__main__":
    unittest.main()
