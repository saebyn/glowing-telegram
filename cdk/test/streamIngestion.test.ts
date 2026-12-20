import * as cdk from 'aws-cdk-lib';
import { Match, Template } from 'aws-cdk-lib/assertions';
import * as batch from 'aws-cdk-lib/aws-batch';
import * as cloudfront from 'aws-cdk-lib/aws-cloudfront';
import * as origins from 'aws-cdk-lib/aws-cloudfront-origins';
import * as dynamodb from 'aws-cdk-lib/aws-dynamodb';
import * as s3 from 'aws-cdk-lib/aws-s3';
import * as secretsmanager from 'aws-cdk-lib/aws-secretsmanager';
import { createIngestionState } from '../lib/appStack';
import AudioTranscriberJobConstruct from '../lib/batch/audioTranscriberJob';
import VideoIngestorConstruct from '../lib/batch/videoIngestorJob';
import EmbeddingServiceConstruct from '../lib/batch/embeddingServiceJob';
import RepoStack from '../lib/repoStack';
import StreamIngestionConstruct from '../lib/streamIngestion';
import TaskMonitoringConstruct from '../lib/taskMonitoring';

function synthesizeIngestion(): Template {
  const app = new cdk.App({ context: require('../cdk.json').context });
  const stack = new cdk.Stack(app, 'StreamIngestionTest');
  const table = (id: string, name: string) =>
    dynamodb.Table.fromTableName(stack, id, name);
  const queue = (name: string) => batch.JobQueue.fromJobQueueArn(
    stack,
    `${name}Queue`,
    stack.formatArn({ service: 'batch', resource: 'job-queue', resourceName: name }),
  );
  const metadata = table('Metadata', 'video-metadata');
  const vpc = new cdk.aws_ec2.Vpc(stack, 'Vpc', {
    natGateways: 0,
    subnetConfiguration: [{ name: 'Private', subnetType: cdk.aws_ec2.SubnetType.PRIVATE_WITH_EGRESS }],
  });
  const state = createIngestionState(stack, {
    streamsTable: table('Streams', 'streams'),
    table: metadata, vpc, databaseEndpoint: 'db.internal',
    databaseSecret: new secretsmanager.Secret(stack, 'DatabaseSecret'),
    tagOrDigest: 'test-tag',
  });
  const videoArchive = s3.Bucket.fromBucketName(stack, 'Archive', 'video-archive');
  const outputBucket = s3.Bucket.fromBucketName(stack, 'Output', 'media-output');
  const cpuBatchJobQueue = queue('cpu');
  const openaiSecret = secretsmanager.Secret.fromSecretCompleteArn(stack, 'Openai', stack.formatArn({
      service: 'secretsmanager', resource: 'secret', resourceName: 'openai-AbCdEf',
    }));
  const embedding = new EmbeddingServiceConstruct(stack, 'Embedding', {
    ingestionState: state, openaiSecret, jobQueue: cpuBatchJobQueue, tagOrDigest: 'test-tag',
  });
  const video = new VideoIngestorConstruct(stack, 'Video', {
    videoArchiveBucket: videoArchive,
    outputBucket,
    jobQueue: cpuBatchJobQueue,
    ingestionState: state,
    tagOrDigest: 'test-tag',
  });
  const audio = new AudioTranscriberJobConstruct(stack, 'Audio', {
    outputBucket,
    ingestionState: state,
    tagOrDigest: 'test-tag',
  });

  new StreamIngestionConstruct(stack, 'Ingestion', {
    ingestionState: state,
    taskMonitoring: new TaskMonitoringConstruct(stack, 'Monitoring', {
      tasksTable: table('Tasks', 'ingestion-tasks'),
    }),
    audioTranscriberJob: audio.jobDefinition,
    videoIngesterJob: video.jobDefinition,
    embeddingServiceJob: embedding.jobDefinition,
    cpuBatchJobQueue,
    gpuBatchJobQueue: queue('gpu'),
    videoArchive,
    openaiSecret,
    mediaDistribution: new cloudfront.Distribution(stack, 'Media', {
      defaultBehavior: { origin: new origins.HttpOrigin('media.example.com') },
    }),
    tagOrDigest: 'test-tag',
  });
  return Template.fromStack(stack);
}

