import * as cdk from 'aws-cdk-lib';
import { Match, Template } from 'aws-cdk-lib/assertions';
import * as batch from 'aws-cdk-lib/aws-batch';
import * as ec2 from 'aws-cdk-lib/aws-ec2';
import * as rds from 'aws-cdk-lib/aws-rds';
import * as s3 from 'aws-cdk-lib/aws-s3';
import * as secretsmanager from 'aws-cdk-lib/aws-secretsmanager';
import NewPipelineConstruct from '../lib/newPipeline';

function synthesizePipeline(): Template {
  const tagOrDigest = 'test-tag';
  const app = new cdk.App({ context: require('../cdk.json').context });
  const stack = new cdk.Stack(app, 'NewPipelineTest');
  const vpc = new ec2.Vpc(stack, 'Vpc', {
    natGateways: 0,
    maxAzs: 2,
    subnetConfiguration: [
      { name: 'Public', subnetType: ec2.SubnetType.PUBLIC },
      { name: 'Private', subnetType: ec2.SubnetType.PRIVATE_WITH_EGRESS },
    ],
  });
  const queue = batch.JobQueue.fromJobQueueArn(
    stack, 'Queue', stack.formatArn({ service: 'batch', resource: 'job-queue', resourceName: 'cpu' }),
  );
  const secret = secretsmanager.Secret.fromSecretCompleteArn(stack, 'DatabaseSecret', stack.formatArn({
    service: 'secretsmanager', resource: 'secret', resourceName: 'render-db-AbCdEf',
  }));
  const database = rds.DatabaseCluster.fromDatabaseClusterAttributes(stack, 'Database', {
    clusterIdentifier: 'gt-vectors',
    clusterResourceIdentifier: 'cluster-resource-id',
    clusterEndpointAddress: 'vectors.cluster.example.com',
    port: 5432,
    readerEndpointAddress: 'vectors-ro.cluster.example.com',
    securityGroups: [],
  });
  new NewPipelineConstruct(stack, 'Pipeline', {
    vpc,
    cpuJobQueue: queue,
    inputBucket: s3.Bucket.fromBucketName(stack, 'Input', 'pipeline-input'),
    outputBucket: s3.Bucket.fromBucketName(stack, 'Output', 'pipeline-output'),
    mediaDomain: 'media.example.com',
    database,
    databaseSecret: secret,
    environmentName: 'test',
    tagOrDigest,
  });
  return Template.fromStack(stack);
}

test('keeps the database in the wrapper and delegates execution to the starter', () => {
  const template = synthesizePipeline();
  const starterEnvironment = { Variables: { JOB_QUEUE: Match.anyValue(), JOB_DEFINITION: Match.anyValue() } };
  const starterId = template.getResourceId('AWS::Lambda::Function', { Properties: { Environment: starterEnvironment } });
  const entryId = template.getResourceId('AWS::Lambda::Function', {
    Properties: { Environment: { Variables: { RENDER_START_FUNCTION: { Ref: starterId } } } },
  });
  expect(JSON.stringify(template.toJSON().Resources[entryId].Properties.Code))
    .toContain('/glowing-telegram/pipeline:test-tag');
  template.hasResourceProperties('AWS::Lambda::Function', {
    PackageType: 'Image',
    Environment: { Variables: { ...starterEnvironment.Variables, DATABASE_SECRET_ARN: Match.absent() } },
    VpcConfig: Match.absent(),
  });
  template.hasResourceProperties('AWS::Lambda::Function', {
    PackageType: 'Image',
    Environment: { Variables: {
      EVENT_BUS: Match.anyValue(), JOB_DEFINITION: Match.absent(), DATABASE_SECRET_ARN: Match.absent(),
    } },
  });
  template.hasResourceProperties('AWS::Batch::JobDefinition', {
    ContainerProperties: {
      Command: ['Ref::attempt_id'],
      NetworkConfiguration: { AssignPublicIp: 'ENABLED' },
      Environment: Match.arrayWith([
        { Name: 'INPUT_BUCKET', Value: 'pipeline-input' },
        { Name: 'OUTPUT_BUCKET', Value: 'pipeline-output' },
        { Name: 'STAGING_BUCKET', Value: Match.anyValue() },
      ]),
    },
  });
  const definitions = template.findResources('AWS::Batch::JobDefinition');
  expect(JSON.stringify(definitions)).not.toContain('DATABASE_');
  expect(JSON.stringify(definitions)).toContain('glowing-telegram/render-job-new:test-tag');
  const { Outputs } = template.toJSON();
  expect(Object.values(Outputs)).toEqual([expect.objectContaining({ Value: { 'Fn::GetAtt': [entryId, 'Arn'] } })]);
  const policies = template.findResources('AWS::IAM::Policy');
  const grants = (logicalId: string) => JSON.stringify(Object.entries(policies).filter(([key]) => key.startsWith(`Pipeline${logicalId}`)));
  expect(grants('RenderPipelineStartRender')).toContain('batch:SubmitJob');
  expect(grants('RenderPipeline')).not.toMatch(/secretsmanager:GetSecretValue|rds-db:connect/);
  expect(grants('PipelineService')).toContain('lambda:InvokeFunction');
  expect(grants('PipelineService')).not.toMatch(/batch:SubmitJob|batch:TerminateJob/);
});

test('connects versioned status events to the Postgres Lambda with dead-letter delivery', () => {
  const template = synthesizePipeline();
  const busId = template.getResourceId('AWS::Events::EventBus');
  const statusId = template.getResourceId('AWS::Lambda::Function', {
    Properties: { Environment: { Variables: { MEDIA_DOMAIN: 'media.example.com' } } },
  });
  template.hasResourceProperties('AWS::Events::Rule', {
    EventBusName: { Ref: busId },
    EventPattern: {
      'detail-type': ['RenderSubmitted', 'RenderProgress', 'RenderCompleted', 'RenderFailed'],
      detail: { version: [1] },
    },
    Targets: Match.arrayWith([Match.objectLike({
      Arn: { 'Fn::GetAtt': [statusId, 'Arn'] },
      DeadLetterConfig: { Arn: Match.anyValue() },
    })]),
  });
  template.hasResourceProperties('AWS::Lambda::Function', {
    Environment: { Variables: { MEDIA_DOMAIN: 'media.example.com', DATABASE_SECRET_ARN: Match.anyValue() } },
  });
  template.resourceCountIs('AWS::CloudWatch::Alarm', 1);
});

test('the VPC wrapper can reach Lambda and Secrets Manager without NAT', () => {
  const template = synthesizePipeline();
  template.resourceCountIs('AWS::EC2::VPCEndpoint', 2);
  const endpoints = JSON.stringify(template.findResources('AWS::EC2::VPCEndpoint'));
  expect(endpoints).toMatch(/\.lambda"/);
  expect(endpoints).toMatch(/\.secretsmanager"/);
  expect(endpoints).not.toMatch(/\.batch"/);
});
