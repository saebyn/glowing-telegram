import * as cdk from 'aws-cdk-lib';
import { Construct } from 'constructs';

import * as events from 'aws-cdk-lib/aws-events';
import * as event_targets from 'aws-cdk-lib/aws-events-targets';
import * as logs from 'aws-cdk-lib/aws-logs';
import type * as batch from 'aws-cdk-lib/aws-batch';
import type * as s3 from 'aws-cdk-lib/aws-s3';
import * as lambda from 'aws-cdk-lib/aws-lambda';
import type * as secretsmanager from 'aws-cdk-lib/aws-secretsmanager';
import * as stepfunctions from 'aws-cdk-lib/aws-stepfunctions';
import * as tasks from 'aws-cdk-lib/aws-stepfunctions-tasks';
import * as ecr from 'aws-cdk-lib/aws-ecr';
import AudioTranscriberJob from './audioTranscriberJob';
import VideoIngestorJob from './videoIngestorJob';
import EmbeddingServiceJob from './embeddingServiceJob';

/** One source in playback order. Keys are relative to the configured buckets. */
export interface IngestionRecording {
  /** Stable host identifier used by the ingestion state adapter. */
  recording_id: string;
  input_key: string;
  /** Host-chosen base key, relative to the media bucket. See outputLayout. */
  output_key: string;
}

export interface IngestionContext {
  transcription?: string;
  summarization?: string;
}

/** Direct input to the processing state machine, after host discovery. */
export interface StreamIngestionInput {
  stream_id: string;
  /** Nonempty. Recording IDs and output keys must each be unique. */
  recordings: IngestionRecording[];
  /** Zero-based FFmpeg audio index shared by all recordings. */
  speech_track_number: number;
  /** Optional combined HLS manifest destination in the media bucket. */
  stream_playlist_key?: string;
  initial_context?: IngestionContext;
  language?: string;
  summarization_instructions?: string;
}

export interface StreamIngestionOutput {
  stream_id: string;
  recording_count: number;
  /** Cumulative duration in seconds, including fractions. */
  duration: number;
}

export interface IngestionImage {
  readonly repository: ecr.IRepository;
  readonly tagOrDigest: string;
}

export interface IngestionWorkerImages {
  readonly videoIngestor: IngestionImage;
  readonly audioTranscriber: IngestionImage;
  readonly embeddingService: IngestionImage;
  readonly summarizeTranscription: IngestionImage;
  readonly generateStreamPlaylist?: IngestionImage;
}

export function ingestionImagesFromRelease(
  scope: Construct,
  options: { repositoryPrefix: string; version: string; includeStreamPlaylist?: boolean },
): IngestionWorkerImages {
  const image = (name: string): IngestionImage => ({
    repository: ecr.Repository.fromRepositoryName(scope, name, `${options.repositoryPrefix}/${name}`),
    tagOrDigest: options.version,
  });
  return {
    videoIngestor: image('video-ingestor'),
    audioTranscriber: image('audio-transcription'),
    embeddingService: image('embedding-service'),
    summarizeTranscription: image('summarize-transcription-lambda'),
    ...(options.includeStreamPlaylist && {
      generateStreamPlaylist: image('generate-stream-playlist-lambda'),
    }),
  };
}

export interface StreamIngestionPipelineProps {
  readonly ingestionState: lambda.IFunction;
  readonly originalsBucket: s3.IBucket;
  readonly mediaBucket: s3.IBucket;
  /** Place media categories before (default) or after each recording's output_key. */
  readonly outputLayout?: 'media-first' | 'recording-first';
  readonly cpuJobQueue: batch.IJobQueue;
  readonly gpuJobQueue: batch.IJobQueue;
  readonly openaiSecret: secretsmanager.ISecret;
  readonly images: IngestionWorkerImages;
  readonly transcription?: { language?: string };
  readonly summarization?: { model?: string; instructions?: string };
  readonly eventBus?: events.IEventBus;
}

