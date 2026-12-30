import { Duration, Size } from 'aws-cdk-lib';
import * as batch from 'aws-cdk-lib/aws-batch';
import * as ecs from 'aws-cdk-lib/aws-ecs';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as logs from 'aws-cdk-lib/aws-logs';
import type * as s3 from 'aws-cdk-lib/aws-s3';
import { Construct } from 'constructs';

/** Batch SubmitJob parameters. All keys are relative to the configured buckets. */
export type AssetProcessingParameters = {
  inputKey: string;
  previewKey: string;
  metadataKey: string;
};

/** JSON written to metadataKey after publication of the WebM preview. */
export interface AssetProcessingResult {
  schemaVersion: 1;
  inputKey: string;
  previewKey: string;
  frameCount: number;
  frameRate: { numerator: number; denominator: number };
  hasAudio: boolean;
  ffprobeMetadata: {
    streams: Record<string, unknown>[];
    format: Record<string, unknown>;
  };
}

export interface AssetProcessingJobProps {
  readonly image: ecs.ContainerImage;
  readonly inputBucket: s3.IBucket;
  readonly outputBucket: s3.IBucket;
  /** IAM key pattern for source objects, defaulting to all keys in inputBucket. */
  readonly inputKeyPattern?: string;
  /** IAM key pattern for previews and metadata, defaulting to all keys in outputBucket. */
  readonly outputKeyPattern?: string;
  readonly assignPublicIp?: boolean;
  /** Space for the image, original and preview. Defaults to the Fargate default of 20 GiB. */
  readonly ephemeralStorageSize?: Size;
}

/** Submit on a host-owned Fargate queue with inputKey, previewKey and metadataKey parameters. */
export class AssetProcessingJob extends Construct {
  public readonly jobDefinition: batch.EcsJobDefinition;

  constructor(scope: Construct, id: string, props: AssetProcessingJobProps) {
    super(scope, id);

    const jobRole = new iam.Role(this, 'JobRole', {
      assumedBy: new iam.ServicePrincipal('ecs-tasks.amazonaws.com'),
    });
    jobRole.addToPolicy(new iam.PolicyStatement({
      actions: ['s3:GetObject'],
      resources: [props.inputBucket.arnForObjects(props.inputKeyPattern ?? '*')],
    }));
    props.inputBucket.encryptionKey?.grantDecrypt(jobRole);
    jobRole.addToPolicy(new iam.PolicyStatement({
      actions: ['s3:PutObject'],
      resources: [props.outputBucket.arnForObjects(props.outputKeyPattern ?? '*')],
    }));
    props.outputBucket.encryptionKey?.grant(jobRole, 'kms:GenerateDataKey');

    const logGroup = new logs.LogGroup(this, 'Logs', { retention: logs.RetentionDays.ONE_MONTH });
    const container = new batch.EcsFargateContainerDefinition(this, 'Container', {
      image: props.image,
      command: ['Ref::inputKey', 'Ref::previewKey', 'Ref::metadataKey'],
      environment: {
        INPUT_BUCKET: props.inputBucket.bucketName,
        OUTPUT_BUCKET: props.outputBucket.bucketName,
        RUST_LOG: 'info',
      },
      cpu: 4,
      memory: Size.gibibytes(8),
      ephemeralStorageSize: props.ephemeralStorageSize,
      assignPublicIp: props.assignPublicIp,
      jobRole,
      logging: ecs.LogDrivers.awsLogs({ logGroup, streamPrefix: 'asset-processor' }),
    });
    this.jobDefinition = new batch.EcsJobDefinition(this, 'JobDefinition', {
      container,
      retryAttempts: 1,
      timeout: Duration.minutes(45),
    });
  }
}
