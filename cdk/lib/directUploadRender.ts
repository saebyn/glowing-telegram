import * as cdk from 'aws-cdk-lib';
import * as batch from 'aws-cdk-lib/aws-batch';
import * as cloudwatch from 'aws-cdk-lib/aws-cloudwatch';
import * as ec2 from 'aws-cdk-lib/aws-ec2';
import * as ecs from 'aws-cdk-lib/aws-ecs';
import * as events from 'aws-cdk-lib/aws-events';
import * as targets from 'aws-cdk-lib/aws-events-targets';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as lambda from 'aws-cdk-lib/aws-lambda';
import * as destinations from 'aws-cdk-lib/aws-lambda-destinations';
import * as logs from 'aws-cdk-lib/aws-logs';
import * as rds from 'aws-cdk-lib/aws-rds';
import * as s3 from 'aws-cdk-lib/aws-s3';
import * as secretsmanager from 'aws-cdk-lib/aws-secretsmanager';
import * as sqs from 'aws-cdk-lib/aws-sqs';
import { Construct } from 'constructs';
import ServiceLambdaConstruct from './util/serviceLambda';

export interface DirectUploadRenderProps {
  vpc: ec2.IVpc;
  cpuJobQueue: batch.IJobQueue;
  archiveBucket: s3.IBucket;
  uploadBucket: s3.IBucket;
  uploadRegion: string;
  outputBucket: s3.IBucket;
  mediaDomain: string;
  database: rds.IDatabaseCluster;
  databaseSecret: secretsmanager.ISecret;
  workerImage: ecs.ContainerImage;
  tagOrDigest?: string;
}

/** Opt-in, separate deployment of the existing startRender protocol. */
export class DirectUploadRender extends Construct {
  public readonly pipeline: lambda.Function;
  public readonly jobDefinition: batch.IJobDefinition;

  constructor(scope: Construct, id: string, props: DirectUploadRenderProps) {
    super(scope, id);
    if (props.archiveBucket.bucketName === props.uploadBucket.bucketName ||
        props.outputBucket.bucketName === props.uploadBucket.bucketName) {
      throw new Error('Direct upload originals must have a separate bucket');
    }

    const databaseEnv = {
      DATABASE_ENDPOINT: props.database.clusterEndpoint.hostname,
      DATABASE_PORT: props.database.clusterEndpoint.port.toString(),
      DATABASE_NAME: 'vectors',
      DATABASE_SECRET_ARN: props.databaseSecret.secretArn,
    };
    const grantDatabase = (principal: iam.IGrantable) => {
      props.database.grantConnect(principal, 'postgres');
      props.databaseSecret.grantRead(principal);
    };
    const jobRole = new iam.Role(this, 'JobRole', {
      assumedBy: new iam.ServicePrincipal('ecs-tasks.amazonaws.com'),
    });
    grantDatabase(jobRole);
    jobRole.addToPolicy(new iam.PolicyStatement({
      actions: ['s3:GetObject'],
      resources: [
        props.archiveBucket.arnForObjects('*'),
        props.uploadBucket.arnForObjects('uploads/*'),
      ],
    }));
    // S3 returns 403 rather than 404 for missing objects without ListBucket.
    jobRole.addToPolicy(new iam.PolicyStatement({
      actions: ['s3:ListBucket'],
      resources: [props.uploadBucket.bucketArn],
    }));
    props.outputBucket.grantPut(jobRole, 'new/renders/*');

    const group = new logs.LogGroup(this, 'WorkerLogs', {
      retention: logs.RetentionDays.ONE_WEEK,
      removalPolicy: cdk.RemovalPolicy.DESTROY,
    });
    const container = new batch.EcsFargateContainerDefinition(this, 'Worker', {
      cpu: 16,
      memory: cdk.Size.gibibytes(32),
      ephemeralStorageSize: cdk.Size.gibibytes(100),
      assignPublicIp: true,
      image: props.workerImage,
      jobRole,
      command: ['Ref::render_job_id'],
      environment: {
        ...databaseEnv,
        INPUT_BUCKET: props.archiveBucket.bucketName,
        UPLOAD_BUCKET: props.uploadBucket.bucketName,
        UPLOAD_REGION: props.uploadRegion,
        OUTPUT_BUCKET: props.outputBucket.bucketName,
        MEDIA_DOMAIN: props.mediaDomain,
      },
      logging: ecs.LogDrivers.awsLogs({ streamPrefix: 'render-job-direct', logGroup: group }),
    });
    this.jobDefinition = new batch.EcsJobDefinition(this, 'JobDefinition', {
      container,
      parameters: { render_job_id: '<render_job_id>' },
      retryAttempts: 1,
      timeout: cdk.Duration.hours(2),
    });

    const failures = new sqs.Queue(this, 'FailureQueue', {
      encryption: sqs.QueueEncryption.SQS_MANAGED,
      retentionPeriod: cdk.Duration.days(14),
    });
    new cloudwatch.Alarm(this, 'FailureQueueAlarm', {
      metric: failures.metricApproximateNumberOfMessagesVisible({
        period: cdk.Duration.minutes(1), statistic: 'Maximum',
      }),
      threshold: 1,
      evaluationPeriods: 1,
      treatMissingData: cloudwatch.TreatMissingData.NOT_BREACHING,
    });
    const service = (role: string, name: string, environment: Record<string, string>) => {
      const fn = new ServiceLambdaConstruct(this, role, {
        name,
        tagOrDigest: props.tagOrDigest,
        logGroupName: `${name}-${this.node.addr}`,
        lambdaOptions: {
          timeout: cdk.Duration.seconds(30),
          vpc: props.vpc,
          vpcSubnets: { subnetType: ec2.SubnetType.PRIVATE_WITH_EGRESS },
          environment: { ...databaseEnv, ...environment },
        },
      }).lambda;
      grantDatabase(fn);
      fn.configureAsyncInvoke({
        maxEventAge: cdk.Duration.hours(6),
        retryAttempts: 2,
        onFailure: new destinations.SqsDestination(failures),
      });
      return fn;
    };

    this.pipeline = service('Pipeline', 'pipeline', {
      RENDER_JOB_QUEUE: props.cpuJobQueue.jobQueueArn,
      RENDER_JOB_DEFINITION: this.jobDefinition.jobDefinitionArn,
    });
    this.pipeline.addToRolePolicy(new iam.PolicyStatement({
      actions: ['batch:SubmitJob'],
      resources: [props.cpuJobQueue.jobQueueArn, this.jobDefinition.jobDefinitionArn],
    }));
    this.pipeline.addToRolePolicy(new iam.PolicyStatement({
      actions: ['batch:TerminateJob'],
      resources: [cdk.Stack.of(this).formatArn({
        service: 'batch', resource: 'job', resourceName: '*',
      })],
    }));

    const status = service('Status', 'render-job-status-handler', {});
    new events.Rule(this, 'FailureRule', {
      eventPattern: {
        source: ['aws.batch'],
        detailType: ['Batch Job State Change'],
        detail: { jobDefinition: [this.jobDefinition.jobDefinitionArn], status: ['FAILED'] },
      },
      targets: [new targets.LambdaFunction(status, { deadLetterQueue: failures })],
    });
    new cdk.CfnOutput(this, 'DirectUploadRenderPipelineArn', { value: this.pipeline.functionArn });
  }
}