function ingestionFunctions(template: Template) {
  const state = template.getResourceId('AWS::Lambda::Function', {
    Properties: { Environment: { Variables: { METADATA_TABLE_NAME: 'video-metadata' } } },
  });
  const summary = template.getResourceId('AWS::Lambda::Function', {
    Properties: { Environment: { Variables: { INGESTION_STATE_FUNCTION_ARN: { 'Fn::GetAtt': [state, 'Arn'] } } } },
  });
  return { state, summary };
}

function statementsFor(template: Template, functionId: string) {
  const functions = template.findResources('AWS::Lambda::Function');
  const roleId = functions[functionId].Properties.Role['Fn::GetAtt'][0];
  return roleStatements(template, roleId);
}

function roleStatements(template: Template, roleId: string) {
  return Object.values(template.findResources('AWS::IAM::Policy'))
    .filter(policy => policy.Properties.Roles.some((role: { Ref: string }) => role.Ref === roleId))
    .flatMap(policy => policy.Properties.PolicyDocument.Statement);
}

test('configures the state Lambda and passes its ARN to the summarizer', () => {
  const template = synthesizeIngestion();
  const { state, summary } = ingestionFunctions(template);
  const functions = template.findResources('AWS::Lambda::Function');

  expect(JSON.stringify(functions[state].Properties.Code))
    .toContain('/glowing-telegram/ingestion-state-lambda:test-tag');
  expect(JSON.stringify(functions[summary].Properties.Code))
    .toContain('/glowing-telegram/summarize-transcription-lambda:test-tag');
  template.hasResourceProperties('AWS::Lambda::Function', {
    PackageType: 'Image',
    Timeout: 60,
    Environment: { Variables: {
      METADATA_TABLE_NAME: 'video-metadata',
      STREAMS_TABLE_NAME: 'streams',
      OPENAI_SECRET_ARN: Match.absent(),
      RUST_LOG: 'info',
    } },
  });
  template.hasResourceProperties('AWS::Lambda::Function', {
    PackageType: 'Image',
    Timeout: 900,
    Environment: { Variables: {
      INGESTION_STATE_FUNCTION_ARN: { 'Fn::GetAtt': [state, 'Arn'] },
      METADATA_TABLE_NAME: Match.absent(),
      OPENAI_SECRET_ARN: Match.anyValue(),
      OPENAI_MODEL: 'gpt-6-luna',
      OPENAI_INSTRUCTIONS: Match.anyValue(),
    } },
  });
});

test('moves DynamoDB access to the state Lambda and scopes the summarizer invoke grant', () => {
  const template = synthesizeIngestion();
  const { state, summary } = ingestionFunctions(template);
  const stateStatements = statementsFor(template, state);
  const summaryStatements = statementsFor(template, summary);
  const stateGrants = JSON.stringify(stateStatements);
  const summaryGrants = JSON.stringify(summaryStatements);

  expect(stateGrants).toContain('dynamodb:GetItem');
  expect(stateGrants).toContain('dynamodb:UpdateItem');
  expect(stateGrants).toContain('table/video-metadata');
  expect(stateGrants).toContain('table/streams');
  expect(stateGrants).toContain('DatabaseSecret');
  expect(stateGrants).not.toContain('openai-AbCdEf');
  expect(summaryGrants).not.toContain('dynamodb:');
  expect(summaryGrants).not.toContain('table/video-metadata');
  expect(summaryGrants).toContain('secretsmanager:GetSecretValue');
  const invokeStatements = summaryStatements.filter(statement =>
    [statement.Action].flat().includes('lambda:InvokeFunction'));
  expect(invokeStatements).toHaveLength(1);
  expect([invokeStatements[0].Resource].flat()).toContainEqual({
    'Fn::GetAtt': [state, 'Arn'],
  });
  for (const resource of [invokeStatements[0].Resource].flat()) {
    expect(JSON.stringify(resource)).toContain(state);
  }
});

