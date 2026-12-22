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
import { StreamIngestionPipeline, ingestionImagesFromRelease } from '@saebyn/glowing-telegram-cdk-constructs';
import { LOG_GROUP_PREFIX, LOG_RETENTION } from './util/deploymentDefaults';
import type TaskMonitoringConstruct from './taskMonitoring';

interface StreamIngestionConstructProps {
  ingestionState: lambda.IFunction;
  taskMonitoring: TaskMonitoringConstruct;
  mediaBucket: s3.IBucket;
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

    const pipeline = new StreamIngestionPipeline(this, 'Processing', {
      ingestionState: props.ingestionState,
      originalsBucket: props.videoArchive,
      mediaBucket: props.mediaBucket,
      cpuJobQueue: props.cpuBatchJobQueue,
      gpuJobQueue: props.gpuBatchJobQueue,
      openaiSecret: props.openaiSecret,
      images: ingestionImagesFromRelease(this, {
        repositoryPrefix: 'glowing-telegram',
        version: props.tagOrDigest ?? 'latest',
      }),
      summarization: { instructions: `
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
- Focus on the usefulness of the \`summary_context\` in shaping future summaries, noting key phrases, themes, or topics that might resurface or require revisiting.` },
    });
    this.processing = pipeline.stateMachine;

    const invalidate = new lambda.Function(this, 'InvalidatePlaylist', {
      runtime: lambda.Runtime.PYTHON_3_13,
      handler: 'index.handler',
      timeout: cdk.Duration.seconds(30),
      environment: { DISTRIBUTION_ID: props.mediaDistribution.distributionId },
      code: lambda.Code.fromInline(`
import boto3
import os

def handler(event, context):
    path = '/playlist/{}.m3u8'.format(event['detail']['stream_id'])
    boto3.client('cloudfront').create_invalidation(
        DistributionId=os.environ['DISTRIBUTION_ID'],
        InvalidationBatch={
            'Paths': {'Quantity': 1, 'Items': [path]},
            'CallerReference': event['id'],
        })
`),
    });
    invalidate.addToRolePolicy(new iam.PolicyStatement({
      actions: ['cloudfront:CreateInvalidation'],
      resources: [cdk.Stack.of(this).formatArn({
        service: 'cloudfront', region: '', resource: 'distribution',
        resourceName: props.mediaDistribution.distributionId,
      })],
    }));
    new events.Rule(this, 'PlaylistReady', {
      eventPattern: {
        source: ['glowing-telegram.ingestion'],
        detailType: ['IngestionMediaReady'],
        detail: { state_machine_arn: [this.processing.stateMachineArn] },
      },
      targets: [new event_targets.LambdaFunction(invalidate)],
    });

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

}
