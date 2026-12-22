import * as cdk from 'aws-cdk-lib';
import { Construct } from 'constructs';

import * as batch from 'aws-cdk-lib/aws-batch';
import type * as lambda from 'aws-cdk-lib/aws-lambda';
import type * as s3 from 'aws-cdk-lib/aws-s3';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as ecs from 'aws-cdk-lib/aws-ecs';
import type { IngestionImage } from './streamIngestion';
import * as logs from 'aws-cdk-lib/aws-logs';

interface AudioTranscriberJobConstructProps {
  outputBucket: s3.IBucket;
  ingestionState: lambda.IFunction;
  image: IngestionImage;
}

/**
 * Audio transcriber job construct for AWS Batch
 */
export default class AudioTranscriberJobConstruct extends Construct {
  jobDefinition: batch.IJobDefinition;

  constructor(
    scope: Construct,
    id: string,
    props: AudioTranscriberJobConstructProps,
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
    props.outputBucket.grantRead(jobRole);

    // Create log group for audio transcriber batch job
    const logGroup = new logs.LogGroup(this, 'LogGroup', {
      retention: logs.RetentionDays.ONE_WEEK,
      removalPolicy: cdk.RemovalPolicy.DESTROY,
    });

    const containerDefinition = new batch.EcsEc2ContainerDefinition(
      this,
      'AudioTranscriberJobContainer',
      {
        cpu: 1,
        memory: cdk.Size.gibibytes(8),
        gpu: 1,

        image: ecs.ContainerImage.fromEcrRepository(props.image.repository, props.image.tagOrDigest),

        environment: {
          INPUT_BUCKET: props.outputBucket.bucketName,
          INGESTION_STATE_FUNCTION_ARN: props.ingestionState.functionArn,
          NVIDIA_DRIVER_CAPABILITIES: 'all',
          RUST_LOG: 'info',
        },

        command: [
          'Ref::item_key',
          'Ref::input_key',
          'Ref::initial_prompt',
          'Ref::language',
        ],

        executionRole,

        jobRole,

        logging: ecs.LogDrivers.awsLogs({
          streamPrefix: 'audio-transcriber',
          logGroup,
        }),
      },
    );

    this.jobDefinition = new batch.EcsJobDefinition(
      this,
      'AudioTranscriberJobDefinition',
      {
        container: containerDefinition,
        timeout: cdk.Duration.minutes(15), // Increased from 5 to 15 minutes to allow for 10-minute Whisper timeout + overhead
        parameters: {
          item_key: '<item_key>',
          input_key: '<input_key>',
          initial_prompt: '<initial_prompt>',
          language: '<language>',
        },
        retryAttempts: 2, // Retry once on spot instance termination
      },
    );
  }
}