const source = 'glowing-telegram.ingestion';

export class StreamIngestionPipeline extends Construct {
  readonly stateMachine: stepfunctions.StateMachine;
  private readonly ingestionState: lambda.IFunction;
  private readonly audioTranscriberJob: batch.IJobDefinition;
  private readonly videoIngesterJob: batch.IJobDefinition;
  private readonly embeddingServiceJob: batch.IJobDefinition;

  constructor(scope: Construct, id: string, props: StreamIngestionPipelineProps) {
    super(scope, id);
    this.ingestionState = props.ingestionState;
    const { ingestionState, images, openaiSecret, mediaBucket } = props;
    for (const image of Object.values(images)) {
      if (image && !image.tagOrDigest?.trim()) throw new Error('Each ingestion image requires a tag or digest');
    }
    this.audioTranscriberJob = new AudioTranscriberJob(this, 'Audio', {
      ingestionState, outputBucket: mediaBucket, image: images.audioTranscriber,
    }).jobDefinition;
    this.videoIngesterJob = new VideoIngestorJob(this, 'Video', {
      ingestionState, outputBucket: mediaBucket, videoArchiveBucket: props.originalsBucket,
      image: images.videoIngestor, outputLayout: props.outputLayout,
    }).jobDefinition;
    this.embeddingServiceJob = new EmbeddingServiceJob(this, 'Embeddings', {
      ingestionState, openaiSecret, image: images.embeddingService,
    }).jobDefinition;

    const { repository, tagOrDigest } = images.summarizeTranscription;
    const summarize = new lambda.DockerImageFunction(this, 'SummarizeTranscription', {
      code: lambda.DockerImageCode.fromEcr(repository, { tagOrDigest }),
      timeout: cdk.Duration.minutes(15),
      loggingFormat: lambda.LoggingFormat.JSON,
      tracing: lambda.Tracing.ACTIVE,
      logGroup: new logs.LogGroup(this, 'SummaryLogs', {
        retention: logs.RetentionDays.ONE_WEEK,
        removalPolicy: cdk.RemovalPolicy.DESTROY,
      }),
      environment: {
        RUST_LOG: 'info',
        OPENAI_SECRET_ARN: openaiSecret.secretArn,
        INGESTION_STATE_FUNCTION_ARN: ingestionState.functionArn,
        OPENAI_MODEL: props.summarization?.model ?? 'gpt-6-luna',
        OPENAI_INSTRUCTIONS: props.summarization?.instructions ??
          'Summarize this recording in detail. Use the preceding context for continuity. Include key topics, decisions, highlights and their timestamps.',
      },
    });
    ingestionState.grantInvoke(summarize);
    openaiSecret.grantRead(summarize);

    this.stateMachine = new stepfunctions.StateMachine(this, 'RecordingProcessing', {
      tracingEnabled: true,
      stateMachineType: stepfunctions.StateMachineType.STANDARD,
      definitionBody: this.processingWorkflow(props, summarize),
      logs: {
        destination: new logs.LogGroup(this, 'ProcessingLogs', {
          retention: logs.RetentionDays.ONE_WEEK,
          removalPolicy: cdk.RemovalPolicy.DESTROY,
        }),
        level: stepfunctions.LogLevel.ERROR,
        includeExecutionData: false,
      },
    });

    // BatchSubmitJob supplies submission and EventBridge grants. The .sync
    // integration also needs to poll jobs and cancel them on execution abort.
    this.stateMachine.addToRolePolicy(new cdk.aws_iam.PolicyStatement({
      actions: ['batch:DescribeJobs', 'batch:TerminateJob'],
      resources: ['*'],
    }));

    // A stopped or timed-out execution cannot publish its own terminal event.
    const bus = props.eventBus ?? events.EventBus.fromEventBusName(this, 'DefaultBus', 'default');
    const reporter = new lambda.Function(this, 'ReportOutcome', {
      runtime: lambda.Runtime.PYTHON_3_13,
      handler: 'index.handler',
      timeout: cdk.Duration.seconds(30),
      environment: { BUS: bus.eventBusArn, SOURCE: source },
      code: lambda.Code.fromInline(`
import boto3
import json
import os

def handler(event, context):
    status = event['detail']
    success = status['status'] == 'SUCCEEDED'
    key = 'output' if success else 'input'
    data = status.get(key)
    if not data:
        data = boto3.client('stepfunctions').describe_execution(
            executionArn=status['executionArn'])[key]
    value = json.loads(data)
    detail = {
        'version': 1,
        'execution_arn': status['executionArn'],
        'state_machine_arn': status['stateMachineArn'],
    }
    if success:
        detail.update({k: value[k] for k in ('stream_id', 'recording_count', 'duration')})
    else:
        detail['status'] = status['status']
        if isinstance(value, dict) and isinstance(value.get('stream_id'), str):
            detail['stream_id'] = value['stream_id']
    result = boto3.client('events').put_events(Entries=[{
        'EventBusName': os.environ['BUS'],
        'Source': os.environ['SOURCE'],
        'DetailType': 'IngestionCompleted' if success else 'IngestionFailed',
        'Detail': json.dumps(detail),
    }])
    if result['FailedEntryCount']:
        raise RuntimeError('Could not publish ingestion outcome')
`),
    });
    bus.grantPutEventsTo(reporter);
    this.stateMachine.grantExecution(reporter, 'states:DescribeExecution');
    new events.Rule(this, 'TerminalStatus', {
      eventPattern: {
        source: ['aws.states'],
        detailType: ['Step Functions Execution Status Change'],
        detail: { stateMachineArn: [this.stateMachine.stateMachineArn], status: ['SUCCEEDED', 'FAILED', 'TIMED_OUT', 'ABORTED'] },
      },
      targets: [new event_targets.LambdaFunction(reporter)],
    });
  }

