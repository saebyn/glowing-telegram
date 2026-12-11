import * as cdk from 'aws-cdk-lib';
import { Match, Template } from 'aws-cdk-lib/assertions';
import * as events from 'aws-cdk-lib/aws-events';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as secretsmanager from 'aws-cdk-lib/aws-secretsmanager';
import YouTubeConnections from '../lib/youtubeConnections';

test('two independent instances provision isolated resources without public APIs', () => {
  const stack = new cdk.Stack(new cdk.App(), 'Test');
  const secret = new secretsmanager.Secret(stack, 'Client');
  const bus = new events.EventBus(stack, 'Bus');
  const props = {
    oauthClientSecret: secret,
    redirectUri: 'https://host.example/callback',
    eventBus: bus,
    tagOrDigest: 'test-tag',
  };
  const first = new YouTubeConnections(stack, 'First', props);
  new YouTubeConnections(stack, 'Second', props);

  const host = new iam.Role(stack, 'Host', {
    assumedBy: new iam.ServicePrincipal('lambda.amazonaws.com'),
  });
  const worker = new iam.Role(stack, 'Worker', {
    assumedBy: new iam.ServicePrincipal('ecs-tasks.amazonaws.com'),
  });
  first.grantManageConnections(host);
  first.grantUseConnection(worker);

  const template = Template.fromStack(stack);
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
  template.hasResourceProperties('AWS::Lambda::Function', {
    PackageType: 'Image',
    Environment: { Variables: { EVENT_BUS_NAME: Match.anyValue(), SERVICE_ROLE: 'events' } },
  });
  template.hasResourceProperties('AWS::Lambda::EventSourceMapping', {
    StartingPosition: 'TRIM_HORIZON',
    FunctionResponseTypes: ['ReportBatchItemFailures'],
    DestinationConfig: { OnFailure: { Destination: Match.anyValue() } },
  });
  template.hasResourceProperties('AWS::CloudWatch::Alarm', {
    MetricName: 'ApproximateNumberOfMessagesVisible',
    Threshold: 1,
  });

  expect(JSON.stringify(template.toJSON())).toContain('glowing-telegram/youtube-connections:test-tag');

  const policies = Object.values(template.findResources('AWS::IAM::Policy'));
  const grantsFor = (role: iam.Role) => {
    const roleRef = stack.resolve(role.roleName);
    return policies
      .filter((policy: any) => (policy.Properties.Roles || []).some(
        (ref: any) => JSON.stringify(ref) === JSON.stringify(roleRef),
      ))
      .flatMap((policy: any) => policy.Properties.PolicyDocument.Statement);
  };
  const managementArn = stack.resolve(first.managementFunction.functionArn);
  const credentialsArn = stack.resolve(first.credentialsFunction.functionArn);
  const hostGrants = grantsFor(host);
  const workerGrants = grantsFor(worker);
  expect(hostGrants).toHaveLength(1);
  expect(workerGrants).toHaveLength(1);
  expect(hostGrants[0].Action).toBe('lambda:InvokeFunction');
  expect(workerGrants[0].Action).toBe('lambda:InvokeFunction');
  expect(hostGrants[0].Resource).toContainEqual(managementArn);
  expect(hostGrants[0].Resource).not.toContainEqual(credentialsArn);
  expect(workerGrants[0].Resource).toContainEqual(credentialsArn);
  expect(workerGrants[0].Resource).not.toContainEqual(managementArn);
});
