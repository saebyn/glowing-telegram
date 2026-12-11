import * as cdk from 'aws-cdk-lib';
import { Match, Template } from 'aws-cdk-lib/assertions';
import * as batch from 'aws-cdk-lib/aws-batch';
import * as ec2 from 'aws-cdk-lib/aws-ec2';
import * as ecs from 'aws-cdk-lib/aws-ecs';
import * as rds from 'aws-cdk-lib/aws-rds';
import * as s3 from 'aws-cdk-lib/aws-s3';
import * as secretsmanager from 'aws-cdk-lib/aws-secretsmanager';
import { DirectUploadRender } from '../lib/directUploadRender';

test('creates a dedicated startRender dispatch target with read-only original access', () => {
  const stack = new cdk.Stack(new cdk.App(), 'DirectUploadRenderTest', {
    env: { account: '123456789012', region: 'us-west-2' },
  });
  const vpc = new ec2.Vpc(stack, 'Vpc', {
    natGateways: 0,
    maxAzs: 2,
    subnetConfiguration: [
      { name: 'Public', subnetType: ec2.SubnetType.PUBLIC },
      { name: 'Private', subnetType: ec2.SubnetType.PRIVATE_WITH_EGRESS },
    ],
  });
  const database = rds.DatabaseCluster.fromDatabaseClusterAttributes(stack, 'Db', {
    clusterIdentifier: 'test-db',
    clusterResourceIdentifier: 'cluster-resource-id',
    clusterEndpointAddress: 'vectors.test.invalid',
    port: 5432,
  });
  new DirectUploadRender(stack, 'Render', {
    vpc,
    cpuJobQueue: batch.JobQueue.fromJobQueueArn(
      stack, 'Queue', 'arn:aws:batch:us-west-2:123456789012:job-queue/test',
    ),
    database,
    databaseSecret: secretsmanager.Secret.fromSecretCompleteArn(
      stack, 'Secret', 'arn:aws:secretsmanager:us-west-2:123456789012:secret:test-AbCdEf',
    ),
    archiveBucket: s3.Bucket.fromBucketName(stack, 'Archive', 'archive-test'),
    uploadBucket: s3.Bucket.fromBucketName(stack, 'Landing', 'landing-test'),
    outputBucket: s3.Bucket.fromBucketName(stack, 'Output', 'outputs-test'),
    uploadRegion: 'us-east-1',
    mediaDomain: 'media.test.invalid',
    workerImage: ecs.ContainerImage.fromRegistry('example.invalid/render-job-direct:unit-test'),
  });
  const template = Template.fromStack(stack);
  template.resourceCountIs('AWS::S3::Bucket', 0);
  template.resourceCountIs('AWS::Batch::JobDefinition', 1);
  template.resourceCountIs('AWS::Lambda::Function', 2);
  template.hasResourceProperties('AWS::Batch::JobDefinition', {
    Parameters: { render_job_id: '<render_job_id>' },
    ContainerProperties: Match.objectLike({
      Command: ['Ref::render_job_id'],
      Image: 'example.invalid/render-job-direct:unit-test',
      Environment: Match.arrayWith([
        { Name: 'INPUT_BUCKET', Value: 'archive-test' },
        { Name: 'UPLOAD_BUCKET', Value: 'landing-test' },
        { Name: 'UPLOAD_REGION', Value: 'us-east-1' },
        { Name: 'OUTPUT_BUCKET', Value: 'outputs-test' },
      ]),
    }),
  });
  const jobDefinition = Object.keys(template.findResources('AWS::Batch::JobDefinition'))[0];
  template.hasResourceProperties('AWS::Events::Rule', {
    EventPattern: { source: ['aws.batch'], 'detail-type': ['Batch Job State Change'], detail: {
      jobDefinition: [{ Ref: jobDefinition }], status: ['FAILED'],
    } },
  });
  const statements = Object.values(template.findResources('AWS::IAM::Policy'))
    .flatMap(({ Properties }) => Properties.PolicyDocument.Statement as Array<{
      Action: string | string[];
      Resource: unknown;
    }>);
  expect(statements.filter(({ Resource }) => JSON.stringify(Resource).includes('landing-test')))
    .toEqual([
      expect.objectContaining({ Action: 's3:GetObject', Resource: expect.arrayContaining([
        expect.objectContaining({ 'Fn::Join': ['', ['arn:', { Ref: 'AWS::Partition' }, ':s3:::landing-test/uploads/*']] }),
      ]) }),
      expect.objectContaining({ Action: 's3:ListBucket' }),
    ]);
});
