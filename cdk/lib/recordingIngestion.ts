import * as cdk from 'aws-cdk-lib';
import * as batch from 'aws-cdk-lib/aws-batch';
import * as ecs from 'aws-cdk-lib/aws-ecs';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as logs from 'aws-cdk-lib/aws-logs';
import * as s3 from 'aws-cdk-lib/aws-s3';
import * as sfn from 'aws-cdk-lib/aws-stepfunctions';
import * as tasks from 'aws-cdk-lib/aws-stepfunctions-tasks';
import * as sqs from 'aws-cdk-lib/aws-sqs';
import { Construct } from 'constructs';

/**
 * Host-provided resources for an independent recording-preparation deployment.
 *
 * Each instance creates its own Batch definition and state machine. It does
 * not attach triggers to, reconfigure, or invoke any legacy application jobs.
 */
export interface RecordingIngestionProps {
  readonly sourceBucket: s3.IBucket;
  readonly artifactsBucket: s3.IBucket;
  readonly completionQueue: sqs.IQueue;
  readonly jobQueue: batch.IJobQueue;
  /** Container image built from the new recording_ingestor Docker target. */
  readonly workerImage: ecs.ContainerImage;
  /** Nonempty allowed input key prefix; the host authorizes each specific key. */
  readonly sourcePrefix: string;
  /** Nonempty destination prefix for immutable per-job artifacts. */
  readonly artifactsPrefix: string;
  readonly jobTimeout?: cdk.Duration;
}

function assertPrefix(value: string, label: string): void {
  if (
    !value ||
    value.split('/').some(segment => !/^[A-Za-z0-9_-]+$/.test(segment))
  ) {
    throw new Error(label + ' must be a nonempty, safe S3 prefix');
  }
}

/**
 * Reusable, host-instantiated processing construct.
 *
 * Caller starts this state's Standard Step Functions execution using the
 * versioned RecordingIngestionRequest as the execution input, and provides a
 * unique execution name derived from its durable job ID.
 *
 * The host is responsible for tenant authentication, upload completion,
 * source identity, quota checks, and processing result persistence.
 */
export class RecordingIngestion extends Construct {
  public readonly stateMachine: sfn.StateMachine;
  public readonly jobDefinition: batch.EcsJobDefinition;

