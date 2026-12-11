const { randomUUID } = require('node:crypto');
const { BatchClient, DescribeJobsCommand, SubmitJobCommand, TerminateJobCommand } = require('@aws-sdk/client-batch');
const { EventBridgeClient, PutEventsCommand } = require('@aws-sdk/client-eventbridge');
const { GetObjectCommand, PutObjectCommand, S3Client } = require('@aws-sdk/client-s3');
const { SendMessageCommand, SQSClient } = require('@aws-sdk/client-sqs');
const { startRender, reportStatus } = require('./handlers.cjs');

const batch = new BatchClient({ maxAttempts: 1 });
const events = new EventBridgeClient({});
const s3 = new S3Client({});
const sqs = new SQSClient({});
const {
  STAGING_BUCKET, OUTPUT_PREFIX, JOB_QUEUE, JOB_DEFINITION, EVENT_BUS, EVENT_SOURCE, FAILURE_QUEUE,
} = process.env;

async function publish(type, detail) {
  const result = await events.send(new PutEventsCommand({
    Entries: [{ EventBusName: EVENT_BUS, Source: EVENT_SOURCE, DetailType: type, Detail: JSON.stringify(detail) }],
  }));
  if (result.FailedEntryCount) throw new Error(result.Entries?.[0]?.ErrorMessage || 'Could not publish render event');
}

exports.start = (request) => startRender(request, {
  outputPrefix: OUTPUT_PREFIX,
  newAttemptId: randomUUID,
  publish,
  recordPublishFailure: (type, detail) => sqs.send(new SendMessageCommand({
    QueueUrl: FAILURE_QUEUE, MessageBody: JSON.stringify({ source: EVENT_SOURCE, 'detail-type': type, detail }),
  })),
  stage: (Key, manifest) => s3.send(new PutObjectCommand({
    Bucket: STAGING_BUCKET, Key, Body: JSON.stringify(manifest), ContentType: 'application/json',
  })),
  submit: async (parameters) => {
    const response = await batch.send(new SubmitJobCommand({
      jobName: `render-${parameters.attempt_id}`, jobQueue: JOB_QUEUE, jobDefinition: JOB_DEFINITION, parameters,
    }));
    return response.jobId;
  },
  cancel: async (jobId) => {
    const response = await batch.send(new DescribeJobsCommand({ jobs: [jobId] }));
    const job = response.jobs?.[0];
    if (!job || job.jobQueue !== JOB_QUEUE || job.jobDefinition !== JOB_DEFINITION) {
      throw new Error('Job does not belong to this render pipeline');
    }
    if (job.status === 'SUCCEEDED' || job.status === 'FAILED') return;
    await batch.send(new TerminateJobCommand({ jobId, reason: 'Render request could not be recorded' }));
  },
});

exports.report = (request) => reportStatus(request, {
  outputPrefix: OUTPUT_PREFIX,
  publish,
  readResult: async (Key) => {
    const object = await s3.send(new GetObjectCommand({ Bucket: STAGING_BUCKET, Key }));
    return JSON.parse(await object.Body.transformToString());
  },
});
