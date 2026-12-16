import { strict as assert } from 'node:assert';
import { App, Stack } from 'aws-cdk-lib';
import { Match, Template } from 'aws-cdk-lib/assertions';
import { JobQueue } from 'aws-cdk-lib/aws-batch';
import { Repository } from 'aws-cdk-lib/aws-ecr';
import { ContainerImage } from 'aws-cdk-lib/aws-ecs';
import { DockerImageCode, Function } from 'aws-cdk-lib/aws-lambda';
import { Bucket } from 'aws-cdk-lib/aws-s3';
import {
  YouTubeUploadPipeline, YOUTUBE_UPLOAD_EVENT_TYPES, type YouTubeUploadPipelineProps,
} from '@saebyn/glowing-telegram-cdk-constructs';

export function checkYouTubeUploads(app: App) {
  const stack = new Stack(app, 'UploadConsumerStack');
  const props = {
    jobQueue: JobQueue.fromJobQueueArn(stack, 'Queue', stack.formatArn({
      service: 'batch', resource: 'job-queue', resourceName: 'uploads',
    })),
    image: ContainerImage.fromRegistry('example/upload-worker:v1'),
    startImage: DockerImageCode.fromEcr(Repository.fromRepositoryName(stack, 'Start', 'example/upload-start'), {
      tagOrDigest: 'v1',
    }),
    reporterImage: DockerImageCode.fromEcr(Repository.fromRepositoryName(stack, 'Reporter', 'example/upload-reporter'), {
      tagOrDigest: 'v1',
    }),
    inputBucket: new Bucket(stack, 'Input'),
    inputPrefix: 'renders/',
    credentials: Function.fromFunctionName(stack, 'Credentials', 'pinned-channel-credentials'),
  } satisfies YouTubeUploadPipelineProps;
  for (const [i, inputPrefix] of ['', '/', '../', 'renders/*/', 'renders', 'foo//bar/'].entries()) {
    assert.throws(() => new YouTubeUploadPipeline(stack, 'Invalid' + i, { ...props, inputPrefix }), /inputPrefix/);
  }
  const first = new YouTubeUploadPipeline(stack, 'First', props);
  const second = new YouTubeUploadPipeline(stack, 'Second', props);
  assert.notEqual(first.eventSource, second.eventSource);
  assert.deepEqual(YOUTUBE_UPLOAD_EVENT_TYPES, [
    'YouTubeUploadSubmitted', 'YouTubeUploadCompleted', 'YouTubeUploadFailed',
  ]);

  const t = Template.fromStack(stack);
  t.resourceCountIs('AWS::Events::EventBus', 2);
  t.resourceCountIs('AWS::Lambda::Function', 4);
  t.resourceCountIs('AWS::Batch::JobDefinition', 2);
  t.resourceCountIs('AWS::SQS::Queue', 2);
  t.resourceCountIs('AWS::CloudWatch::Alarm', 2);
  t.resourceCountIs('AWS::DynamoDB::Table', 0);
  t.hasResourceProperties('AWS::S3::Bucket', {
    LifecycleConfiguration: { Rules: Match.arrayWith([Match.objectLike({ ExpirationInDays: 14 })]) },
    PublicAccessBlockConfiguration: { BlockPublicAcls: true, BlockPublicPolicy: true },
  });
  for (const instance of [first, second]) {
    const definition = stack.resolve(instance.jobDefinition.jobDefinitionArn);
    for (const role of ['start', 'reporter']) {
      t.hasResourceProperties('AWS::Lambda::Function', {
        PackageType: 'Image',
        Code: { ImageUri: { 'Fn::Join': ['', Match.arrayWith([`/example/upload-${role}:v1`])] } },
        Environment: { Variables: Match.objectLike({
          EVENT_SOURCE: instance.eventSource, JOB_DEFINITION: definition,
          INPUT_PREFIX: role === 'start' ? props.inputPrefix : Match.absent(),
          FAILURE_QUEUE: role === 'start' ? stack.resolve(instance.failureQueue.queueUrl) : Match.absent(),
          SERVICE_ROLE: Match.absent(),
        }) },
      });
    }
    t.hasResourceProperties('AWS::Events::Rule', {
      EventPattern: {
        source: ['aws.batch'], detail: {
          jobDefinition: [definition], jobQueue: [stack.resolve(props.jobQueue.jobQueueArn)],
          status: ['SUCCEEDED', 'FAILED'],
        },
      },
      Targets: Match.arrayWith([Match.objectLike({
        DeadLetterConfig: { Arn: stack.resolve(instance.failureQueue.queueArn) },
      })]),
    });
  }
  const roles = Object.values(t.findResources('AWS::Batch::JobDefinition')).map(job => {
    const container = job.Properties.ContainerProperties;
    assert.deepEqual(container.Command, ['--pipeline', 'Ref::upload_id']);
    assert.equal(container.Image, 'example/upload-worker:v1');
    assert.equal(job.Properties.RetryStrategy?.Attempts ?? 1, 1);
    return container.JobRoleArn['Fn::GetAtt'][0];
  });
  const workerPolicies = Object.values(t.findResources('AWS::IAM::Policy'))
    .filter(p => JSON.stringify(p.Properties.PolicyDocument).includes('lambda:InvokeFunction'));
  assert.equal(workerPolicies.length, 2);
  for (const { Properties: policy } of workerPolicies) {
    assert.ok(roles.includes(policy.Roles[0].Ref));
    const text = JSON.stringify(policy.PolicyDocument);
    assert.match(text, /pinned-channel-credentials/);
    assert.match(text, /\/renders\/\*/);
    assert.doesNotMatch(text, /batch:SubmitJob|events:PutEvents/);
  }
  assert.doesNotMatch(JSON.stringify(t.toJSON()), /EPISODE_TABLE|DATABASE_|dynamodb:|secretsmanager:GetSecretValue/);
}
