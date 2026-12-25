import jsonata = require('jsonata');
import { ingestionImagesFromRelease, StreamIngestionPipeline, type StreamIngestionInput } from '@saebyn/glowing-telegram-cdk-constructs';
import * as cdk from 'aws-cdk-lib';
import { Match, Template } from 'aws-cdk-lib/assertions';
import * as batch from 'aws-cdk-lib/aws-batch';
import * as cloudfront from 'aws-cdk-lib/aws-cloudfront';
import * as origins from 'aws-cdk-lib/aws-cloudfront-origins';
import * as dynamodb from 'aws-cdk-lib/aws-dynamodb';
import * as s3 from 'aws-cdk-lib/aws-s3';
import * as secretsmanager from 'aws-cdk-lib/aws-secretsmanager';
import { createIngestionState } from '../lib/appStack';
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
  new StreamIngestionConstruct(stack, 'Ingestion', {
    ingestionState: state,
    taskMonitoring: new TaskMonitoringConstruct(stack, 'Monitoring', {
      tasksTable: table('Tasks', 'ingestion-tasks'),
    }),
    mediaBucket: outputBucket,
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

function workflows() {
  const template = synthesizeIngestion();
  const { state } = ingestionFunctions(template);
  const machines = template.findResources('AWS::StepFunctions::StateMachine');
  const definitions = Object.entries(machines).map(([id, { Properties: machine }]) => {
    const grants = roleStatements(template, machine.RoleArn['Fn::GetAtt'][0]);
    const definition = JSON.parse(machine.DefinitionString['Fn::Join'][1]
      .map((part: unknown) => typeof part === 'string' ? part : JSON.stringify(part).includes(state) ? 'adapter' : 'resource-token')
      .join(''));
    expect(JSON.stringify([grants, definition])).not.toMatch(/dynamodb/i);
    expect(JSON.stringify(grants.filter(s => [s.Action].flat().includes('lambda:InvokeFunction')))).toContain(state);
    return { id, grants, states: definition.States };
  });
  expect(definitions).toHaveLength(2);
  const parent = definitions.find(d => d.states['Prepare recordings'])!;
  const child = definitions.find(d => d.states['Initialize processing'])!;
  return { parent, child };
}

function evaluate(expression: string, input: unknown) {
  return jsonata(expression.slice(2, -2)).evaluate({}, { states: { input } });
}

test('GT lists in playback order and waits for the child with only the shared input', async () => {
  const { parent, child } = workflows();
  const start = parent.states['Process recordings'];
  expect(start.Resource).toContain('states:startExecution.sync:2');
  expect(start.Parameters.Input).toEqual({
    'stream_id.$': '$.stream_id', 'recordings.$': '$.recordings',
    'initial_context.$': '$.initial_context', 'speech_track_number.$': '$.speech_track_number',
  });
  expect(JSON.stringify(parent.grants)).toContain(child.id);
  expect(JSON.stringify(parent.grants)).not.toContain('batch:SubmitJob');
  expect(JSON.stringify(child.grants)).not.toContain('s3:ListBucket');
  expect(JSON.stringify(child.grants)).not.toContain('cloudfront:');
  for (const action of ['batch:SubmitJob', 'batch:DescribeJobs', 'batch:TerminateJob', 'events:PutEvents']) {
    expect(JSON.stringify(child.grants)).toContain(action);
  }
  const prepare = parent.states['Prepare recordings'].Output;
  expect(prepare.speech_track_number).toBe(1);
  for (const keys of [['only'], ['z', 'a']]) {
    const input = { listResult: { Contents: keys.map(Key => ({ Key })) } };
    expect(await evaluate(prepare.recordings, input)).toEqual(keys.map(key => ({
      recording_id: key, input_key: key, output_key: key,
    })));
    expect(await evaluate(prepare.count, input)).toBe(keys.length);
  }
});

test('processing validates identifiers and destinations before processing and defaults context', async () => {
  const { child: { states } } = workflows();
  const item = { recording_id: 'id', input_key: 'source', output_key: 'destination' };
  const input: StreamIngestionInput = { stream_id: 's', speech_track_number: 0, recordings: [item] };
  const condition = states['Validate processing input'].Choices[0].Condition;
  expect(await evaluate(condition, input)).toBe(true);
  expect(await evaluate(condition, {
    ...input, recordings: [item, { ...item, recording_id: 'b', output_key: 'b' }],
  })).toBe(true);
  for (const override of [
    { stream_playlist_key: 'stream/index.m3u8' },
    { language: '' }, { summarization_instructions: 4 },
    { initial_context: { transcription: 42 } }, { initial_context: 'invalid' },
    { stream_id: '' }, { speech_track_number: -1 }, { speech_track_number: 0.5 },
    { recordings: [] }, { recordings: [{ ...item, input_key: '' }] },
    { recordings: [item, { ...item, recording_id: 'other' }] },
    { recordings: [item, { ...item, output_key: 'other' }] },
  ]) {
    expect(await evaluate(condition, { ...input, ...override })).toBe(false);
  }
  const init = states['Initialize processing'].Output;
  const context = init.context;
  expect(await evaluate(init.language, input)).toBe('en');
  expect(await evaluate(init.summarization_instructions, input)).toBeNull();
  const override = { ...input, language: 'es', summarization_instructions: 'Focus on decisions' };
  expect(await evaluate(init.language, override)).toBe('es');
  expect(await evaluate(init.summarization_instructions, override)).toBe('Focus on decisions');
  expect(await evaluate(context.transcription, input)).toBe('');
  expect(await evaluate(context.summarization, { ...input, initial_context: { summarization: 'seed' } })).toBe('seed');
});

test('an absent S3 storage class bypasses restore before any string comparison', () => {
  const { child: { states } } = workflows();
  const videos = states['Ingest all videos'].ItemProcessor.States;
  const storageClass = '$.headObject.StorageClass';
  const choice = videos['Check if restore needed'];
  expect(choice.Choices).toEqual([{
    And: [
      { Variable: storageClass, IsPresent: true },
      { Or: [
        { Variable: storageClass, StringEquals: 'GLACIER' },
        { Variable: storageClass, StringEquals: 'DEEP_ARCHIVE' },
      ] },
    ],
    Next: 'Check restore status',
  }]);
  expect(choice.Default).toBe('Object in accessible storage');
  expect(videos[choice.Default].Next).toBe('Ingest Video');
});

test('transcription supplies a nonempty Batch argument even without preceding speech', async () => {
  const { child: { states } } = workflows();
  const audio = states['Transcribe Audio to Text'];
  expect(audio.QueryLanguage).toBe('JSONata');
  const parameters = audio.Arguments.Parameters;
  for (const transcription of ['', 'Earlier speech']) {
    const input = {
      current: { audio_key: 'recordings/r1/audio', item: { recording_id: 'r1' } },
      language: 'fr',
      context: { transcription, summarization: 'summary' },
    };
    const args = Object.fromEntries(await Promise.all(
      Object.entries(parameters).map(async ([key, value]) => [key, await evaluate(value as string, input)]),
    ));
    expect(args).toEqual({
      input_key: 'recordings/r1/audio', item_key: 'r1', language: 'fr',
      initial_prompt: transcription || ' ',
    });
    expect(await evaluate(audio.Output, input)).toEqual(input);
  }
});

test('routes workflow persistence through the adapter and preserves worker inputs', () => {
  const { parent, child: { states } } = workflows();
  const recordingId = '$.current.item.recording_id';
  const map = states['Ingest all videos'];
  expect(map.ItemsPath).toBe('$.recordings');
  expect(map.ItemSelector).toEqual({
    'recording_id.$': '$$.Map.Item.Value.recording_id',
    'input_key.$': '$$.Map.Item.Value.input_key',
    'output_key.$': '$$.Map.Item.Value.output_key',
    'speech_track_number.$': "States.Format('{}', $.speech_track_number)",
    'stream_id.$': '$.stream_id',
  });
  expect(states['Initialize processing'].Next).toBe('IngestionStarted');
  expect(states.IngestionStarted.Next).toBe('Ingest all videos');
  for (const event of ['IngestionStarted', 'IngestionMediaReady']) {
    expect(states[event].Parameters.Entries[0].DetailType).toBe(event);
    expect(states[event].ResultPath).toBeNull();
  }
  expect(states['Loop over audio'].Default).toBe('Processing result');
  expect(states['Processing result'].Parameters).toEqual({
    'stream_id.$': '$.stream_id', 'recording_count.$': '$.count', 'duration.$': '$.iterator.start_time',
  });
  expect(JSON.stringify(states)).not.toMatch(/cloudfront/i);
  expect(map.Next).toBe('Loop over Videos');
  expect(states[map.Next].Default).toBe('IngestionMediaReady');
  const ready = states.IngestionMediaReady;
  expect(ready.Parameters.Entries[0].Detail['duration.$']).toBe('$.iterator.start_time');
  expect(ready.Parameters.Entries[0].Detail['stream_playlist_key.$']).toBeUndefined();
  expect(ready.Next).toBe('Loop over audio');
  expect(states[ready.Next].Choices[0].Next).toBe('Select audio');
  expect(states['Generate Embeddings'].Next).toBe('Next audio');
  expect(states['Next audio'].Next).toBe(ready.Next);
  expect(states['Loop over Videos'].Choices[0].Next).toBe('Select recording');
  expect(states['Select recording'].Parameters['item.$']).toBe('States.ArrayGetItem($.recordings, $.iterator.index)');
  const parallel = states['Ingest all videos'].ItemProcessor.States;
  const source = parent.states['Get stream ingestion source'];
  const info = states['Get recording ingestion info'];
  const count = parent.states['Set recording count'];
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
  expect(parent.states['List video objects'].Parameters['Prefix.$']).toBe('$.source.prefix');
  expect(count.Parameters.Payload).toEqual({
    operation: 'set_recording_count', 'stream_id.$': '$.stream_id', 'count.$': '$.count',
  });
  expect(count.Next).toBe('Process recordings');
  expect(parallel['Check object storage class'].Parameters['Key.$']).toBe('$.input_key');
  expect(parallel['Initiate Glacier restore'].Parameters['Key.$']).toBe('$.input_key');
  expect(parallel['Ingest Video'].Parameters.Parameters).toEqual({
    'recording_id.$': '$.recording_id', 'input_key.$': '$.input_key',
    'output_key.$': '$.output_key', 'speech_track_number.$': '$.speech_track_number',
  });
  expect(parallel['Ingest Video'].Next).toBe('Associate recording');
  expect(association.Parameters.Payload).toEqual({
    operation: 'associate_recording', 'stream_id.$': '$.stream_id', 'recording_id.$': '$.recording_id',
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
  expect(position.Next).toBe('Increment index');
  expect(states['Select audio'].Next).toBe('Transcribe Audio to Text');
  const audio = states['Transcribe Audio to Text'];
  expect(audio.Next).toBe('Summarize Transcription');
  expect(states['Generate Embeddings'].Parameters.Parameters).toEqual({ 'video_key.$': recordingId });
  expect(states['Increment index'].Next).toBe('Loop over Videos');
  const task = states['Summarize Transcription'];
  expect(task.Parameters.Payload).toEqual({
    'input_key.$': recordingId,
    'transcription_context.$': '$.context.transcription',
    'summarization_context.$': '$.context.summarization',
    'summarization_instructions.$': '$.summarization_instructions',
  });
  expect(task.ResultSelector).toEqual({
    'summarization.$': '$.Payload.summarization_context',
    'transcription.$': '$.Payload.transcription_context',
  });
  expect(task.ResultPath).toBe('$.context');
});

test('accumulates fractional seconds across recordings without rounding each duration', async () => {
  const { child: { states } } = workflows();
  const advance = states['Increment index'];
  expect(advance.QueryLanguage).toBe('JSONata');
  const stream = {
    stream_id: 's',
    context: { transcription: 'prompt', summarization: 'summary' },
    recordings: ['a', 'b', 'c', 'd'].map(recording_id => ({ recording_id })),
  };
  let keys: string[] = [];
  let iterator = states['Initialize processing'].Output.iterator;
  const cases = [
    { duration: 1200.4, nextStart: 1200.4 },
    { duration: 1200.4, nextStart: 2400.8 },
    { duration: 0.75, nextStart: 2401.55 },
    { duration: 2, nextStart: 2403.55 },
  ];
  for (const [index, { duration, nextStart }] of cases.entries()) {
    const result = await evaluate(advance.Output, { ...stream, iterator, audio_keys: keys,
      recording: { duration, audio_key: String(index) } });
    expect(result.audio_keys).toEqual([...keys, String(index)]);
    keys = result.audio_keys;
    expect(result).toMatchObject(stream);
    iterator = result.iterator;
    expect(iterator.index).toBe(index + 1);
    expect(iterator.start_time).toBeCloseTo(nextStart, 8);
  }
});

test('provisions the ingestion state image repository through the existing RepoStack', () => {
  const app = new cdk.App();
  const dependencies = new cdk.Stack(app, 'Dependencies');
  const stack = new RepoStack(app, 'Repos', {
    frontendAssetBucket: new s3.Bucket(dependencies, 'Frontend'),
    environmentName: 'unit-testing',
    githubOwner: 'saebyn',
  });
  const template = Template.fromStack(stack);
  template.hasResourceProperties('AWS::ECR::Repository', {
    RepositoryName: 'glowing-telegram/generate-stream-playlist-lambda',
  });
  template.hasResourceProperties('AWS::ECR::Repository', {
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
    expect(container.Environment).not.toContainEqual(expect.objectContaining({ Name: 'OUTPUT_LAYOUT' }));
    expect(container.Command).toEqual(['Ref::recording_id', 'Ref::input_key', 'Ref::output_key', 'Ref::speech_track_number']);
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

test('only the GT media-ready subscriber invalidates the playlist', () => {
  const template = synthesizeIngestion();
  const { child } = workflows();
  template.hasResourceProperties('AWS::Events::Rule', {
    EventPattern: {
      source: ['glowing-telegram.ingestion'],
      'detail-type': ['IngestionMediaReady'],
      detail: { state_machine_arn: [{ Ref: child.id }] },
    },
  });
  const subscriber = template.getResourceId('AWS::Lambda::Function', {
    Properties: { Environment: { Variables: { DISTRIBUTION_ID: Match.anyValue() } } },
  });
  expect(JSON.stringify(statementsFor(template, subscriber))).toContain('cloudfront:CreateInvalidation');
});

test('optional playlist task receives an ordered array even for a single recording', async () => {
  const stack = new cdk.Stack();
  const queue = batch.JobQueue.fromJobQueueArn(stack, 'Queue',
    stack.formatArn({ service: 'batch', resource: 'job-queue', resourceName: 'test' }));
  new StreamIngestionPipeline(stack, 'Pipeline', {
    ingestionState: cdk.aws_lambda.Function.fromFunctionName(stack, 'Adapter', 'state'),
    originalsBucket: new s3.Bucket(stack, 'Originals'),
    mediaBucket: new s3.Bucket(stack, 'Media'),
    cpuJobQueue: queue, gpuJobQueue: queue,
    openaiSecret: new secretsmanager.Secret(stack, 'Secret'),
    images: ingestionImagesFromRelease(stack, {
      repositoryPrefix: 'example', version: 'v1', includeStreamPlaylist: true,
    }),
  });
  const [machine] = Object.values(Template.fromStack(stack).findResources('AWS::StepFunctions::StateMachine'));
  const states = JSON.parse(machine.Properties.DefinitionString['Fn::Join'][1]
    .map((part: unknown) => typeof part === 'string' ? part : 'token').join('')).States;
  const condition = states['Validate processing input'].Choices[0].Condition;
  expect(states['Loop over Videos'].Default).toBe('Stream playlist requested');
  expect(states['Stream playlist requested'].Default).toBe('IngestionMediaReady');
  const published = states[states['Generate stream playlist'].Next];
  expect(published.Parameters.Entries[0].Detail['stream_playlist_key.$']).toBe('$.stream_playlist_key');
  expect(published.Next).toBe('Loop over audio');
  const init = states['Initialize processing'].Output.stream_playlist_key;
  const payload = states['Generate stream playlist'].Arguments.Payload;
  for (const ids of [['b'], ['b', 'a']]) {
    const recordings = ids.map(id => ({ recording_id: id, input_key: id, output_key: id }));
    const base = { stream_id: 's', speech_track_number: 0, recordings };
    expect(await evaluate(condition, base)).toBe(true);
    expect(await evaluate(init, base)).toBeNull();
    expect(await evaluate(condition, { ...base, stream_playlist_key: 'bad.ts' })).toBe(false);
    const input = { ...base, stream_playlist_key: 's/index.m3u8' };
    expect(await evaluate(condition, input)).toBe(true);
    expect(await evaluate(init, input)).toBe(input.stream_playlist_key);
    expect(await evaluate(payload.recording_ids, input)).toEqual(ids);
    expect(await evaluate(payload.stream_playlist_key, input)).toBe(input.stream_playlist_key);
  }
});
