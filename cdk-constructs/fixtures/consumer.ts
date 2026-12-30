import { checkIngestion } from './ingestion';
import { checkAssetProcessing } from './assetProcessing';
import { checkYouTubeUploads } from './youtubeUploadPipeline';
import { checkYouTubeConnections } from './youtubeConnections';
import { strict as assert } from 'node:assert';
import {
  RenderPipeline, ServiceLambda, SERVICE_LAMBDA_CONTEXT, type ServiceLambdaDefaults,
} from '@saebyn/glowing-telegram-cdk-constructs';
import { App, RemovalPolicy, Stack } from 'aws-cdk-lib';
import { Match, Template } from 'aws-cdk-lib/assertions';
import { JobQueue } from 'aws-cdk-lib/aws-batch';
import { Repository } from 'aws-cdk-lib/aws-ecr';
import { ContainerImage } from 'aws-cdk-lib/aws-ecs';
import { DockerImageCode } from 'aws-cdk-lib/aws-lambda';
import { RetentionDays } from 'aws-cdk-lib/aws-logs';
import { Bucket } from 'aws-cdk-lib/aws-s3';
import { Construct } from 'constructs';

const app = new App({ outdir: 'cdk.out' });
const stack = new Stack(app, 'ConsumerStack');
new ServiceLambda(stack, 'Worker', {
  repository: 'standalone-worker',
  tagOrDigest: 'v1',
});

assert.throws(
  () => new ServiceLambda(stack, 'MissingTag', { repository: 'worker' }),
  /supply tagOrDigest/,
);
const repositoryHandle = Repository.fromRepositoryName(stack, 'ExistingRepository', 'standalone-worker');
assert.throws(
  () => new ServiceLambda(stack, 'WrongRepositoryType', {
    // @ts-expect-error ServiceLambda takes a repository name, not a handle.
    repository: repositoryHandle,
    tagOrDigest: 'v1',
  }),
  /repository must be a non-empty ECR repository name/,
);
assert.throws(
  () => new ServiceLambda(stack, 'EmptyRepository', { repository: '', tagOrDigest: 'v1' }),
  /repository must be a non-empty ECR repository name/,
);

const configured = new Construct(stack, 'Configured');
configured.node.setContext(SERVICE_LAMBDA_CONTEXT, {
  repositoryPrefix: 'example',
  tagOrDigest: 'stable',
  logGroupPrefix: '/example/lambda',
  logRetentionDays: RetentionDays.ONE_WEEK,
  logGroupRemovalPolicy: RemovalPolicy.DESTROY,
  environment: { LOG_LEVEL: 'info', APP_MODE: 'worker' },
} satisfies ServiceLambdaDefaults);
new ServiceLambda(configured, 'DefaultWorker', { repository: 'worker' });
new ServiceLambda(configured, 'OtherWorker', {
  repository: 'other-worker',
  tagOrDigest: 'v2',
  command: ['process'],
  logGroupName: '/override/worker',
  logRetentionDays: RetentionDays.ONE_MONTH,
  logGroupRemovalPolicy: RemovalPolicy.RETAIN,
  lambdaOptions: { environment: { LOG_LEVEL: 'warn', ROLE: 'test' } },
});

const invalid = new Construct(stack, 'Invalid');
invalid.node.setContext(SERVICE_LAMBDA_CONTEXT, { logGroupRemovalPolicy: 'snapshot' });
assert.throws(
  () => new ServiceLambda(invalid, 'Worker', { repository: 'worker', tagOrDigest: 'v1' }),
  /logGroupRemovalPolicy must be retain, destroy, or retain-on-update-or-delete/,
);