  private notify(detailType: 'IngestionStarted' | 'IngestionMediaReady', eventBus?: events.IEventBus, withPlaylist = false) {
    return new tasks.EventBridgePutEvents(this, withPlaylist ? 'Media ready with playlist' : detailType, {
      entries: [{
        source, detailType, eventBus,
        detail: stepfunctions.TaskInput.fromObject({
          version: 1,
          'execution_arn.$': '$$.Execution.Id',
          'state_machine_arn.$': '$$.StateMachine.Id',
          'stream_id.$': '$.stream_id',
          ...(detailType === 'IngestionMediaReady' ? { 'duration.$': '$.iterator.start_time' } : {}),
          ...(withPlaylist ? { 'stream_playlist_key.$': '$.stream_playlist_key' } : {}),
          'recording_count.$': '$.count',
        }),
      }],
      resultPath: stepfunctions.JsonPath.DISCARD,
    }).addRetry({ maxAttempts: 3 });
  }

  private stateTask(
    name: string,
    operation: string,
    fields: Record<string, string>,
    resultPath = stepfunctions.JsonPath.DISCARD,
    resultSelector?: Record<string, string>,
  ) {
    return new tasks.LambdaInvoke(this, name, {
      lambdaFunction: this.ingestionState,
      payload: stepfunctions.TaskInput.fromObject({ operation, ...fields }),
      resultPath,
      resultSelector,
    });
  }

