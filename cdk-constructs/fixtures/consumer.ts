import { strict as assert } from 'node:assert';
import {
  ServiceLambda, SERVICE_LAMBDA_CONTEXT, type ServiceLambdaDefaults,
} from '@saebyn/glowing-telegram-cdk-constructs';
import { App, RemovalPolicy, Stack } from 'aws-cdk-lib';
import { Match, Template } from 'aws-cdk-lib/assertions';
import { Repository } from 'aws-cdk-lib/aws-ecr';
import { RetentionDays } from 'aws-cdk-lib/aws-logs';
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
app.synth();

function imageUri(suffix: string) {
  return { 'Fn::Join': ['', Match.arrayWith([suffix])] };
}
