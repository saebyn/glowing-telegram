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
import * as iam from 'aws-cdk-lib/aws-iam';
import * as tasks from 'aws-cdk-lib/aws-stepfunctions-tasks';
import type * as cloudfront from 'aws-cdk-lib/aws-cloudfront';
import { ServiceLambda } from '@saebyn/glowing-telegram-cdk-constructs';
import { LOG_GROUP_PREFIX, LOG_RETENTION } from './util/deploymentDefaults';
import type TaskMonitoringConstruct from './taskMonitoring';

interface StreamIngestionConstructProps {
  ingestionState: lambda.IFunction;
  taskMonitoring: TaskMonitoringConstruct;
  audioTranscriberJob: batch.IJobDefinition;
  videoIngesterJob: batch.IJobDefinition;
  embeddingServiceJob: batch.IJobDefinition;

  cpuBatchJobQueue: batch.IJobQueue;
  gpuBatchJobQueue: batch.IJobQueue;

  videoArchive: s3.IBucket;

  openaiSecret: secretsmanager.ISecret;

  mediaDistribution: cloudfront.Distribution;
  tagOrDigest?: string;
}

export default class StreamIngestionConstruct extends Construct {
  readonly stepFunction: stepfunctions.StateMachine;
  readonly processing: stepfunctions.StateMachine;
  private readonly ingestionState: lambda.IFunction;