  private processingWorkflow(
    props: StreamIngestionPipelineProps,
    summarizeTranscription: lambda.IFunction,
  ): stepfunctions.DefinitionBody {
    const playlist = props.images.generateStreamPlaylist;
    const playlistCheck = playlist
      ? "($not($exists($in.stream_playlist_key)) or ($type($in.stream_playlist_key) = 'string' and $contains($in.stream_playlist_key, /[.]m3u8$/)))"
      : '$not($exists($in.stream_playlist_key))';
    const validate = stepfunctions.Choice.jsonata(this, 'Validate processing input');
    const valid = stepfunctions.Condition.jsonata(`{% (
      $in := $states.input;
      $items := $in.recordings;
      $nonempty := function($v) { $type($v) = 'string' and $v != '' };
      $track := $in.speech_track_number;
      $context := $in.initial_context;
      $optionalText := function($v) { $not($exists($v)) or $type($v) = 'string' };
      ${playlistCheck} and $nonempty($in.stream_id) and $type($items) = 'array' and $count($items) > 0
        and ($not($exists($context)) or $type($context) = 'object')
        and ($not($exists($in.language)) or $nonempty($in.language))
        and ($not($exists($in.summarization_instructions)) or $nonempty($in.summarization_instructions))
        and $optionalText($context.transcription) and $optionalText($context.summarization)
        and $type($track) = 'number' and $track >= 0 and $track <= 4294967295 and $floor($track) = $track
        and $count($items[$nonempty(recording_id) and $nonempty(input_key) and $nonempty(output_key)]) = $count($items)
        and $count($distinct($items.recording_id)) = $count($items)
        and $count($distinct($items.output_key)) = $count($items)
    ) %}`);
    const initialize = stepfunctions.Pass.jsonata(this, 'Initialize processing', {
      outputs: {
        stream_id: '{% $states.input.stream_id %}',
        recordings: '{% $states.input.recordings %}',
        ...(playlist && {
          stream_playlist_key: '{% $exists($states.input.stream_playlist_key) ? $states.input.stream_playlist_key : null %}',
        }),
        speech_track_number: '{% $states.input.speech_track_number %}',
        count: '{% $count($states.input.recordings) %}',
        language: `{% $states.input.language ? $states.input.language : ${JSON.stringify(props.transcription?.language ?? 'en')} %}`,
        summarization_instructions: '{% $states.input.summarization_instructions ? $states.input.summarization_instructions : null %}',
        audio_keys: [],
        audio_index: 0,
        iterator: { index: 0, start_time: 0 },
        context: {
          transcription: `{% $states.input.initial_context.transcription ? $states.input.initial_context.transcription : '' %}`,
          summarization: `{% $states.input.initial_context.summarization ? $states.input.initial_context.summarization : '' %}`,
        },
      },
    });
    const selectRecording = new stepfunctions.Pass(this, 'Select recording', {
      parameters: { 'item.$': 'States.ArrayGetItem($.recordings, $.iterator.index)' },
      resultPath: '$.current',
    });
    const recordingId = '$.current.item.recording_id';
    const getRecordingInfo = this.stateTask(
      'Get recording ingestion info',
      'get_recording_ingestion_info',
      { 'recording_id.$': recordingId },
      '$.recording',
      {
        'audio_key.$': '$.Payload.info.audio_key',
        'duration.$': '$.Payload.info.duration',
      },
    );

    const setStartTime = this.stateTask('Set recording start time', 'set_recording_start_time', {
      'recording_id.$': recordingId,
      'start_time.$': '$.iterator.start_time',
    });

    const loopOverVideos = new stepfunctions.Choice(this, 'Loop over Videos')
      .when(
        stepfunctions.Condition.numberLessThanJsonPath(
          '$.iterator.index',
          '$.count',
        ),
        selectRecording,
      );

    const selectAudio = new stepfunctions.Pass(this, 'Select audio', {
      parameters: {
        'item.$': 'States.ArrayGetItem($.recordings, $.audio_index)',
        'audio_key.$': 'States.ArrayGetItem($.audio_keys, $.audio_index)',
      },
      resultPath: '$.current',
    });
    const loopAudio = new stepfunctions.Choice(this, 'Loop over audio')
      .when(stepfunctions.Condition.numberLessThanJsonPath('$.audio_index', '$.count'), selectAudio)
      .otherwise(new stepfunctions.Pass(this, 'Processing result', {
        parameters: {
          'stream_id.$': '$.stream_id',
          'recording_count.$': '$.count',
          'duration.$': '$.iterator.start_time',
        },
      }));

    const summarizeTranscriptionTask = new tasks.LambdaInvoke(
      this,
      'Summarize Transcription',
      {
        comment: 'Invoke the summarizeTranscription Lambda',
        lambdaFunction: summarizeTranscription,
        payload: stepfunctions.TaskInput.fromObject({
          'input_key.$': recordingId,
          transcription_context: stepfunctions.JsonPath.stringAt(
            '$.context.transcription',
          ),
          'summarization_instructions.$': '$.summarization_instructions',
          summarization_context: stepfunctions.JsonPath.stringAt(
            '$.context.summarization',
          ),
        }),
        resultSelector: {
          'summarization.$': '$.Payload.summarization_context',
          'transcription.$': '$.Payload.transcription_context',
        },
        resultPath: '$.context',
      },
    );

    const incrementIndex = stepfunctions.Pass.jsonata(this, 'Increment index', {
      comment: 'Advance to the next recording while preserving fractional seconds',
      outputs: `{% $merge([$states.input, {
        "audio_keys": $append($states.input.audio_keys, [$states.input.recording.audio_key]),
        "iterator": {
          "index": $states.input.iterator.index + 1,
          "start_time": $states.input.iterator.start_time + $states.input.recording.duration
        }
      }]) %}`,
    });

    // Check S3 object storage class
    const checkObjectStorageClass = new tasks.CallAwsService(
      this,
      'Check object storage class',
      {
        comment: 'Check if object is in Glacier or Deep Archive',
        service: 's3',
        action: 'headObject',
        parameters: {
          Bucket: props.originalsBucket.bucketName,
          Key: stepfunctions.JsonPath.stringAt('$.input_key'),
        },
        iamAction: 's3:GetObject',
        iamResources: [
          `${props.originalsBucket.bucketArn}/*`,
        ],
        resultPath: '$.headObject',
      },
    );

    // Re-check storage class after waiting (separate state for loop-back)
    const recheckObjectStorageClass = new tasks.CallAwsService(
      this,
      'Re-check object storage class',
      {
        comment: 'Re-check if restore is complete',
        service: 's3',
        action: 'headObject',
        parameters: {
          Bucket: props.originalsBucket.bucketName,
          Key: stepfunctions.JsonPath.stringAt('$.input_key'),
        },
        iamAction: 's3:GetObject',
        iamResources: [
          `${props.originalsBucket.bucketArn}/*`,
        ],
        resultPath: '$.headObject',
      },
    );

    // Pass state to proceed after restore is confirmed
    const proceedAfterRestore = new stepfunctions.Pass(
      this,
      'Proceed after restore',
      {
        comment: 'Continue with video ingestion',
      },
    );

    // Check restore status after re-checking
    const checkRestoreComplete = new stepfunctions.Choice(
      this,
      'Check if restore complete',
    )
      .when(
        stepfunctions.Condition.and(
          stepfunctions.Condition.isPresent('$.headObject.Restore'),
          stepfunctions.Condition.stringMatches(
            '$.headObject.Restore',
            '*ongoing-request="false"*',
          ),
        ),
        proceedAfterRestore,
      )
      .otherwise(
        new stepfunctions.Wait(this, 'Wait and re-check', {
          comment: 'Wait 60 seconds before re-checking restore status',
          time: stepfunctions.WaitTime.duration(cdk.Duration.seconds(60)),
        }).next(recheckObjectStorageClass),
      );

    recheckObjectStorageClass.next(checkRestoreComplete);

    // Check if restore is needed based on storage class
    const checkRestoreNeeded = new stepfunctions.Choice(
      this,
      'Check if restore needed',
    )
      .when(
        // HeadObject omits StorageClass for S3 Standard objects.
        stepfunctions.Condition.and(
          stepfunctions.Condition.isPresent('$.headObject.StorageClass'),
          stepfunctions.Condition.or(
            stepfunctions.Condition.stringEquals('$.headObject.StorageClass', 'GLACIER'),
            stepfunctions.Condition.stringEquals('$.headObject.StorageClass', 'DEEP_ARCHIVE'),
          ),
        ),
        new stepfunctions.Choice(this, 'Check restore status')
          .when(
            stepfunctions.Condition.and(
              stepfunctions.Condition.isPresent('$.headObject.Restore'),
              stepfunctions.Condition.not(
                stepfunctions.Condition.stringMatches(
                  '$.headObject.Restore',
                  '*ongoing-request="true"*',
                ),
              ),
            ),
            new stepfunctions.Pass(this, 'Object already restored', {
              comment: 'Object has been restored and is accessible',
            }),
          )
          .when(
            stepfunctions.Condition.and(
              stepfunctions.Condition.isPresent('$.headObject.Restore'),
              stepfunctions.Condition.stringMatches(
                '$.headObject.Restore',
                '*ongoing-request="true"*',
              ),
            ),
            new stepfunctions.Wait(this, 'Wait for ongoing restore', {
              comment: 'Wait 60 seconds before checking restore status',
              time: stepfunctions.WaitTime.duration(cdk.Duration.seconds(60)),
            }).next(recheckObjectStorageClass),
          )
          .otherwise(
            new tasks.CallAwsService(this, 'Initiate Glacier restore', {
              comment: 'Initiate restore from Glacier/Deep Archive',
              service: 's3',
              action: 'restoreObject',
              parameters: {
                Bucket: props.originalsBucket.bucketName,
                Key: stepfunctions.JsonPath.stringAt('$.input_key'),
                RestoreRequest: {
                  Days: 1,
                  GlacierJobParameters: {
                    Tier: 'Standard',
                  },
                },
              },
              iamAction: 's3:RestoreObject',
              iamResources: [
                `${props.originalsBucket.bucketArn}/*`,
              ],
              resultPath: stepfunctions.JsonPath.DISCARD,
            }).next(
              new stepfunctions.Wait(this, 'Wait for restore to complete', {
                comment: 'Wait 60 seconds before checking restore status',
                time: stepfunctions.WaitTime.duration(
                  cdk.Duration.seconds(60),
                ),
              }).next(recheckObjectStorageClass),
            ),
          ),
      )
      .otherwise(
        new stepfunctions.Pass(this, 'Object in accessible storage', {
          comment:
            'Object is in STANDARD or other immediately accessible storage class',
        }),
      );

    const ingestAllVideos = new stepfunctions.Map(this, 'Ingest all videos', {
      itemsPath: '$.recordings',
      itemSelector: {
        'recording_id.$': '$$.Map.Item.Value.recording_id',
        'input_key.$': '$$.Map.Item.Value.input_key',
        'output_key.$': '$$.Map.Item.Value.output_key',
        'stream_id.$': '$.stream_id',
        'speech_track_number.$': "States.Format('{}', $.speech_track_number)",
      },
      resultPath: stepfunctions.JsonPath.DISCARD,
    }).itemProcessor(
      checkObjectStorageClass
        .next(checkRestoreNeeded.afterwards())
        .next(
          new tasks.BatchSubmitJob(this, 'Ingest Video', {
            jobDefinitionArn: this.videoIngesterJob.jobDefinitionArn,
            jobQueueArn: props.cpuJobQueue.jobQueueArn,
            payload: stepfunctions.TaskInput.fromObject({
              'recording_id.$': '$.recording_id',
              'input_key.$': '$.input_key',
              'output_key.$': '$.output_key',
              'speech_track_number.$': '$.speech_track_number',
            }),
            jobName: 'ingest-video',
            resultPath: stepfunctions.JsonPath.DISCARD,
          }),
        )
        .next(
          this.stateTask('Associate recording', 'associate_recording', {
            'recording_id.$': '$.recording_id',
            'stream_id.$': '$.stream_id',
          }),
        ),
    );

    validate.when(valid, initialize).otherwise(new stepfunctions.Fail(this, 'Invalid ingestion input'));
    initialize
      .next(this.notify('IngestionStarted', props.eventBus))
      .next(ingestAllVideos);
    // Finish the ordered timeline before publishing any playable media.
    ingestAllVideos.next(loopOverVideos);
    selectRecording.next(getRecordingInfo).next(setStartTime).next(incrementIndex).next(loopOverVideos);
    const ready = this.notify('IngestionMediaReady', props.eventBus);
    if (playlist) {
      const generator = new lambda.DockerImageFunction(this, 'StreamPlaylistGenerator', {
        code: lambda.DockerImageCode.fromEcr(playlist.repository, { tagOrDigest: playlist.tagOrDigest }),
        timeout: cdk.Duration.minutes(5),
        memorySize: 512,
        tracing: lambda.Tracing.ACTIVE,
        loggingFormat: lambda.LoggingFormat.JSON,
        logGroup: new logs.LogGroup(this, 'PlaylistLogs', {
          retention: logs.RetentionDays.ONE_WEEK,
          removalPolicy: cdk.RemovalPolicy.DESTROY,
        }),
        environment: {
          MEDIA_BUCKET: props.mediaBucket.bucketName,
          INGESTION_STATE_FUNCTION_ARN: props.ingestionState.functionArn,
          RUST_LOG: 'info',
        },
      });
      props.ingestionState.grantInvoke(generator);
      props.mediaBucket.grantRead(generator, '*.m3u8');
      props.mediaBucket.grantPut(generator, '*.m3u8');
      const generate = tasks.LambdaInvoke.jsonata(this, 'Generate stream playlist', {
        lambdaFunction: generator,
        payload: stepfunctions.TaskInput.fromObject({
          recording_ids: '{% [$states.input.recordings.recording_id] %}',
          stream_playlist_key: '{% $states.input.stream_playlist_key %}',
        }),
        outputs: '{% $states.input %}',
      });
      const published = this.notify('IngestionMediaReady', props.eventBus, true);
      published.next(loopAudio);
      loopOverVideos.otherwise(new stepfunctions.Choice(this, 'Stream playlist requested')
        .when(stepfunctions.Condition.isString('$.stream_playlist_key'), generate.next(published))
        .otherwise(ready));
    } else {
      loopOverVideos.otherwise(ready);
    }
    ready.next(loopAudio);

    selectAudio
      .next(
        tasks.BatchSubmitJob.jsonata(this, 'Transcribe Audio to Text', {
          jobName: 'transcribe-audio',
          jobDefinitionArn: this.audioTranscriberJob.jobDefinitionArn,
          jobQueueArn: props.gpuJobQueue.jobQueueArn,
          payload: stepfunctions.TaskInput.fromObject({
            input_key: '{% $states.input.current.audio_key %}',
            item_key: '{% $states.input.current.item.recording_id %}',
            language: '{% $states.input.language %}',
            // Batch rejects empty parameter values. Keep the positional prompt blank
            // for Whisper without changing the context passed to summarization.
            initial_prompt: "{% $states.input.context.transcription ? $states.input.context.transcription : ' ' %}",
          }),
          outputs: '{% $states.input %}',
        }),
      )
      .next(summarizeTranscriptionTask)
      .next(
        new tasks.BatchSubmitJob(this, 'Generate Embeddings', {
          comment: 'Generate embeddings for video clip content',
          jobName: 'generate-embeddings',
          jobDefinitionArn: this.embeddingServiceJob.jobDefinitionArn,
          jobQueueArn: props.cpuJobQueue.jobQueueArn,
          payload: stepfunctions.TaskInput.fromObject({
            'video_key.$': recordingId,
          }),
          resultPath: stepfunctions.JsonPath.DISCARD,
        }),
      )
      .next(stepfunctions.Pass.jsonata(this, 'Next audio', {
        outputs: '{% $merge([$states.input, {"audio_index": $states.input.audio_index + 1}]) %}',
      }))
      .next(loopAudio);

    return stepfunctions.DefinitionBody.fromChainable(validate);
  }
}
