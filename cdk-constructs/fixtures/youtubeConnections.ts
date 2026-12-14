import * as cdk from 'aws-cdk-lib';
import { strict as assert } from 'node:assert';
import { Match, Template } from 'aws-cdk-lib/assertions';
import { Repository } from 'aws-cdk-lib/aws-ecr';
import { DockerImageCode } from 'aws-cdk-lib/aws-lambda';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as secretsmanager from 'aws-cdk-lib/aws-secretsmanager';
import {
  YouTubeConnections, YOUTUBE_CONNECTION_EVENT_TYPES, type YouTubeConnectionsProps,
} from '@saebyn/glowing-telegram-cdk-constructs';

export function checkYouTubeConnections(app: cdk.App) {
  const stack = new cdk.Stack(app, 'YouTubeConsumerStack');
  const secret = new secretsmanager.Secret(stack, 'Client');
  const repo = Repository.fromRepositoryName(stack, 'Image', 'example/connections');
  const props = {
    oauthClientSecret: secret,
    redirectUri: 'https://host.example/callback',
    image: DockerImageCode.fromEcr(repo, { tagOrDigest: 'v1' }),
  } satisfies YouTubeConnectionsProps;
  const first = new YouTubeConnections(stack, 'First', props);
  const second = new YouTubeConnections(stack, 'Second', props);
  assert.notEqual(first.eventSource, second.eventSource);
  assert.deepEqual(YOUTUBE_CONNECTION_EVENT_TYPES, ['YouTubeConnectionChanged']);

  const host = new iam.Role(stack, 'Host', {
    assumedBy: new iam.ServicePrincipal('lambda.amazonaws.com'),
  });
  const worker = new iam.Role(stack, 'Worker', {
    assumedBy: new iam.ServicePrincipal('ecs-tasks.amazonaws.com'),
  });
  first.management.grantInvoke(host);
  first.credentials.grantInvoke(worker);

  const template = Template.fromStack(stack);
  template.resourceCountIs('AWS::Events::EventBus', 2);
  template.resourceCountIs('AWS::CloudWatch::Alarm', 2);
  template.resourceCountIs('AWS::DynamoDB::Table', 2);
  template.resourceCountIs('AWS::KMS::Key', 2);
  template.resourceCountIs('AWS::Lambda::Function', 6);
  template.resourceCountIs('AWS::Lambda::EventSourceMapping', 2);
  template.resourceCountIs('AWS::SQS::Queue', 2);
  template.resourceCountIs('AWS::ApiGateway::RestApi', 0);
  template.resourceCountIs('AWS::ApiGatewayV2::Api', 0);
  template.resourceCountIs('AWS::Cognito::UserPool', 0);
  template.hasResourceProperties('AWS::DynamoDB::Table', {
    KeySchema: [{ AttributeName: 'pk', KeyType: 'HASH' }, { AttributeName: 'sk', KeyType: 'RANGE' }],
    TimeToLiveSpecification: { AttributeName: 'expiresAt', Enabled: true },
    StreamSpecification: { StreamViewType: 'NEW_AND_OLD_IMAGES' },
    PointInTimeRecoverySpecification: { PointInTimeRecoveryEnabled: true },
    DeletionProtectionEnabled: true,
  });
  template.hasResourceProperties('AWS::KMS::Key', { EnableKeyRotation: true });
  template.hasResourceProperties('AWS::Lambda::Function', {
    PackageType: 'Image',
    FunctionName: Match.absent(),
    Environment: { Variables: Match.objectLike({ REDIRECT_URI: props.redirectUri, SERVICE_ROLE: 'management' }) },
  });
  template.hasResourceProperties('AWS::Lambda::Function', {
    PackageType: 'Image',
    FunctionName: Match.absent(),
    Environment: { Variables: Match.objectLike({ SERVICE_ROLE: 'credentials' }) },
  });
  for (const instance of [first, second]) {
    template.hasResourceProperties('AWS::Lambda::Function', {
      PackageType: 'Image',
      Environment: { Variables: Match.objectEquals({
        EVENT_BUS: stack.resolve(instance.eventBus.eventBusName),
        EVENT_SOURCE: instance.eventSource,
        SERVICE_ROLE: 'events',
      }) },
    });
  }
  template.hasResourceProperties('AWS::Lambda::EventSourceMapping', {
    StartingPosition: 'TRIM_HORIZON',
    FunctionResponseTypes: ['ReportBatchItemFailures'],
    DestinationConfig: { OnFailure: { Destination: Match.anyValue() } },
  });
  template.hasResourceProperties('AWS::CloudWatch::Alarm', {
    MetricName: 'ApproximateNumberOfMessagesVisible',
    Threshold: 1,
  });

  assert.match(JSON.stringify(template.toJSON()), /example\/connections:v1/);
  assert.doesNotMatch(JSON.stringify(template.toJSON()), /glowing-telegram|DATABASE_|rds-db:connect/);

  const policies = Object.values(template.findResources('AWS::IAM::Policy'));
  const grantsFor = (role: iam.Role) => {
    const roleRef = stack.resolve(role.roleName);
    return policies
      .filter((policy: any) => (policy.Properties.Roles || []).some(
        (ref: any) => JSON.stringify(ref) === JSON.stringify(roleRef),
      ))
      .flatMap((policy: any) => policy.Properties.PolicyDocument.Statement);
  };
  for (const [role, target] of [[host, first.management], [worker, first.credentials]] as const) {
    const grants = grantsFor(role);
    assert.equal(grants.length, 1);
    assert.equal(grants[0].Action, 'lambda:InvokeFunction');
    assert.deepEqual(grants[0].Resource, stack.resolve([
      target.functionArn, `${target.functionArn}:*`,
    ]));
  }
}
