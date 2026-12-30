import { strict as assert } from 'node:assert';
import {
  AssetProcessingJob, type AssetProcessingJobProps,
  type AssetProcessingParameters, type AssetProcessingResult,
} from '@saebyn/glowing-telegram-cdk-constructs';
import { App, Size, Stack } from 'aws-cdk-lib';
import { Match, Template } from 'aws-cdk-lib/assertions';
import { JobQueue } from 'aws-cdk-lib/aws-batch';
import { Repository } from 'aws-cdk-lib/aws-ecr';
import { ContainerImage } from 'aws-cdk-lib/aws-ecs';
import { Role, ServicePrincipal } from 'aws-cdk-lib/aws-iam';
import { Bucket } from 'aws-cdk-lib/aws-s3';

export function checkAssetProcessing(app: App) {
  const stack = new Stack(app, 'AssetConsumer');
  const props: AssetProcessingJobProps = {
    image: ContainerImage.fromEcrRepository(
      Repository.fromRepositoryName(stack, 'Image', 'example/asset-processor'), 'v1',
    ),
    inputBucket: Bucket.fromBucketName(stack, 'Originals', 'consumer-originals'),
    outputBucket: Bucket.fromBucketName(stack, 'Media', 'consumer-media'),
    inputKeyPattern: 'uploads/*',
    outputKeyPattern: 'tenants/*/assets/*',
    assignPublicIp: true,
    ephemeralStorageSize: Size.gibibytes(50),
  };
  const job = new AssetProcessingJob(stack, 'ProcessAssets', props);
  const queue = JobQueue.fromJobQueueArn(stack, 'Queue', stack.formatArn({
    service: 'batch', resource: 'job-queue', resourceName: 'media',
  }));
  job.jobDefinition.grantSubmitJob(new Role(stack, 'Submitter', {
    assumedBy: new ServicePrincipal('lambda.amazonaws.com'),
  }), queue);
  const parameters: AssetProcessingParameters = {
    inputKey: 'uploads/source.mov',
    previewKey: 'tenants/a/assets/b/preview.webm',
    metadataKey: 'tenants/a/assets/b/metadata.json',
  };
  const template = Template.fromStack(stack);
  template.resourceCountIs('AWS::Batch::JobQueue', 0);
  template.resourceCountIs('AWS::Batch::JobDefinition', 1);
  template.hasResourceProperties('AWS::Batch::JobDefinition', {
    PlatformCapabilities: ['FARGATE'],
    ContainerProperties: {
      Image: { 'Fn::Join': ['', Match.arrayWith(['/example/asset-processor:v1'])] },
      Command: Object.keys(parameters).map(name => `Ref::${name}`),
      Environment: [
        { Name: 'INPUT_BUCKET', Value: 'consumer-originals' },
        { Name: 'OUTPUT_BUCKET', Value: 'consumer-media' },
        { Name: 'RUST_LOG', Value: 'info' },
      ],
      EphemeralStorage: { SizeInGiB: 50 },
      NetworkConfiguration: { AssignPublicIp: 'ENABLED' },
    },
  });
  const [definition] = Object.values(template.findResources('AWS::Batch::JobDefinition'));
  const role = definition.Properties.ContainerProperties.JobRoleArn['Fn::GetAtt'][0];
  const policies = template.findResources('AWS::IAM::Policy', {
    Properties: { Roles: Match.arrayWith([{ Ref: role }]) },
  });
  const grants = Object.values(policies).flatMap(policy => policy.Properties.PolicyDocument.Statement);
  assert.deepEqual(grants.map(grant => grant.Action).sort(), ['s3:GetObject', 's3:PutObject']);
  const resources = (action: string) => JSON.stringify(grants.find(grant => grant.Action === action).Resource);
  assert.ok(resources('s3:GetObject').includes('consumer-originals/uploads/*'));
  assert.ok(resources('s3:PutObject').includes('consumer-media/tenants/*/assets/*'));
}

// Type-check the result contract as consumed by a host.
export function durationSeconds(result: AssetProcessingResult) {
  return result.frameCount * result.frameRate.denominator / result.frameRate.numerator;
}
