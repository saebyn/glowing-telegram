"""Separate starter and terminal reporter Lambda functions for YouTubeUploadPipeline."""
import json
import os
import re
import uuid

import boto3
from botocore.config import Config
from botocore.exceptions import ClientError


FAILURES = {
    "REAUTHORIZATION_REQUIRED", "CHANNEL_MISMATCH", "CREDENTIALS_UNAVAILABLE",
    "MEDIA_UNAVAILABLE", "UPLOAD_REJECTED", "OUTCOME_UNKNOWN",
}


def identifier(value):
    return isinstance(value, str) and re.fullmatch(r"[a-zA-Z0-9_-]{1,128}", value)


def canonical_uuid(value):
    return isinstance(value, str) and re.fullmatch(
        r"[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}", value
    )


def valid_text(value):
    return isinstance(value, str) and not any(c in value for c in "<>\x00")


def valid_metadata(data):
    if not isinstance(data, dict) or data.keys() - {
        "title", "description", "categoryId", "tags", "privacyStatus", "notifySubscribers"
    }:
        return False
    title = data.get("title", "")
    description = data.get("description", "")
    tags = data.get("tags", [])
    category = data.get("categoryId", "")
    return (
        valid_text(title) and title.strip() and len(title) <= 100
        and valid_text(description) and len(description.encode()) <= 5000
        and isinstance(category, str) and re.fullmatch(r"[1-9][0-9]{0,8}", category)
        and data.get("privacyStatus") in ("private", "unlisted", "public")
        and isinstance(data.get("notifySubscribers", False), bool)
        and isinstance(tags, list) and all(valid_text(t) and t.strip() for t in tags)
        and sum(len(t) + 2 * (" " in t) for t in tags) + max(len(tags) - 1, 0) <= 500
    )


def valid_request(event):
    if not isinstance(event, dict) or set(event) != {
        "uploadId", "ownerId", "connectionId", "channelId", "inputKey", "metadata"
    }:
        return False
    key = event["inputKey"]
    return (
        canonical_uuid(event["uploadId"]) and canonical_uuid(event["connectionId"])
        and identifier(event["ownerId"]) and identifier(event["channelId"])
        and isinstance(key, str) and len(key) <= 1024
        and key.startswith(os.environ["INPUT_PREFIX"])
        and re.fullmatch(r"(?:[a-zA-Z0-9_-][a-zA-Z0-9_.-]*/)+[a-zA-Z0-9_-][a-zA-Z0-9_.-]*\.mp4", key)
        and valid_metadata(event["metadata"])
    )


def publish(kind, detail):
    entry = {
        "Source": os.environ["EVENT_SOURCE"], "EventBusName": os.environ["EVENT_BUS"],
        "DetailType": kind, "Detail": json.dumps(detail),
    }
    if boto3.client("events").put_events(Entries=[entry])["FailedEntryCount"]:
        raise RuntimeError("Upload event delivery failed")


def start(event):
    if not valid_request(event):
        return {"rejected": "INVALID_REQUEST"}
    upload_id = event["uploadId"]
    # Reserve the host's ID before submitting. Never overwrite an in-flight manifest.
    try:
        boto3.client("s3").put_object(
            Bucket=os.environ["STAGING_BUCKET"], Key=f"inputs/{upload_id}.json",
            Body=json.dumps({"version": 1, **event}).encode(), ContentType="application/json",
            IfNoneMatch="*",
        )
    except ClientError as error:
        if error.response["Error"]["Code"] == "PreconditionFailed":
            return {"unconfirmed": "UPLOAD_ID_ALREADY_USED"}
        raise

    # SubmitJob has no idempotency token. A lost response requires reconciliation.
    batch = boto3.client("batch", config=Config(retries={"total_max_attempts": 1}))
    job_id = batch.submit_job(
        jobName=f"youtube-{upload_id}", jobQueue=os.environ["JOB_QUEUE"],
        jobDefinition=os.environ["JOB_DEFINITION"], parameters={"upload_id": upload_id},
    )["jobId"]
    detail = {"version": 1, "uploadId": upload_id, "batchJobId": job_id}
    try:
        publish("YouTubeUploadSubmitted", detail)
    except Exception:
        # An accepted upload must still return its Batch ID if delivery fails.
        try:
            boto3.client("sqs").send_message(
                QueueUrl=os.environ["FAILURE_QUEUE"],
                MessageBody=json.dumps({"source": os.environ["EVENT_SOURCE"],
                                        "detail-type": "YouTubeUploadSubmitted", "detail": detail}),
            )
        except Exception:
            print(f"Could not queue submission event for Batch job {job_id}")
    return {"batchJobId": job_id}


def report(event):
    job = event["detail"]
    if (event.get("source") != "aws.batch"
            or job.get("jobDefinition") != os.environ["JOB_DEFINITION"]
            or job.get("jobQueue") != os.environ["JOB_QUEUE"]
            or job.get("status") not in ("SUCCEEDED", "FAILED")):
        return
    upload_id, job_id = job["parameters"]["upload_id"], job["jobId"]
    if not canonical_uuid(upload_id) or not identifier(job_id):
        raise ValueError("Invalid upload correlation")
    detail = {"version": 1, "uploadId": upload_id, "batchJobId": job_id}
    # A worker can exit after saving the confirmed video. Prefer that evidence
    # to Batch status. Never publish raw Batch reasons or provider responses.
    try:
        obj = boto3.client("s3").get_object(
            Bucket=os.environ["STAGING_BUCKET"], Key=f"results/{upload_id}/{job_id}.json",
        )
        result = json.load(obj["Body"])
    except ClientError as error:
        if error.response["Error"]["Code"] != "NoSuchKey":
            raise
        result = {"version": 1, "failureCode": "OUTCOME_UNKNOWN"}
    if result.get("version") != 1:
        raise ValueError("Invalid upload result version")
    if identifier(result.get("videoId")) and "failureCode" not in result:
        publish("YouTubeUploadCompleted", {**detail, "videoId": result["videoId"]})
    elif result.get("failureCode") in FAILURES and "videoId" not in result:
        publish("YouTubeUploadFailed", {**detail, "failureCode": result["failureCode"]})
    else:
        raise ValueError("Invalid upload result")


def handler(event, context):
    if os.environ["SERVICE_ROLE"] == "start":
        return start(event)
    if os.environ["SERVICE_ROLE"] == "report":
        return report(event)
    raise RuntimeError("Invalid upload service role")