const renderStack = new Stack(app, 'RenderConsumerStack');
const uploads = new Bucket(renderStack, 'Uploads');
const pipeline = new RenderPipeline(renderStack, 'Render', {
  jobQueue: JobQueue.fromJobQueueArn(renderStack, 'Queue', renderStack.formatArn({
    service: 'batch', resource: 'job-queue', resourceName: 'render',
  })),
  image: ContainerImage.fromRegistry('example/renderer:v1'),
  startImage: DockerImageCode.fromEcr(Repository.fromRepositoryName(renderStack, 'StartImage', 'example/start'), {
    tagOrDigest: 'v1',
  }),
  reporterImage: DockerImageCode.fromEcr(Repository.fromRepositoryName(renderStack, 'ReporterImage', 'example/reporter'), {
    tagOrDigest: 'v1',
  }),
  inputBucket: new Bucket(renderStack, 'Input'),
  additionalInputBuckets: {
    archive: Bucket.fromBucketName(renderStack, 'Archive', 'consumer-archive'),
    uploads,
  },
  outputBucket: new Bucket(renderStack, 'Output'),
  outputPrefix: 'renders/',
});
checkIngestion(new App({ outdir: 'ingestion.out' }));
checkAssetProcessing(new App({ outdir: 'assets.out' }));
checkYouTubeConnections(app);
checkYouTubeUploads(new App({ outdir: 'uploads.out' }));
const template = Template.fromStack(stack);
template.resourceCountIs('AWS::Lambda::Function', 3);
template.resourceCountIs('AWS::Logs::LogGroup', 3);
template.hasResourceProperties('AWS::Lambda::Function', {
  PackageType: 'Image',
  Code: { ImageUri: imageUri('/standalone-worker:v1') },
  Environment: Match.absent(),
  LoggingConfig: { LogFormat: 'JSON', LogGroup: { Ref: Match.anyValue() } },
  TracingConfig: { Mode: 'Active' },
});
template.hasResource('AWS::Logs::LogGroup', {
  DeletionPolicy: 'Retain',
  Properties: { LogGroupName: Match.absent() },
});
template.hasResourceProperties('AWS::Lambda::Function', {
  Code: { ImageUri: imageUri('/example/worker:stable') },
  Environment: { Variables: Match.objectEquals({ LOG_LEVEL: 'info', APP_MODE: 'worker' }) },
});
template.hasResource('AWS::Logs::LogGroup', {
  DeletionPolicy: 'Delete',
  Properties: { LogGroupName: '/example/lambda/worker-DefaultWorker', RetentionInDays: 7 },
});
template.hasResourceProperties('AWS::Lambda::Function', {
  Code: { ImageUri: imageUri('/example/other-worker:v2') },
  ImageConfig: { Command: ['process'] },
  Environment: { Variables: Match.objectEquals({ LOG_LEVEL: 'warn', APP_MODE: 'worker', ROLE: 'test' }) },
});
template.hasResource('AWS::Logs::LogGroup', {
  DeletionPolicy: 'Retain',
  Properties: { LogGroupName: '/override/worker', RetentionInDays: 30 },
});

const renderTemplate = Template.fromStack(renderStack);
renderTemplate.resourceCountIs('AWS::Events::EventBus', 1);
renderTemplate.hasResourceProperties('AWS::Lambda::Function', {
  Environment: { Variables: { INPUT_BUCKET_ALIASES: '["archive","uploads"]' } },
});
const definition = Object.values(renderTemplate.findResources('AWS::Batch::JobDefinition'))[0];
const worker = definition.Properties.ContainerProperties;
const buckets = worker.Environment.find((entry: { Name: string }) => entry.Name === 'ADDITIONAL_INPUT_BUCKETS');
const uploadsId = renderStack.resolve(uploads.bucketName).Ref;
assert.deepEqual(buckets.Value['Fn::Join'], ['', [
  '{"archive":"consumer-archive","uploads":"', { Ref: uploadsId }, '"}',
]]);
const workerRole = worker.JobRoleArn['Fn::GetAtt'][0];
const policies = renderTemplate.findResources('AWS::IAM::Policy', {
  Properties: { Roles: Match.arrayWith([{ Ref: workerRole }]) },
});
const reads = Object.values(policies).flatMap(policy => policy.Properties.PolicyDocument.Statement)
  .filter(statement => [statement.Action].flat().some(action => action.startsWith('s3:GetObject')));
assert.match(JSON.stringify(reads), /consumer-archive/);
assert.ok(JSON.stringify(reads).includes(uploadsId));
renderTemplate.hasResourceProperties('AWS::Batch::JobDefinition', {
  ContainerProperties: { Command: ['Ref::attempt_id'], Image: 'example/renderer:v1' },
});
renderTemplate.hasResourceProperties('AWS::Events::Rule', {
  EventPattern: { source: ['aws.batch'], detail: { status: ['SUCCEEDED', 'FAILED'] } },
  Targets: Match.arrayWith([Match.objectLike({ DeadLetterConfig: { Arn: Match.anyValue() } })]),
});
renderTemplate.hasResourceProperties('AWS::Lambda::Function', {
  PackageType: 'Image',
  Code: { ImageUri: imageUri('/example/start:v1') },
  Environment: { Variables: Match.objectLike({ EVENT_SOURCE: pipeline.eventSource, OUTPUT_PREFIX: 'renders/' }) },
});
renderTemplate.hasResourceProperties('AWS::Lambda::Function', {
  PackageType: 'Image',
  Code: { ImageUri: imageUri('/example/reporter:v1') },
});
assert.doesNotMatch(JSON.stringify(renderTemplate.toJSON()), /DATABASE_|secretsmanager:GetSecretValue|rds-db:connect/);
app.synth();

function imageUri(suffix: string) {
  return { 'Fn::Join': ['', Match.arrayWith([suffix])] };
}