  constructor(
    scope: Construct,
    id: string,
    props: StreamIngestionConstructProps,
  ) {
    super(scope, id);
    this.ingestionState = props.ingestionState;

    const summarizeTranscription = new ServiceLambda(
      this,
      'SummarizeTranscription',
      {
        repository: 'summarize-transcription-lambda',
        tagOrDigest: props.tagOrDigest || undefined,
        lambdaOptions: {
          timeout: cdk.Duration.minutes(15),
          environment: {
            OPENAI_SECRET_ARN: props.openaiSecret.secretArn,
            INGESTION_STATE_FUNCTION_ARN: props.ingestionState.functionArn,
            OPENAI_MODEL: 'gpt-6-luna',
            OPENAI_INSTRUCTIONS: `
Generate a detailed summary report for the given transcript of a 20-minute video, using the provided context summary of preceding videos to enhance continuity and depth.

The summary you generate must be not only informational for content review but also reusable for future summarization and reference purposes. Combine the details from the current video with the larger context of the ongoing series to identify recurring themes, connections, and key points.

# Steps
1. **Analyze the Transcript**: Read the 20-minute transcript thoroughly to capture major discussion points, arguments, examples, questions, and any pivotal moments or insights, and noting the time periods of each.
2. **Incorporate Preceding Context**: Use the summary of the preceding videos to identify overarching topics, common themes, recurring elements, and key progressions in the narrative.
3. **Extract Key Points**: Highlight:
   - The main topics covered in the current video.
   - Key arguments or perspectives.
   - Examples or anecdotes that have importance.
   - How the discussion connects to or extends previous episodes.
4. **Generate the Output**:
   - Create a high-level summary of the current video.
   - Note connections to previous videos, showing continuity of ideas and context where applicable.
   - Identify questions introduced or resolved, transitions in focus, or shifts from the previous video.
   - Highlight significant new points or insights and how they enhance the larger theme.
   - Review any errors or inconsistencies in the transcript that need clarification or correction (attentions).
   - Identify any gaffs or issues that might require further investigation or follow-up (transcript errors).

# Notes 
- Ensure continuity between videos by emphasizing the ongoing build of ideas.
- Focus on the usefulness of the \`summary_context\` in shaping future summaries, noting key phrases, themes, or topics that might resurface or require revisiting.`,
          },
        },
      },
    );

    props.ingestionState.grantInvoke(summarizeTranscription.lambda);
    props.openaiSecret.grantRead(summarizeTranscription.lambda);

    // Create log group for Step Functions state machine
    const stepFunctionLogGroup = new logs.LogGroup(
      this,
      'StreamIngestionStateMachineLogGroup',
      {
        logGroupName: `${LOG_GROUP_PREFIX}/stepfunctions/stream-ingestion`,
        retention: LOG_RETENTION,
        removalPolicy: cdk.RemovalPolicy.DESTROY,
      },
    );

    this.processing = new stepfunctions.StateMachine(this, 'RecordingProcessing', {
      tracingEnabled: true,
      stateMachineType: stepfunctions.StateMachineType.STANDARD,
      definitionBody: this.processingWorkflow(props, summarizeTranscription.lambda),
      logs: {
        destination: new logs.LogGroup(this, 'ProcessingLogs', {
          retention: LOG_RETENTION,
          removalPolicy: cdk.RemovalPolicy.DESTROY,
        }),
        level: stepfunctions.LogLevel.ERROR,
        includeExecutionData: true,
      },
    });

    this.stepFunction = new stepfunctions.StateMachine(
      this,
      'StreamIngestionStateMachine',
      {
        tracingEnabled: true,
        stateMachineType: stepfunctions.StateMachineType.STANDARD,
        definitionBody: this.discoveryWorkflow(props),
        logs: {
          destination: stepFunctionLogGroup,
          level: stepfunctions.LogLevel.ERROR,
          includeExecutionData: true,
        },
      },
    );

    this.processing.addToRolePolicy(
      new iam.PolicyStatement({
        actions: ['batch:SubmitJob', 'batch:DescribeJobs'],
        resources: [
          props.cpuBatchJobQueue.jobQueueArn,
          props.gpuBatchJobQueue.jobQueueArn,
          props.audioTranscriberJob.jobDefinitionArn,
          props.videoIngesterJob.jobDefinitionArn,
          props.embeddingServiceJob.jobDefinitionArn,
        ],
      }),
    );

    this.processing.addToRolePolicy(
      new iam.PolicyStatement({
        actions: ['batch:TerminateJob'],
        resources: ['*'],
      }),
    );

    const stepfunctionStatusEventLogGroup = new logs.LogGroup(
      this,
      'StepFunctionStatusEventLogGroup',
      {
        logGroupName: `${LOG_GROUP_PREFIX}/lambda/stepfunction-status-event`,
        retention: LOG_RETENTION,
        removalPolicy: cdk.RemovalPolicy.DESTROY,
      },
    );

    const stepfunctionStatusEventLambda = new lambda.Function(
      this,
      'StepFunctionStatusEventLambda',
      {
        code: lambda.Code.fromInline(`
import json
import boto3

def handler(event, context):
  events = boto3.client('events')

  input = json.loads(event['input'])
  
  events.put_events(
    Entries=[
      {
        'Source': 'glowing-telegram.stream-ingestion',
        'DetailType': 'StreamIngestionStatus',
        'Detail': json.dumps({
          'status': event['status'],
          'name': event['name'],
          'stream_id': input['stream_id'],
          'user_id': input['user_id'],
        }),
      }
    ]
  )
`),
        handler: 'index.handler',
        runtime: lambda.Runtime.PYTHON_3_13,
        tracing: lambda.Tracing.ACTIVE,
        logGroup: stepfunctionStatusEventLogGroup,
        loggingFormat: lambda.LoggingFormat.JSON,
      },
    );

    stepfunctionStatusEventLambda.addToRolePolicy(
      new iam.PolicyStatement({
        actions: ['events:PutEvents'],
        resources: ['*'],
      }),
    );

    new events.Rule(this, 'StepFunctionStatusRule', {
      eventPattern: {
        source: ['aws.states'],
        detailType: ['Step Functions Execution Status Change'],
        detail: {
          stateMachineArn: [this.stepFunction.stateMachineArn],
        },
      },
      enabled: true,
    }).addTarget(
      new event_targets.LambdaFunction(stepfunctionStatusEventLambda),
    );

    new events.Rule(this, 'StreamIngestionEventRule', {
      eventPattern: {
        source: ['glowing-telegram.stream-ingestion'],
        detailType: ['StreamIngestionStatus'],
      },
      enabled: true,
    }).addTarget(
      props.taskMonitoring.newEventTarget({
        name: events.EventField.fromPath('$.detail.name'),
        status: events.EventField.fromPath('$.detail.status'),
        time: events.EventField.fromPath('$.time'),
        task_type: 'ingestion',
        record_id: events.EventField.fromPath('$.detail.stream_id'),
        user_id: events.EventField.fromPath('$.detail.user_id'),
      }),
    );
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

  private discoveryWorkflow(props: StreamIngestionConstructProps): stepfunctions.DefinitionBody {
    const setUpState = new stepfunctions.Pass(this, 'Set up state', {
      parameters: {
        context: {
          'transcription.$': '$.initialPrompt',
          'summarization.$': '$.initialSummary',
        },
        'stream_id.$': '$.streamId',
        'user_id.$': '$.userId',
      },
    });

    const sendStartEvent = new tasks.EventBridgePutEvents(
      this,
      'Send start event',
      {
        entries: [
          {
            detailType: 'StreamIngestionStatus',
            source: 'glowing-telegram.stream-ingestion',
            detail: stepfunctions.TaskInput.fromObject({
              stream_id: stepfunctions.JsonPath.stringAt('$.stream_id'),
              user_id: stepfunctions.JsonPath.stringAt('$.user_id'),
              name: stepfunctions.JsonPath.executionName,
              status: 'RUNNING',
            }),
          },
        ],

        resultPath: stepfunctions.JsonPath.DISCARD,
      },
    );

    const getSource = this.stateTask('Get stream ingestion source', 'get_stream_ingestion_source', {
      'stream_id.$': '$.stream_id',
    }, '$.source', { 'prefix.$': '$.Payload.source.prefix' });

    const setCount = this.stateTask('Set recording count', 'set_recording_count', {
      'stream_id.$': '$.stream_id',
      'count.$': '$.count',
    });

    const listVideoObjects = new tasks.CallAwsService(
      this,
      'List video objects',
      {
        comment: 'List S3 objects for the given prefix',
        service: 's3',
        action: 'listObjectsV2',
        parameters: {
          Bucket: props.videoArchive.bucketName,
          Prefix: stepfunctions.JsonPath.stringAt('$.source.prefix'),
        },
        iamAction: 's3:ListBucket',
        iamResources: [props.videoArchive.bucketArn],
        resultPath: '$.listResult',
      },
    );

    // GT uses the archive key as both the persistent ID and output namespace.
    // Array construction keeps single-file streams as a one-element list.
    const prepare = stepfunctions.Pass.jsonata(this, 'Prepare recordings', {
      outputs: {
        stream_id: '{% $states.input.stream_id %}',
        initial_context: '{% $states.input.context %}',
        speech_track_number: 1,
        count: '{% $count($states.input.listResult.Contents) %}',
        recordings: `{% [$states.input.listResult.Contents.{
          "recording_id": Key, "input_key": Key, "output_key": Key
        }] %}`,
      },
    });
    const process = new tasks.StepFunctionsStartExecution(this, 'Process recordings', {
      stateMachine: this.processing,
      integrationPattern: stepfunctions.IntegrationPattern.RUN_JOB,
      input: stepfunctions.TaskInput.fromObject({
        'stream_id.$': '$.stream_id',
        'recordings.$': '$.recordings',
        'speech_track_number.$': '$.speech_track_number',
        'initial_context.$': '$.initial_context',
      }),
      outputPath: '$.Output',
    });

    return stepfunctions.DefinitionBody.fromChainable(setUpState
      .next(sendStartEvent)
      .next(getSource)
      .next(listVideoObjects)
      .next(prepare)
      .next(setCount)
      .next(process));
  }

  private processingWorkflow(
    props: StreamIngestionConstructProps,
    summarizeTranscription: lambda.IFunction,
  ): stepfunctions.DefinitionBody {
    const validate = stepfunctions.Choice.jsonata(this, 'Validate processing input');
    const valid = stepfunctions.Condition.jsonata(`{% (
      $in := $states.input;
      $items := $in.recordings;
      $nonempty := function($v) { $type($v) = 'string' and $v != '' };
      $track := $in.speech_track_number;
      $context := $in.initial_context;
      $optionalText := function($v) { $not($exists($v)) or $type($v) = 'string' };
      $nonempty($in.stream_id) and $type($items) = 'array' and $count($items) > 0
        and ($not($exists($context)) or $type($context) = 'object')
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
        speech_track_number: '{% $states.input.speech_track_number %}',
        count: '{% $count($states.input.recordings) %}',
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

    // Keep GT's synchronous invalidation here until lifecycle events are separated.
    const invalidatePlaylistCache = new tasks.CallAwsService(
      this,
      'Invalidate CloudFront Distribution',
      {
        service: 'cloudfront',
        action: 'createInvalidation',
        parameters: {
          DistributionId: props.mediaDistribution.distributionId,
          InvalidationBatch: {
            Paths: {
              Quantity: 1,
              Items: stepfunctions.JsonPath.array(
                stepfunctions.JsonPath.format(
                  '/playlist/{}.m3u8',
                  stepfunctions.JsonPath.stringAt('$.stream_id'),
                ),
              ),
            },
            CallerReference: stepfunctions.JsonPath.format(
              '{}-{}',
              stepfunctions.JsonPath.stringAt('$.stream_id'),
              stepfunctions.JsonPath.stateEnteredTime,
            ),
          },
        },
        iamAction: 'cloudfront:CreateInvalidation',
        iamResources: [
          cdk.Stack.of(this).formatArn({
            service: 'cloudfront',
            resource: 'distribution',
            region: '',
            resourceName: props.mediaDistribution.distributionId,
          }),
        ],
        resultPath: stepfunctions.JsonPath.DISCARD,
      },
    );

    const loopOverVideos = new stepfunctions.Choice(this, 'Loop over Videos')
      .when(
        stepfunctions.Condition.numberLessThanJsonPath(
          '$.iterator.index',
          '$.count',
        ),
        selectRecording,
      )
      .otherwise(new stepfunctions.Succeed(this, 'Success'));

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
          Bucket: props.videoArchive.bucketName,
          Key: stepfunctions.JsonPath.stringAt('$.input_key'),
        },
        iamAction: 's3:GetObject',
        iamResources: [
          `${props.videoArchive.bucketArn}/*`,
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
          Bucket: props.videoArchive.bucketName,
          Key: stepfunctions.JsonPath.stringAt('$.input_key'),
        },
        iamAction: 's3:GetObject',
        iamResources: [
          `${props.videoArchive.bucketArn}/*`,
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
        stepfunctions.Condition.or(
          stepfunctions.Condition.stringEquals(
            '$.headObject.StorageClass',
            'GLACIER',
          ),
          stepfunctions.Condition.stringEquals(
            '$.headObject.StorageClass',
            'DEEP_ARCHIVE',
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
                Bucket: props.videoArchive.bucketName,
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
                `${props.videoArchive.bucketArn}/*`,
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
            jobDefinitionArn: props.videoIngesterJob.jobDefinitionArn,
            jobQueueArn: props.cpuBatchJobQueue.jobQueueArn,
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
      .next(ingestAllVideos)
      .next(invalidatePlaylistCache)
      .next(loopOverVideos);

    selectRecording
      .next(getRecordingInfo)
      .next(setStartTime)
      .next(
        new tasks.BatchSubmitJob(this, 'Transcribe Audio to Text', {
          jobName: 'transcribe-audio',
          jobDefinitionArn: props.audioTranscriberJob.jobDefinitionArn,
          jobQueueArn: props.gpuBatchJobQueue.jobQueueArn,
          payload: stepfunctions.TaskInput.fromObject({
            'input_key.$': '$.recording.audio_key',
            'item_key.$': recordingId,
            language: 'en',
            'initial_prompt.$': '$.context.transcription',
          }),
          resultPath: stepfunctions.JsonPath.DISCARD,
        }),
      )
      .next(summarizeTranscriptionTask)
      .next(
        new tasks.BatchSubmitJob(this, 'Generate Embeddings', {
          comment: 'Generate embeddings for video clip content',
          jobName: 'generate-embeddings',
          jobDefinitionArn: props.embeddingServiceJob.jobDefinitionArn,
          jobQueueArn: props.cpuBatchJobQueue.jobQueueArn,
          payload: stepfunctions.TaskInput.fromObject({
            'video_key.$': recordingId,
          }),
          resultPath: stepfunctions.JsonPath.DISCARD,
        }),
      )
      .next(incrementIndex)
      .next(loopOverVideos);

    return stepfunctions.DefinitionBody.fromChainable(validate);
  }
}
