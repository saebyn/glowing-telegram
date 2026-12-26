import { Duration, Names, Size, Stack } from 'aws-cdk-lib';
import * as batch from 'aws-cdk-lib/aws-batch';
import * as cloudwatch from 'aws-cdk-lib/aws-cloudwatch';
import * as ecs from 'aws-cdk-lib/aws-ecs';
import * as events from 'aws-cdk-lib/aws-events';
import * as targets from 'aws-cdk-lib/aws-events-targets';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as lambda from 'aws-cdk-lib/aws-lambda';
import * as destinations from 'aws-cdk-lib/aws-lambda-destinations';
import * as logs from 'aws-cdk-lib/aws-logs';
import * as s3 from 'aws-cdk-lib/aws-s3';
import * as sqs from 'aws-cdk-lib/aws-sqs';
import { Construct } from 'constructs';

export const RENDER_EVENT_TYPES = ['RenderSubmitted', 'RenderProgress', 'RenderCompleted', 'RenderFailed'] as const;

export interface RenderPipelineProps {
  readonly jobQueue: batch.IJobQueue;
  readonly image: ecs.ContainerImage;
  readonly startImage: lambda.DockerImageCode;
  readonly reporterImage: lambda.DockerImageCode;
  /** Default for media without a bucketAlias. */
  readonly inputBucket: s3.IBucket;
  /** Additional trusted source buckets, selected per inputMedia entry by alias. */
  readonly additionalInputBuckets?: Readonly<Record<string, s3.IBucket>>;
  readonly outputBucket: s3.IBucket;
  /** Prefix for attempt-specific output keys; must be non-empty and end with `/`. */
  readonly outputPrefix: string;
  readonly assignPublicIp?: boolean;
}

/** Runs render jobs and emits database-independent lifecycle events. */
export class RenderPipeline extends Construct {
  public readonly start: lambda.IFunction;
  public readonly eventBus: events.IEventBus;
  public readonly eventSource: string;
  public readonly failureQueue: sqs.IQueue;
  public readonly jobDefinition: batch.IJobDefinition;

