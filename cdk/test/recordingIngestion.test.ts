import * as cdk from 'aws-cdk-lib';
import { Match, Template } from 'aws-cdk-lib/assertions';
import * as batch from 'aws-cdk-lib/aws-batch';
import * as ecs from 'aws-cdk-lib/aws-ecs';
import * as s3 from 'aws-cdk-lib/aws-s3';
import * as sqs from 'aws-cdk-lib/aws-sqs';
import { RecordingIngestion } from '../lib/recordingIngestion';

function makeStack(): {
  stack: cdk.Stack;
  props: ConstructorParameters<typeof RecordingIngestion>[2];
} {
  const stack = new cdk.Stack(new cdk.App(), 'IsolatedRecordingIngestionTest');
  const sourceBucket = s3.Bucket.fromBucketName(stack, 'Sources', 'recording-sources');
  const artifactsBucket = s3.Bucket.fromBucketName(stack, 'Artifacts', 'recording-artifacts');
  const completionQueue = new sqs.Queue(stack, 'Completions');
  const jobQueue = batch.JobQueue.fromJobQueueArn(
    stack,
    'BatchQueue',
    stack.formatArn({
      service: 'batch',
      resource: 'job-queue',
      resourceName: 'recordings',
    }),
  );
  return {
    stack,
    props: {
      sourceBucket,
      artifactsBucket,
      completionQueue,
      jobQueue,
      workerImage: ecs.ContainerImage.fromRegistry('public.ecr.aws/example/recording-worker:test'),
      sourcePrefix: 'incoming',
      artifactsPrefix: 'prepared',
    },
  };
}

test('creates independent Batch and Step Functions resources without legacy Lambdas', () => {
  const { stack, props } = makeStack();
  const construct = new RecordingIngestion(stack, 'RecordingIngestion', props);
  expect(construct.stateMachine).toBeDefined();
  expect(construct.jobDefinition).toBeDefined();
  const template = Template.fromStack(stack);

  template.resourceCountIs('AWS::Batch::JobDefinition', 1);
  template.resourceCountIs('AWS::StepFunctions::StateMachine', 1);
  template.resourceCountIs('AWS::Lambda::Function', 0);
  template.resourceCountIs('AWS::DynamoDB::Table', 0);

  template.hasResourceProperties('AWS::Batch::JobDefinition', {
    Type: 'container',
    Parameters: { request: '<request>' },
    ContainerProperties: Match.objectLike({
      Command: ['Ref::request'],
      Environment: Match.arrayWith([
        { Name: 'SOURCE_BUCKET', Value: 'recording-sources' },
        { Name: 'ARTIFACTS_BUCKET', Value: 'recording-artifacts' },
        { Name: 'SOURCE_PREFIX', Value: 'incoming' },
        { Name: 'ARTIFACTS_PREFIX', Value: 'prepared' },
      ]),
    }),
  });

  const synthesized = JSON.stringify(template.toJSON());
  expect(synthesized).toContain('States.JsonToString($)');
  expect(synthesized).toContain('States.Format');
  expect(synthesized).toContain('PROCESSING_FAILED');
  expect(synthesized).toContain('s3:GetObject');
  expect(synthesized).toContain('s3:PutObject');
  expect(synthesized).toContain('incoming/*');
  expect(synthesized).toContain('prepared/*');
  expect(synthesized).not.toContain('DYNAMODB_TABLE');
  expect(synthesized).not.toContain('dynamodb:');
  expect(synthesized).not.toContain('DATABASE_URL');
});

test('each construct invocation gets new Batch and state machine resources', () => {
  const { stack, props } = makeStack();
  new RecordingIngestion(stack, 'First', props);
  new RecordingIngestion(stack, 'Second', props);
  const template = Template.fromStack(stack);
  template.resourceCountIs('AWS::Batch::JobDefinition', 2);
  template.resourceCountIs('AWS::StepFunctions::StateMachine', 2);
});

test('rejects unsafe source or artifact prefixes before synthesizing', () => {
  const { stack, props } = makeStack();
  expect(
    () => new RecordingIngestion(stack, 'InvalidSource', { ...props, sourcePrefix: '../other' }),
  ).toThrow('safe S3 prefix');
  expect(
    () => new RecordingIngestion(stack, 'InvalidArtifacts', { ...props, artifactsPrefix: '' }),
  ).toThrow('safe S3 prefix');
});
