# Render pipeline

`NewPipeline` keeps the existing `startRender` Lambda request and published ARN.
It reads the stored cut list, hands it to the shared `RenderPipeline`, and
records the Batch job ID before releasing its Postgres locks. It subscribes to
the shared construct's EventBridge bus and updates render progress, episode
state, and usage only for the recorded attempt. Completion and usage billing
are committed together.

The shared construct stages inputs in a private S3 bucket, submits the Batch
job, and publishes lifecycle events. The worker reads its inputs from S3 and
does not connect to Postgres. New outputs use attempt-specific keys under
`new/renders/`; the media URL in Postgres is updated on completion.

## Deployment

Deploy the three updated images (`pipeline`, `render-job-new`, and
`render-job-status-handler`) and the CDK stack as a coordinated change. Pause
new submissions and drain existing jobs before the cutover: the new Batch
definition, worker input format, and terminal-event rule replace the old
contract, while the existing caller-facing Lambda remains in place.

The npm package and worker contract are described in
[`cdk-constructs/README.md`](../cdk-constructs/README.md). The failure queue
can contain EventBridge target failures, Lambda async invocation failures, and
an undelivered submission event. Inspect the message envelope before replaying;
never replay a submit request merely because its status notification failed.
