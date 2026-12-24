import { strict as assert } from 'node:assert';
import { Construct } from 'constructs';
import { App, Stack } from 'aws-cdk-lib';
import { Template } from 'aws-cdk-lib/assertions';
import { JobQueue } from 'aws-cdk-lib/aws-batch';
import { EventBus } from 'aws-cdk-lib/aws-events';
import { Function } from 'aws-cdk-lib/aws-lambda';
import { Bucket } from 'aws-cdk-lib/aws-s3';
import { Secret } from 'aws-cdk-lib/aws-secretsmanager';
import { StreamIngestionPipeline, ingestionImagesFromRelease } from '@saebyn/glowing-telegram-cdk-constructs';

export function checkIngestion(app: App) {
  const stack = new Stack(app, 'IngestionConsumer');
  const queue = (name: string) => JobQueue.fromJobQueueArn(stack, name, stack.formatArn({
    service: 'batch', resource: 'job-queue', resourceName: name,
  }));
  const props = {
    originalsBucket: new Bucket(stack, 'Originals'),
    mediaBucket: new Bucket(stack, 'Media'),
    ingestionState: Function.fromFunctionName(stack, 'State', 'host-state'),
    openaiSecret: new Secret(stack, 'Secret'),
    cpuJobQueue: queue('cpu'),
    gpuJobQueue: queue('gpu'),
    images: ingestionImagesFromRelease(stack, { repositoryPrefix: 'example', version: 'v1' }),
  };
  const first = new StreamIngestionPipeline(stack, 'First', props);
  const second = new StreamIngestionPipeline(stack, 'Second', {
    ...props,
    outputLayout: 'recording-first',
    images: {
      ...ingestionImagesFromRelease(new Construct(stack, 'PlaylistImages'), {
        repositoryPrefix: 'example', version: 'v1', includeStreamPlaylist: true,
      }),
      videoIngestor: { ...props.images.videoIngestor, tagOrDigest: 'v2' },
    },
    eventBus: new EventBus(stack, 'CustomBus'),
    transcription: { language: 'fr' },
    summarization: { model: 'custom-model', instructions: 'Highlight decisions' },
  });
  assert.notEqual(first.stateMachine, second.stateMachine);
  const template = Template.fromStack(stack);
  template.resourceCountIs('AWS::StepFunctions::StateMachine', 2);
  template.resourceCountIs('AWS::Batch::JobDefinition', 6);
  template.resourceCountIs('AWS::Batch::JobQueue', 0);
  template.hasResourceProperties('AWS::Lambda::Function', {
    Environment: { Variables: { OPENAI_INSTRUCTIONS: 'Highlight decisions', OPENAI_MODEL: 'custom-model' } },
  });
  template.hasResourceProperties('AWS::Events::Rule', {
    EventPattern: { source: ['aws.states'], detail: { status: ['SUCCEEDED', 'FAILED', 'TIMED_OUT', 'ABORTED'] } },
  });
  const generators = Object.values(template.findResources('AWS::Lambda::Function'))
    .filter(fn => fn.Properties.Environment?.Variables.MEDIA_BUCKET);
  assert.equal(generators.length, 1);
  const generator = generators[0].Properties;
  assert.match(JSON.stringify(generator.Code), /generate-stream-playlist-lambda:v1/);
  const role = generator.Role['Fn::GetAtt'][0];
  const grants = JSON.stringify(Object.values(template.findResources('AWS::IAM::Policy'))
    .filter(policy => policy.Properties.Roles.some((r: { Ref: string }) => r.Ref === role)));
  for (const action of ['lambda:InvokeFunction', 's3:GetObject', 's3:PutObject', '*.m3u8']) {
    assert.ok(grants.includes(action), action);
  }
  assert.doesNotMatch(grants, /Originals|s3:Delete|secretsmanager:|dynamodb:/);
  const workflows = Object.values(template.findResources('AWS::StepFunctions::StateMachine'))
    .map(resource => JSON.parse(resource.Properties.DefinitionString['Fn::Join'][1]
      .map((part: unknown) => typeof part === 'string' ? part : 'token').join('')).States);
  const enabled = workflows.find(states => states['Generate stream playlist']);
  const disabled = workflows.find(states => !states['Generate stream playlist']);
  for (const states of [enabled, disabled]) {
    assert.equal(states['Ingest all videos'].Next, 'Loop over Videos');
    assert.equal(states.IngestionMediaReady.Next, 'Loop over audio');
  }
  assert.equal(disabled['Loop over Videos'].Default, 'IngestionMediaReady');
  const choice = enabled[enabled['Loop over Videos'].Default];
  assert.equal(choice.Default, 'IngestionMediaReady');
  assert.equal(choice.Choices[0].Next, 'Generate stream playlist');
  const task = enabled['Generate stream playlist'];
  assert.equal(enabled[task.Next].Parameters.Entries[0].Detail['stream_playlist_key.$'], '$.stream_playlist_key');
  assert.equal(task.Output, '{% $states.input %}');
  assert.deepEqual(task.Arguments.Payload, {
    recording_ids: '{% [$states.input.recordings.recording_id] %}',
    stream_playlist_key: '{% $states.input.stream_playlist_key %}',
  });
  const jobs = Object.values(template.findResources('AWS::Batch::JobDefinition'));
  const withLayout = jobs.filter(job => job.Properties.ContainerProperties.Environment
    .some((entry: { Name: string }) => entry.Name === 'OUTPUT_LAYOUT'));
  assert.equal(withLayout.length, 1);
  const video = withLayout[0].Properties.ContainerProperties;
  assert.match(JSON.stringify(video.Image), /video-ingestor:v2/);
  assert.ok(video.Environment.some((entry: { Name: string; Value: string }) =>
    entry.Name === 'OUTPUT_LAYOUT' && entry.Value === 'recording-first'));
  const audio = jobs.filter(job => JSON.stringify(job).includes('audio-transcription:v1'));
  assert.equal(audio.length, 2);
  for (const job of audio) assert.equal(job.Properties.RetryStrategy.Attempts, 2);
  const text = JSON.stringify(template.toJSON());
  assert.doesNotMatch(text, /cloudfront:|dynamodb:|20-minute/i);
}