  constructor(scope: Construct, id: string, props: RecordingIngestionProps) {
    super(scope, id);

    assertPrefix(props.sourcePrefix, 'sourcePrefix');
    assertPrefix(props.artifactsPrefix, 'artifactsPrefix');
    const jobTimeout = props.jobTimeout ?? cdk.Duration.hours(6);
    // Batch may retry twice. Allow both attempts to finish and report a
    // terminal outcome instead of timing out the whole state machine first.
    const executionTimeout = cdk.Duration.seconds(jobTimeout.toSeconds() * 2 + 3600);

    const role = new iam.Role(this, 'WorkerRole', {
      assumedBy: new iam.ServicePrincipal('ecs-tasks.amazonaws.com'),
      description: 'Read authorized source media and write ingestion artifacts only',
    });
    props.sourceBucket.grantRead(role, props.sourcePrefix + '/*');
    props.artifactsBucket.grantPut(role, props.artifactsPrefix + '/*');

    const executionRole = new iam.Role(this, 'ExecutionRole', {
      assumedBy: new iam.ServicePrincipal('ecs-tasks.amazonaws.com'),
      managedPolicies: [
        iam.ManagedPolicy.fromAwsManagedPolicyName(
          'service-role/AmazonECSTaskExecutionRolePolicy',
        ),
      ],
    });

    const logGroup = new logs.LogGroup(this, 'WorkerLogs', {
      retention: logs.RetentionDays.ONE_MONTH,
      removalPolicy: cdk.RemovalPolicy.DESTROY,
    });

    const container = new batch.EcsFargateContainerDefinition(this, 'Container', {
      cpu: 4,
      memory: cdk.Size.gibibytes(8),
      // Source + temporary HLS outputs must fit concurrently. Most recordings
      // exceed Fargate's 20-GiB default ephemeral storage allocation.
      ephemeralStorageSize: cdk.Size.gibibytes(150),
      assignPublicIp: true,
      image: props.workerImage,
      jobRole: role,
      executionRole,
      command: ['Ref::request'],
      environment: {
        SOURCE_BUCKET: props.sourceBucket.bucketName,
        ARTIFACTS_BUCKET: props.artifactsBucket.bucketName,
        SOURCE_PREFIX: props.sourcePrefix,
        ARTIFACTS_PREFIX: props.artifactsPrefix,
      },
      logging: ecs.LogDrivers.awsLogs({
        logGroup,
        streamPrefix: 'recording-ingestor',
      }),
    });

    this.jobDefinition = new batch.EcsJobDefinition(this, 'JobDefinition', {
      container,
      parameters: { request: '<request>' },
      timeout: jobTimeout,
      retryAttempts: 2,
    });

    // A Batch failure becomes a terminal completion event as well as a
    // failed Step Functions execution. The host receives results in a durable
    // queue and processes them idempotently by tenant/recording/job.
    const reportSuccess = new tasks.SqsSendMessage(this, 'ReportSuccess', {
      queue: props.completionQueue,
      messageBody: sfn.TaskInput.fromObject({
        'contractVersion.$': '$.contractVersion',
        'tenantId.$': '$.tenantId',
        'recordingId.$': '$.recordingId',
        'jobId.$': '$.jobId',
        outcome: {
          status: 'succeeded',
          manifest: {
            'key.$': "States.Format('" + props.artifactsPrefix + "/{}/{}/{}/result.json', $.tenantId, $.recordingId, $.jobId)",
          },
        },
      }),
      resultPath: sfn.JsonPath.DISCARD,
    });
    const reportFailure = new tasks.SqsSendMessage(this, 'ReportFailure', {
      queue: props.completionQueue,
      messageBody: sfn.TaskInput.fromObject({
        'contractVersion.$': '$.contractVersion',
        'tenantId.$': '$.tenantId',
        'recordingId.$': '$.recordingId',
        'jobId.$': '$.jobId',
        outcome: {
          status: 'failed',
          error: {
            code: 'PROCESSING_FAILED',
            message: 'Recording processing failed; inspect the execution for details',
            retryable: false,
          },
        },
      }),
      resultPath: sfn.JsonPath.DISCARD,
    });

    const run = new tasks.BatchSubmitJob(this, 'ProcessRecording', {
      jobQueueArn: props.jobQueue.jobQueueArn,
      jobDefinitionArn: this.jobDefinition.jobDefinitionArn,
      jobName: 'prepare-recording',
      payload: sfn.TaskInput.fromObject({
        'request.$': 'States.JsonToString($)',
      }),
      resultPath: sfn.JsonPath.DISCARD,
    });
    run.addCatch(reportFailure, { resultPath: '$.batchError' });

    const succeeded = new sfn.Succeed(this, 'Prepared');
    const failed = new sfn.Fail(this, 'PreparationFailed', {
      error: 'RecordingPreparationFailed',
    });

    const definition = run.next(reportSuccess).next(succeeded);
    reportFailure.next(failed);
    this.stateMachine = new sfn.StateMachine(this, 'StateMachine', {
      stateMachineType: sfn.StateMachineType.STANDARD,
      definitionBody: sfn.DefinitionBody.fromChainable(definition),
      timeout: executionTimeout,
    });

    this.stateMachine.addToRolePolicy(
      new iam.PolicyStatement({
        actions: ['batch:SubmitJob', 'batch:DescribeJobs'],
        resources: [props.jobQueue.jobQueueArn, this.jobDefinition.jobDefinitionArn],
      }),
    );
    // AWS Batch .sync integration must be able to stop a submitted job when
    // the Step Functions execution is aborted or times out.
    this.stateMachine.addToRolePolicy(
      new iam.PolicyStatement({
        actions: ['batch:TerminateJob'],
        resources: ['*'],
      }),
    );
    props.completionQueue.grantSendMessages(this.stateMachine);
  }
}