test('routes workflow persistence through the adapter and preserves worker inputs', () => {
  const template = synthesizeIngestion();
  const { state } = ingestionFunctions(template);
  const machines = template.findResources('AWS::StepFunctions::StateMachine');
  const definitionString = Object.values(machines)[0].Properties.DefinitionString;
  const machine = Object.values(machines)[0].Properties;
  const grants = roleStatements(template, machine.RoleArn['Fn::GetAtt'][0]);
  expect(JSON.stringify(grants)).not.toContain('dynamodb:');
  const invokes = grants.filter(s => [s.Action].flat().includes('lambda:InvokeFunction'));
  expect(JSON.stringify(invokes)).toContain(state);
  expect(JSON.stringify(definitionString)).not.toMatch(/dynamodb/i);
  const definition = JSON.parse(definitionString['Fn::Join'][1]
    .map((part: unknown) => typeof part === 'string' ? part : JSON.stringify(part).includes(state) ? 'adapter' : 'resource-token')
    .join(''));
  const states = definition.States;
  const recordingId = 'States.ArrayGetItem($.videoKeys, $.iterator.index)';
  const parallel = states['Ingest all videos'].ItemProcessor.States;
  const source = states['Get stream ingestion source'];
  const info = states['Get recording ingestion info'];
  const count = states['Set recording count'];
  const association = parallel['Associate recording'];
  const position = states['Set recording start time'];
  for (const call of [source, info, count, association, position]) {
    expect(call.Parameters.FunctionName).toBe('adapter');
  }
  for (const write of [count, association, position]) expect(write.ResultPath).toBeNull();
  expect(source.Parameters.Payload).toEqual({
    operation: 'get_stream_ingestion_source', 'stream_id.$': '$.stream_id',
  });
  expect(source.ResultSelector).toEqual({ 'prefix.$': '$.Payload.source.prefix' });
  expect(states['List video objects'].Parameters['Prefix.$']).toBe('$.source.prefix');
  expect(count.Parameters.Payload).toEqual({
    operation: 'set_recording_count', 'stream_id.$': '$.stream_id', 'count.$': '$.count',
  });
  expect(count.Next).toBe('Ingest all videos');
  expect(parallel['Ingest Video'].Next).toBe('Associate recording');
  expect(association.Parameters.Payload).toEqual({
    operation: 'associate_recording', 'stream_id.$': '$.stream_id', 'recording_id.$': '$.key',
  });
  expect(info.Parameters.Payload).toEqual({
    operation: 'get_recording_ingestion_info', 'recording_id.$': recordingId,
  });
  expect(info.ResultPath).toBe('$.recording');
  expect(info.ResultSelector).toEqual({
    'audio_key.$': '$.Payload.info.audio_key', 'duration.$': '$.Payload.info.duration',
  });
  expect(info.Next).toBe('Set recording start time');
  expect(position.Parameters.Payload).toEqual({
    operation: 'set_recording_start_time', 'recording_id.$': recordingId,
    'start_time.$': '$.iterator.start_time',
  });
  expect(position.Next).toBe('Transcribe Audio to Text');
  const audio = states[position.Next];
  expect(audio.Parameters.Parameters).toEqual({
    'input_key.$': '$.recording.audio_key', 'item_key.$': recordingId,
    language: 'en', 'initial_prompt.$': '$.context.transcription',
  });
  expect(audio.Next).toBe('Summarize Transcription');
  expect(states['Generate Embeddings'].Parameters.Parameters).toEqual({ 'video_key.$': recordingId });
  expect(states['Increment index'].Parameters['start_time.$'])
    .toBe('States.MathAdd($.iterator.start_time, $.recording.duration)');
  const task = states['Summarize Transcription'];
  expect(task.Parameters.Payload).toEqual({
    'input_key.$': recordingId,
    'transcription_context.$': '$.context.transcription',
    'summarization_context.$': '$.context.summarization',
  });
  expect(task.ResultSelector).toEqual({
    'summarization.$': '$.Payload.summarization_context',
    'transcription.$': '$.Payload.transcription_context',
  });
  expect(task.ResultPath).toBe('$.context');
});

