import * as cdk from 'aws-cdk-lib';
import { Template } from 'aws-cdk-lib/assertions';
import AppStack from '../lib/appStack';

test('GT delegates OAuth and upload access through separate connection functions', () => {
  const app = new cdk.App({ context: require('../cdk.json').context });
  const stack = new AppStack(app, 'YouTubeTest', {
    env: { region: 'us-west-2' },
    domainName: 'video.example.com',
    tagOrDigest: 'release-tag',
    environmentName: 'unit-testing',
  });
  const template = Template.fromStack(stack);
  const functionFor = (role: string) => template.getResourceId('AWS::Lambda::Function', {
    Properties: { Environment: { Variables: { SERVICE_ROLE: role } } },
  });
  const management = functionFor('management');
  const credentials = functionFor('credentials');
  const functions = template.findResources('AWS::Lambda::Function');
  expect(functions[management].Properties.Environment.Variables.REDIRECT_URI)
    .toBe('https://video.example.com/youtube/callback');
  expect(JSON.stringify(functions[management].Properties.Code))
    .toContain('/glowing-telegram/youtube-connections:release-tag');

  const statements = (roleId: string) => Object.values(template.findResources('AWS::IAM::Policy'))
    .filter(policy => policy.Properties.Roles.some((role: { Ref: string }) => role.Ref === roleId))
    .flatMap(policy => policy.Properties.PolicyDocument.Statement);
  const callers = Object.values(functions).filter(fn =>
    fn.Properties.Environment?.Variables?.YOUTUBE_MANAGEMENT_FUNCTION);
  expect(callers).toHaveLength(2);
  for (const { Properties } of callers) {
    expect(Properties.Environment.Variables.YOUTUBE_MANAGEMENT_FUNCTION).toEqual({ Ref: management });
    const grants = JSON.stringify(statements(Properties.Role['Fn::GetAtt'][0]));
    expect(grants).toContain(management);
    expect(grants).not.toContain(credentials);
    expect(grants).not.toMatch(/secretsmanager:|kms:Decrypt/);
  }
  const jobs = Object.values(template.findResources('AWS::Batch::JobDefinition'));
  const job = jobs.find(j => JSON.stringify(j.Properties.ContainerProperties.Image)
    .includes('/glowing-telegram/upload-video:release-tag'))!.Properties.ContainerProperties;
  expect(job.Command).toEqual(['Ref::episode_id']);
  expect(job.Environment).toContainEqual({ Name: 'EPISODE_TABLE_NAME', Value: expect.anything() });
  expect(JSON.stringify(jobs)).not.toContain('--pipeline');
  expect(job.Environment).toContainEqual({ Name: 'YOUTUBE_CREDENTIALS_FUNCTION', Value: { Ref: credentials } });
  const grants = JSON.stringify(statements(job.JobRoleArn['Fn::GetAtt'][0]));
  expect(grants).toContain(credentials);
  expect(grants).not.toContain(management);
  expect(grants).not.toMatch(/secretsmanager:|kms:Decrypt/);
  expect(JSON.stringify(template.toJSON())).not.toMatch(/gt\/youtube\/user|YOUTUBE_SECRET_ARN/);
});
