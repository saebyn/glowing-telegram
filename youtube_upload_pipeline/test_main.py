import io
import json
import os
import unittest
from unittest.mock import Mock, patch

from botocore.exceptions import ClientError

import main

UPLOAD = "9382c7f4-28e5-406f-a669-b434e74fe4be"
META = {"title": "Demo", "categoryId": "20", "privacyStatus": "private"}
REQUEST = {
    "uploadId": UPLOAD, "ownerId": "owner", "channelId": "expected-channel",
    "connectionId": "678d4829-9b2a-4af2-b760-f91b1f048fb0",
    "inputKey": "renders/episode.mp4", "metadata": META,
}
JOB = {
    "jobQueue": "queue", "jobDefinition": "definition", "jobId": "batch-1",
    "parameters": {"upload_id": UPLOAD}, "status": "SUCCEEDED",
}
CORRELATION = {"version": 1, "uploadId": UPLOAD, "batchJobId": "batch-1"}


def s3_error(code):
    return ClientError({"Error": {"Code": code}}, "S3")


class PipelineTests(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(os.environ, {
            "SERVICE_ROLE": "start", "JOB_QUEUE": "queue", "JOB_DEFINITION": "definition",
            "EVENT_BUS": "bus", "EVENT_SOURCE": "pipeline", "FAILURE_QUEUE": "dlq",
            "INPUT_PREFIX": "renders/", "STAGING_BUCKET": "private",
        }))
        self.aws = {name: Mock() for name in ["s3", "batch", "events", "sqs"]}
        self.client = self.enterContext(patch.object(
            main.boto3, "client", side_effect=lambda name, **kw: self.aws[name],
        ))
        self.stage = self.aws["s3"].put_object
        self.submit = self.aws["batch"].submit_job
        self.submit.return_value = {"jobId": "batch-1"}
        self.publish = self.aws["events"].put_events
        self.publish.return_value = {"FailedEntryCount": 0}

    def check_event(self, kind, **fields):
        entry, = self.publish.call_args.kwargs["Entries"]
        self.assertEqual((entry["EventBusName"], entry["Source"]), ("bus", "pipeline"))
        self.assertEqual(entry["DetailType"], "YouTubeUpload" + kind)
        self.assertEqual(json.loads(entry["Detail"]), {**CORRELATION, **fields})

    def test_only_correlation_leaves_staging(self):
        for privacy in ("private", "unlisted", "public"):
            metadata = dict(META, privacyStatus=privacy, tags=["two words"], notifySubscribers=True)
            request = dict(REQUEST, metadata=metadata)
            self.assertEqual(main.handler(request, None), {"batchJobId": "batch-1"})
            write = self.stage.call_args.kwargs
            self.assertEqual(write["Key"], f"inputs/{UPLOAD}.json")
            self.assertEqual(write["IfNoneMatch"], "*")
            self.assertEqual(json.loads(write["Body"]), {"version": 1, **request})
            self.assertEqual(self.submit.call_args.kwargs, {
                "jobName": f"youtube-{UPLOAD}", "parameters": {"upload_id": UPLOAD},
                "jobQueue": "queue", "jobDefinition": "definition",
            })
            self.check_event("Submitted")

    def test_invalid_requests_have_no_side_effects(self):
        changes = [
            {"inputKey": key} for key in ["other/a.mp4", "renders/../a.mp4", "renders/test.m3u8",
                                        "renders/a.mp4?key=x", "s3://renders/a.mp4"]
        ] + [
            {"ownerId": ""}, {"channelId": None}, {"connectionId": "bad"}, {"uploadId": "../"},
            {"accessToken": "unsafe"}, {"inputBucket": "other"},
            {"metadata": {"title": "Missing privacy", "categoryId": "20"}},
        ] + [{"metadata": {**META, **fields}} for fields in [
            {"privacyStatus": "PUBLIC"}, {"title": " "}, {"description": "é" * 2501},
            {"tags": ["x" * 501]}, {"notifySubscribers": "false"}, {"categoryId": "0"},
            {"unexpected": "field"},
        ]]
        for change in changes:
            with self.subTest(change=change):
                self.assertEqual(main.handler({**REQUEST, **change}, None), {"rejected": "INVALID_REQUEST"})
        self.client.assert_not_called()

    def test_ambiguous_submission_cannot_be_replayed(self):
        self.submit.side_effect = TimeoutError()
        with self.assertRaises(TimeoutError):
            main.handler(REQUEST, None)
        self.stage.side_effect = s3_error("PreconditionFailed")
        self.assertIn("unconfirmed", main.handler(REQUEST, None))
        self.submit.assert_called_once()
        self.publish.assert_not_called()

    def test_preserve_batch_id_if_submission_event_fails(self):
        self.publish.return_value = {"FailedEntryCount": 1}
        self.assertEqual(main.handler(REQUEST, None), {"batchJobId": "batch-1"})
        queued = self.aws["sqs"].send_message.call_args.kwargs
        self.assertEqual(queued["QueueUrl"], "dlq")
        self.assertEqual(json.loads(queued["MessageBody"])["detail"], CORRELATION)

    def report(self, result, **overrides):
        os.environ["SERVICE_ROLE"] = "report"
        self.aws["s3"].get_object.return_value = {"Body": io.BytesIO(json.dumps(result).encode())}
        main.handler({"source": "aws.batch", "detail": {**JOB, **overrides}}, None)

    def test_confirmed_video_even_if_container_failed_after_recording(self):
        self.report({"version": 1, "videoId": "real-id"}, status="FAILED")
        self.aws["s3"].get_object.assert_called_once_with(
            Bucket="private", Key=f"results/{UPLOAD}/batch-1.json",
        )
        self.check_event("Completed", videoId="real-id")

    def test_batch_success_is_insufficient_and_errors_are_sanitized(self):
        self.report({"version": 1, "failureCode": "REAUTHORIZATION_REQUIRED"})
        self.check_event("Failed", failureCode="REAUTHORIZATION_REQUIRED")
        self.aws["s3"].get_object.side_effect = s3_error("NoSuchKey")
        self.report(None, status="FAILED", statusReason="sensitive")
        self.check_event("Failed", failureCode="OUTCOME_UNKNOWN")

    def test_reject_malformed_result_and_foreign_jobs(self):
        self.report(None, jobDefinition="different")
        self.report(None, jobQueue="different")
        self.report(None, status="RUNNING")
        self.client.assert_not_called()
        for result in [{"version": 1}, {"version": 2, "videoId": "id"},
                       {"version": 1, "videoId": ""}, {"version": 1, "failureCode": "secret"}]:
            with self.assertRaises(ValueError):
                self.report(result)
        self.publish.assert_not_called()
        self.publish.return_value = {"FailedEntryCount": 1}
        with self.assertRaises(RuntimeError):
            self.report({"version": 1, "videoId": "id"})