test('provisions the ingestion state image repository through the existing RepoStack', () => {
  const app = new cdk.App();
  const dependencies = new cdk.Stack(app, 'Dependencies');
  const stack = new RepoStack(app, 'Repos', {
    frontendAssetBucket: new s3.Bucket(dependencies, 'Frontend'),
    environmentName: 'unit-testing',
    githubOwner: 'saebyn',
  });
  Template.fromStack(stack).hasResourceProperties('AWS::ECR::Repository', {
    RepositoryName: 'glowing-telegram/ingestion-state-lambda',
  });
});

test.each(['audio-transcription', 'video-ingestor'])('%s invokes the shared state function and retains direct media access', image => {
  const template = synthesizeIngestion();
  const { state } = ingestionFunctions(template);
  const container = Object.values(template.findResources('AWS::Batch::JobDefinition'))
    .map(job => job.Properties.ContainerProperties)
    .find(props => JSON.stringify(props.Image).includes(`/glowing-telegram/${image}:test-tag`));
  const arn = { 'Fn::GetAtt': [state, 'Arn'] };
  expect(container.Environment).toContainEqual({ Name: 'INGESTION_STATE_FUNCTION_ARN', Value: arn });
  expect(container.Environment).not.toContainEqual(expect.objectContaining({ Name: 'DYNAMODB_TABLE' }));
  const grants = roleStatements(template, container.JobRoleArn['Fn::GetAtt'][0]);
  const invoke = grants.filter(s => [s.Action].flat().includes('lambda:InvokeFunction'));
  expect(invoke).toHaveLength(1);
  expect([invoke[0].Resource].flat()).toContainEqual(arn);
  for (const resource of [invoke[0].Resource].flat()) {
    expect(JSON.stringify(resource)).toContain(state);
  }
  expect(JSON.stringify(grants)).toContain('s3:GetObject');
  if (image === 'video-ingestor') {
    expect(JSON.stringify(grants)).toContain('s3:PutObject');
    expect(JSON.stringify(grants)).toContain('video-archive');
    expect(JSON.stringify(grants)).toContain('media-output');
  } else {
    expect(JSON.stringify(grants)).not.toContain('s3:PutObject');
  }
  expect(JSON.stringify(grants)).not.toContain('dynamodb:');
});

test('only the state adapter has database access for embedding generation', () => {
  const template = synthesizeIngestion();
  const { state } = ingestionFunctions(template);
  const fn = template.findResources('AWS::Lambda::Function')[state].Properties;
  expect(fn.VpcConfig.SubnetIds.length).toBeGreaterThan(0);
  expect(fn.Environment.Variables.DATABASE_ENDPOINT).toBe('db.internal');
  template.hasResourceProperties('AWS::EC2::VPCEndpoint', {
    VpcEndpointType: 'Gateway', RouteTableIds: Match.anyValue(),
  });
  const container = Object.values(template.findResources('AWS::Batch::JobDefinition'))
    .map(job => job.Properties.ContainerProperties)
    .find(props => JSON.stringify(props.Image).includes('/glowing-telegram/embedding-service:test-tag'));
  expect(container.Command).toEqual(['process', 'Ref::video_key']);
  expect(container.Environment).toContainEqual({
    Name: 'INGESTION_STATE_FUNCTION_ARN', Value: { 'Fn::GetAtt': [state, 'Arn'] },
  });
  expect(JSON.stringify(container.Environment)).not.toMatch(/DATABASE_|DYNAMODB_TABLE/);
  const grants = roleStatements(template, container.JobRoleArn['Fn::GetAtt'][0]);
  expect(JSON.stringify(grants)).not.toMatch(/dynamodb:|rds-db:|DatabaseSecret/);
  expect(JSON.stringify(grants)).toContain('openai-AbCdEf');
  const invoke = grants.filter(s => [s.Action].flat().includes('lambda:InvokeFunction'));
  expect(invoke).toHaveLength(1);
  expect([invoke[0].Resource].flat()).toContainEqual({ 'Fn::GetAtt': [state, 'Arn'] });
});