  constructor(scope: Construct, id: string, props: RenderPipelineProps) {
    super(scope, id);
    if (!/^(?:[a-zA-Z0-9_-][a-zA-Z0-9_.-]*\/)+$/.test(props.outputPrefix)) {
      throw new Error('outputPrefix must be a relative S3 key prefix without wildcards, ending in /');
    }
    const staging = new s3.Bucket(this, 'Staging', {
      blockPublicAccess: s3.BlockPublicAccess.BLOCK_ALL,
      encryption: s3.BucketEncryption.S3_MANAGED,
      enforceSSL: true,
      lifecycleRules: [{ expiration: Duration.days(14) }],
    });
    this.eventBus = new events.EventBus(this, 'StatusEvents');
    this.eventSource = `render.pipeline.${Names.uniqueId(this).toLowerCase()}`;
    this.failureQueue = new sqs.Queue(this, 'Failures', {
      encryption: sqs.QueueEncryption.SQS_MANAGED,
      retentionPeriod: Duration.days(14),
    });
    new cloudwatch.Alarm(this, 'FailureAlarm', {
      metric: this.failureQueue.metricApproximateNumberOfMessagesVisible({
        period: Duration.minutes(1), statistic: 'Maximum',
      }),
      threshold: 1,
      evaluationPeriods: 1,
      treatMissingData: cloudwatch.TreatMissingData.NOT_BREACHING,
    });

    const environment = {
      EVENT_BUS: this.eventBus.eventBusName,
      EVENT_SOURCE: this.eventSource,
      STAGING_BUCKET: staging.bucketName,
      OUTPUT_PREFIX: props.outputPrefix,
    };
    const reporter = new lambda.DockerImageFunction(this, 'ReportStatus', {
      code: props.reporterImage,
      timeout: Duration.seconds(20),
      environment,
      onFailure: new destinations.SqsDestination(this.failureQueue),
    });
    this.eventBus.grantPutEventsTo(reporter);
    staging.grantRead(reporter, 'results/*');

    const workerRole = new iam.Role(this, 'WorkerRole', {
      assumedBy: new iam.ServicePrincipal('ecs-tasks.amazonaws.com'),
    });
    props.inputBucket.grantRead(workerRole);
    const sources = Object.entries(props.additionalInputBuckets ?? {});
    for (const [alias, bucket] of sources) {
      if (!/^[a-zA-Z][a-zA-Z0-9_-]{0,63}$/.test(alias) || alias === 'default') {
        throw new Error(`Invalid or reserved input bucket alias: ${alias}`);
      }
      bucket.grantRead(workerRole);
    }
    props.outputBucket.grantPut(workerRole, `${props.outputPrefix}*`);
    staging.grantRead(workerRole, 'inputs/*');
    staging.grantPut(workerRole, 'results/*');
    reporter.grantInvoke(workerRole);
    const workerLogs = new logs.LogGroup(this, 'WorkerLogs', { retention: logs.RetentionDays.ONE_MONTH });
    const container = new batch.EcsFargateContainerDefinition(this, 'Container', {
      image: props.image,
      command: ['Ref::attempt_id'],
      environment: {
        INPUT_BUCKET: props.inputBucket.bucketName,
        ...(sources.length ? {
          ADDITIONAL_INPUT_BUCKETS: Stack.of(this).toJsonString(
            Object.fromEntries(sources.map(([alias, bucket]) => [alias, bucket.bucketName])),
          ),
        } : {}),
        OUTPUT_BUCKET: props.outputBucket.bucketName,
        STAGING_BUCKET: staging.bucketName,
        REPORTER_FUNCTION: reporter.functionName,
      },
      cpu: 16,
      memory: Size.gibibytes(32),
      ephemeralStorageSize: Size.gibibytes(100),
      assignPublicIp: props.assignPublicIp,
      jobRole: workerRole,
      logging: ecs.LogDrivers.awsLogs({ logGroup: workerLogs, streamPrefix: 'render' }),
    });
    this.jobDefinition = new batch.EcsJobDefinition(this, 'JobDefinition', {
      container,
      parameters: { render_id: '', attempt_id: '' },
      retryAttempts: 1,
      timeout: Duration.hours(2),
    });
    new events.Rule(this, 'BatchTerminalStatus', {
      eventPattern: {
        source: ['aws.batch'],
        detailType: ['Batch Job State Change'],
        detail: { jobDefinition: [this.jobDefinition.jobDefinitionArn], status: ['SUCCEEDED', 'FAILED'] },
      },
      targets: [new targets.LambdaFunction(reporter, { deadLetterQueue: this.failureQueue })],
    });

    this.start = new lambda.DockerImageFunction(this, 'StartRender', {
      code: props.startImage,
      timeout: Duration.seconds(20),
      environment: {
        ...environment,
        ...(sources.length ? {
          INPUT_BUCKET_ALIASES: JSON.stringify(sources.map(([alias]) => alias)),
        } : {}),
        JOB_QUEUE: props.jobQueue.jobQueueArn,
        JOB_DEFINITION: this.jobDefinition.jobDefinitionArn,
        FAILURE_QUEUE: this.failureQueue.queueUrl,
      },
    });
    this.eventBus.grantPutEventsTo(this.start);
    this.failureQueue.grantSendMessages(this.start);
    staging.grantPut(this.start, 'inputs/*');
    this.start.addToRolePolicy(new iam.PolicyStatement({
      actions: ['batch:SubmitJob'],
      resources: [props.jobQueue.jobQueueArn, this.jobDefinition.jobDefinitionArn],
    }));
    this.start.addToRolePolicy(new iam.PolicyStatement({ actions: ['batch:DescribeJobs'], resources: ['*'] }));
    this.start.addToRolePolicy(new iam.PolicyStatement({
      actions: ['batch:TerminateJob'],
      resources: [Stack.of(this).formatArn({ service: 'batch', resource: 'job', resourceName: '*' })],
    }));
  }
}
