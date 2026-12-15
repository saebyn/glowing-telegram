import { Duration, Names, Size } from 'aws-cdk-lib';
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

export const YOUTUBE_UPLOAD_EVENT_TYPES = [
  'YouTubeUploadSubmitted', 'YouTubeUploadCompleted', 'YouTubeUploadFailed',
] as const;

export interface YouTubeUploadPipelineProps {
  readonly jobQueue: batch.IJobQueue;
  /** Batch upload worker. */
  readonly image: ecs.ContainerImage;
  /** One image serves the starter and reporter in separate Lambda functions. */
  readonly serviceImage: lambda.DockerImageCode;
  readonly inputBucket: s3.IBucket;
  /** Relative prefix for MP4 objects, ending in a slash. */
  readonly inputPrefix: string;
  /** Supply the credentials function from YouTubeConnections. */
  readonly credentials: lambda.IFunction;
  readonly assignPublicIp?: boolean;
}

/** Accepts trusted upload requests and reports outcomes on a dedicated bus. */
export class YouTubeUploadPipeline extends Construct {
  public readonly start: lambda.IFunction;
  public readonly jobDefinition: batch.IJobDefinition;
  public readonly eventBus: events.IEventBus;
  public readonly eventSource: string;
  public readonly failureQueue: sqs.IQueue;
  public readonly failureAlarm: cloudwatch.IAlarm;

  constructor(scope: Construct, id: string, props: YouTubeUploadPipelineProps) {
    super(scope, id);
    if (!/^(?:[a-zA-Z0-9_-][a-zA-Z0-9_.-]*\/)+$/.test(props.inputPrefix)) {
      throw new Error('inputPrefix must be a relative S3 prefix without wildcards, ending in /');
    }
    const staging = new s3.Bucket(this, 'Staging', {
      blockPublicAccess: s3.BlockPublicAccess.BLOCK_ALL,
      encryption: s3.BucketEncryption.S3_MANAGED,
      enforceSSL: true,
      lifecycleRules: [{ expiration: Duration.days(14) }],
    });
    this.eventBus = new events.EventBus(this, 'StatusEvents');
    this.eventSource = `youtube.upload.${Names.uniqueId(this).toLowerCase()}`;
    this.failureQueue = new sqs.Queue(this, 'Failures', {
      enforceSSL: true,
      encryption: sqs.QueueEncryption.SQS_MANAGED,
      retentionPeriod: Duration.days(14),
    });
    this.failureAlarm = new cloudwatch.Alarm(this, 'FailureAlarm', {
      metric: this.failureQueue.metricApproximateNumberOfMessagesVisible({
        period: Duration.minutes(1), statistic: 'Maximum',
      }),
      threshold: 1,
      evaluationPeriods: 1,
      comparisonOperator: cloudwatch.ComparisonOperator.GREATER_THAN_OR_EQUAL_TO_THRESHOLD,
      treatMissingData: cloudwatch.TreatMissingData.NOT_BREACHING,
    });

    const worker = new iam.Role(this, 'WorkerRole', {
      assumedBy: new iam.ServicePrincipal('ecs-tasks.amazonaws.com'),
    });
    props.inputBucket.grantRead(worker, `${props.inputPrefix}*`);
    props.credentials.grantInvoke(worker);
    staging.grantRead(worker, 'inputs/*');
    staging.grantPut(worker, 'results/*');
    this.jobDefinition = new batch.EcsJobDefinition(this, 'JobDefinition', {
      container: new batch.EcsFargateContainerDefinition(this, 'Container', {
        image: props.image,
        command: ['--pipeline', 'Ref::upload_id'],
        jobRole: worker,
        cpu: 1,
        memory: Size.gibibytes(2),
        ephemeralStorageSize: Size.gibibytes(100),
        assignPublicIp: props.assignPublicIp,
        environment: {
          INPUT_BUCKET: props.inputBucket.bucketName,
          INPUT_PREFIX: props.inputPrefix,
          STAGING_BUCKET: staging.bucketName,
          YOUTUBE_CREDENTIALS_FUNCTION: props.credentials.functionName,
        },
        logging: ecs.LogDrivers.awsLogs({
          streamPrefix: 'youtube-upload',
          logGroup: new logs.LogGroup(this, 'WorkerLogs', { retention: logs.RetentionDays.ONE_MONTH }),
        }),
      }),
      parameters: { upload_id: '' },
      // Retrying the entire job could create a second video.
      retryAttempts: 1,
      timeout: Duration.hours(2),
    });

    const environment = {
      EVENT_BUS: this.eventBus.eventBusName,
      EVENT_SOURCE: this.eventSource,
      STAGING_BUCKET: staging.bucketName,
      JOB_DEFINITION: this.jobDefinition.jobDefinitionArn,
      JOB_QUEUE: props.jobQueue.jobQueueArn,
    };
    this.start = new lambda.DockerImageFunction(this, 'StartUpload', {
      code: props.serviceImage,
      timeout: Duration.seconds(30),
      environment: {
        ...environment, SERVICE_ROLE: 'start', INPUT_PREFIX: props.inputPrefix,
        FAILURE_QUEUE: this.failureQueue.queueUrl,
      },
    });
    this.start.addToRolePolicy(new iam.PolicyStatement({
      actions: ['batch:SubmitJob'],
      resources: [props.jobQueue.jobQueueArn, this.jobDefinition.jobDefinitionArn],
    }));
    staging.grantPut(this.start, 'inputs/*');
    this.eventBus.grantPutEventsTo(this.start);
    this.failureQueue.grantSendMessages(this.start);

    const reporter = new lambda.DockerImageFunction(this, 'ReportStatus', {
      code: props.serviceImage,
      timeout: Duration.seconds(30),
      environment: { ...environment, SERVICE_ROLE: 'report' },
      onFailure: new destinations.SqsDestination(this.failureQueue),
    });
    staging.grantRead(reporter, 'results/*');
    this.eventBus.grantPutEventsTo(reporter);
    new events.Rule(this, 'BatchTerminalStatus', {
      eventPattern: {
        source: ['aws.batch'],
        detailType: ['Batch Job State Change'],
        detail: {
          jobDefinition: [this.jobDefinition.jobDefinitionArn],
          jobQueue: [props.jobQueue.jobQueueArn],
          status: ['SUCCEEDED', 'FAILED'],
        },
      },
      targets: [new targets.LambdaFunction(reporter, { deadLetterQueue: this.failureQueue })],
    });
  }
}
