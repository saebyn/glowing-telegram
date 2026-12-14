import json
import os
from datetime import datetime, timezone

import boto3
from botocore.exceptions import BotoCoreError, ClientError


class ConnectionFailure(Exception):
    def __init__(self, code):
        self.code = code


def manage(client, owner, operation, **params):
    response = client.invoke(
        FunctionName=os.environ["YOUTUBE_MANAGEMENT_FUNCTION"],
        InvocationType="RequestResponse",
        Payload=json.dumps({"operation": operation, "ownerId": owner, **params}).encode(),
    )
    if response.get("FunctionError"):
        raise ConnectionFailure("SERVICE_UNAVAILABLE")
    body = json.load(response["Payload"])
    if body.get("ok") is not True:
        raise ConnectionFailure(body.get("error", {}).get("code"))
    return body["result"]


def upload_target(client, owner):
    # GT supports one channel per user. Never guess which of several to use.
    page = manage(client, owner, "listConnections")
    rows = page["connections"]
    if page.get("cursor") or len(rows) > 1:
        raise ConnectionFailure("MULTIPLE_CONNECTIONS")
    if not rows or rows[0]["status"] != "connected":
        raise ConnectionFailure("REAUTHORIZATION_REQUIRED")
    connection = rows[0]
    if connection["ownerId"] != owner:
        raise ConnectionFailure("CONNECTION_NOT_FOUND")
    result = manage(client, owner, "checkConnection", connectionId=connection["id"])
    if result["channelId"] != connection["channelId"] or result["revision"] != connection["revision"]:
        raise ConnectionFailure("CONFLICT")
    return connection["id"], connection["channelId"]


def admission(episode, owner, connection, channel, now):
    # Pin the target in the same write that makes the job visible to the queue.
    # A resumable session is valid only for the connection that created it.
    return {"Update": {
        "TableName": os.environ["EPISODES_TABLE_NAME"],
        "Key": {"id": {"S": episode}},
        "ConditionExpression": (
            "attribute_exists(id) AND (attribute_not_exists(user_id) OR user_id = :owner) "
            "AND (attribute_not_exists(upload_status) OR "
            "(upload_status <> :ready AND upload_status <> :throttled)) "
            "AND (attribute_not_exists(youtube_upload_url) OR "
            "(youtube_connection_id = :connection AND youtube_channel_id = :channel))"
        ),
        "UpdateExpression": (
            "SET user_id = :owner, youtube_connection_id = :connection, "
            "youtube_channel_id = :channel, upload_status = :ready, "
            "updated_at = :now, upload_queue_timestamp = :now REMOVE error_message"
        ),
        "ExpressionAttributeValues": {
            ":owner": {"S": owner}, ":connection": {"S": connection},
            ":channel": {"S": channel}, ":now": {"S": now},
            ":ready": {"S": os.environ["UPLOAD_READY_TO_UPLOAD"]},
            ":throttled": {"S": "THROTTLED"},
        },
    }}


def error(status, message):
    return {"statusCode": status, "body": json.dumps({"error": message})}


def handler(event, context):
    try:
        owner = event["requestContext"]["authorizer"]["jwt"]["claims"]["sub"]
        if not isinstance(owner, str) or not owner:
            return error(401, "Unauthorized")
    except (KeyError, TypeError):
        return error(401, "Unauthorized")

    try:
        ids = json.loads(event["body"])["episode_ids"]
    except (KeyError, TypeError, json.JSONDecodeError):
        return error(400, "Invalid request")
    if (not isinstance(ids, list) or not 1 <= len(ids) <= 100
            or not all(isinstance(i, str) and i for i in ids) or len(set(ids)) != len(ids)):
        return error(400, "Supply 1 to 100 distinct episode IDs")

    try:
        connection, channel = upload_target(boto3.client("lambda"), owner)
    except ConnectionFailure as failure:
        if failure.code in {"CONNECTION_DISCONNECTED", "CONNECTION_NOT_FOUND",
                            "REAUTHORIZATION_REQUIRED", "INSUFFICIENT_SCOPES"}:
            return error(403, "Reconnect YouTube in your profile before uploading")
        if failure.code in {"CONFLICT", "MULTIPLE_CONNECTIONS"}:
            return error(409, "Check your YouTube connection before uploading")
        return error(503, "Could not verify YouTube access. Try again later.")
    except (KeyError, TypeError, ValueError, BotoCoreError, ClientError):
        return error(503, "YouTube connection service unavailable")

    db = boto3.client("dynamodb")
    now = datetime.now(timezone.utc).isoformat()
    try:
        db.transact_write_items(TransactItems=[
            admission(i, owner, connection, channel, now) for i in ids
        ])
    except db.exceptions.TransactionCanceledException:
        return error(409, "Unable to queue these episodes. Check their owner and upload status.")

    events = boto3.client("events")
    for offset in range(0, len(ids), 10):
        events.put_events(Entries=[{
            "Source": "glowing-telegram.youtube-uploader",
            "DetailType": "EpisodeUploadStatus",
            "Detail": json.dumps({"status": "PENDING", "episodeId": i, "userId": owner}),
            "EventBusName": os.environ["EVENT_BUS_NAME"],
        } for i in ids[offset:offset + 10]])

    sfn = boto3.client("stepfunctions")
    arn = os.environ["STEPFUNCTION_ARN"]
    if not sfn.list_executions(stateMachineArn=arn, statusFilter="RUNNING")["executions"]:
        sfn.start_execution(stateMachineArn=arn, input="{}")
    return {
        "statusCode": 200,
        "body": json.dumps({"message": "Queued for upload", "queued_count": len(ids)}),
    }
