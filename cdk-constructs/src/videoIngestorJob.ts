import * as cdk from 'aws-cdk-lib';
import { Construct } from 'constructs';

import * as batch from 'aws-cdk-lib/aws-batch';
import type * as lambda from 'aws-cdk-lib/aws-lambda';
import type * as s3 from 'aws-cdk-lib/aws-s3';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as ecs from 'aws-cdk-lib/aws-ecs';
import type { IngestionImage, StreamIngestionPipelineProps } from './streamIngestion';
import * as logs from 'aws-cdk-lib/aws-logs';

interface VideoIngestorConstructProps {
  videoArchiveBucket: s3.IBucket;
  outputBucket: s3.IBucket;
  ingestionState: lambda.IFunction;

  image: IngestionImage;
  outputLayout?: StreamIngestionPipelineProps['outputLayout'];
}

/**
 * Video ingestor job construct for AWS Batch
 */
export default class VideoIngestorConstruct extends Construct {
  jobDefinition: batch.IJobDefinition;

  constructor(
    scope: Construct,
    id: string,
    props: VideoIngestorConstructProps,
  ) {
    super(scope, id);

    const executionRole = new iam.Role(this, 'JobExecutionRole', {
      assumedBy: new iam.ServicePrincipal('ecs-tasks.amazonaws.com'),
      managedPolicies: [
        iam.ManagedPolicy.fromAwsManagedPolicyName(
          'service-role/AmazonECSTaskExecutionRolePolicy',
        ),
      ],
    });

    const jobRole = new iam.Role(this, 'JobRole', {
      assumedBy: new iam.ServicePrincipal('ecs-tasks.amazonaws.com'),
    });

    props.ingestionState.grantInvoke(jobRole);
    props.videoArchiveBucket.grantRead(jobRole);
    props.outputBucket.grantWrite(jobRole);

    // Create log group for video ingestor batch job
    const logGroup = new logs.LogGroup(this, 'LogGroup', {
      retention: logs.RetentionDays.ONE_WEEK,
      removalPolicy: cdk.RemovalPolicy.DESTROY,
    });

    const containerDefinition = new batch.EcsFargateContainerDefinition(
      this,
      'JobContainerDefinition',
      {
        cpu: 4,
        memory: cdk.Size.gibibytes(8),
        assignPublicIp: true,
        jobRole,
        executionRole,
        command: ['Ref::recording_id', 'Ref::input_key', 'Ref::output_key', 'Ref::speech_track_number'],
        image: ecs.ContainerImage.fromEcrRepository(props.image.repository, props.image.tagOrDigest),
        environment: {
          INPUT_BUCKET: props.videoArchiveBucket.bucketName,
          OUTPUT_BUCKET: props.outputBucket.bucketName,
          ...(props.outputLayout && { OUTPUT_LAYOUT: props.outputLayout }),
          KEYFRAMES_PREFIX: 'keyframes',
          TRANSCODE_PREFIX: 'transcode',
          AUDIO_PREFIX: 'audio',
          PEAKS_PREFIX: 'peaks',
          INGESTION_STATE_FUNCTION_ARN: props.ingestionState.functionArn,
          NOISE_TOLERANCE: '0.004',
          SILENCE_DURATION: '30',
        },
        logging: ecs.LogDrivers.awsLogs({
          streamPrefix: 'video-ingestor',
          logGroup,
        }),
      },
    );

    this.jobDefinition = new batch.EcsJobDefinition(this, 'JobDefinition', {
      container: containerDefinition,
      timeout: cdk.Duration.minutes(45),
      retryAttempts: 1,
    });
  }
}
