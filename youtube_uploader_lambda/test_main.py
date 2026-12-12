"""Run with boto3 installed. All AWS calls are mocked."""
import io
import json
import os
import unittest
from unittest.mock import Mock, patch

import main


def response(result=None, code=None):
    body = {"ok": True, "result": result} if not code else {"ok": False, "error": {"code": code}}
    return {"Payload": io.BytesIO(json.dumps(body).encode())}


class QueueTests(unittest.TestCase):
    def setUp(self):
        clients = {service: Mock() for service in ("lambda", "dynamodb", "events", "stepfunctions")}
        self.invoke = clients["lambda"].invoke
        self.writes = clients["dynamodb"].transact_write_items
        self.clients = clients
        clients["stepfunctions"].list_executions.return_value = {"executions": []}
        self.connection = {
            "ownerId": "alice", "id": "conn", "channelId": "channel", "revision": 3,
            "status": "connected",
        }
        self.event = {
            "requestContext": {"authorizer": {"jwt": {"claims": {"sub": "alice"}}}},
            "body": json.dumps({"episode_ids": ["episode"], "ownerId": "other", "connectionId": "wrong"}),
        }
        self.enterContext(patch.dict(os.environ, {
            "YOUTUBE_MANAGEMENT_FUNCTION": "management", "EPISODES_TABLE_NAME": "episodes",
            "UPLOAD_READY_TO_UPLOAD": "ready_to_upload", "EVENT_BUS_NAME": "bus", "STEPFUNCTION_ARN": "sfn",
        }))
        self.enterContext(patch.object(main.boto3, "client", side_effect=clients.__getitem__))

    def test_pins_verified_target_and_uses_only_management(self):
        self.invoke.side_effect = [
            response({"connections": [self.connection]}),
            response({"channelId": "channel", "revision": 3}),
        ]
        self.assertEqual(main.handler(self.event, None)["statusCode"], 200)
        self.assertEqual([json.loads(call.kwargs["Payload"]) for call in self.invoke.call_args_list], [
            {"operation": "listConnections", "ownerId": "alice"},
            {"operation": "checkConnection", "ownerId": "alice", "connectionId": "conn"},
        ])
        update = self.writes.call_args.kwargs["TransactItems"][0]["Update"]
        values = update["ExpressionAttributeValues"]
        self.assertEqual(values[":owner"], {"S": "alice"})
        self.assertEqual(values[":connection"], {"S": "conn"})
        self.assertEqual(values[":channel"], {"S": "channel"})
        self.assertIn("attribute_exists(id)", update["ConditionExpression"])
        self.assertIn("youtube_connection_id = :connection", update["ConditionExpression"])
        self.assertIn("user_id = :owner", update["ConditionExpression"])

    def test_refuses_unknown_ambiguous_or_invalid_grants_before_writing(self):
        page = {"connections": [self.connection]}
        for responses, status in [
            ([response({"connections": []})], 403),
            ([response({**page, "cursor": "more"})], 409),
            ([response(page), response(code="REAUTHORIZATION_REQUIRED")], 403),
            ([response(page), response(code="PROVIDER_UNAVAILABLE")], 503),
            ([response(page), response({"channelId": "wrong", "revision": 3})], 409),
            ([response(page), response({"channelId": "channel", "revision": 4})], 409),
            ([{"FunctionError": "Unhandled"}], 503),
        ]:
            self.invoke.side_effect = responses
            self.assertEqual(main.handler(self.event, None)["statusCode"], status)
        self.writes.assert_not_called()
        self.clients["stepfunctions"].start_execution.assert_not_called()
