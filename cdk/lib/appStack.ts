import * as cdk from 'aws-cdk-lib';
import type { Construct } from 'constructs';
import { ServiceLambda, YouTubeConnections } from '@saebyn/glowing-telegram-cdk-constructs';
import { Repository } from 'aws-cdk-lib/aws-ecr';
import { DockerImageCode } from 'aws-cdk-lib/aws-lambda';
import * as ec2 from 'aws-cdk-lib/aws-ec2';
import * as secretsmanager from 'aws-cdk-lib/aws-secretsmanager';

import APIConstruct from './api';
import UserManagementConstruct from './userManagement';
import DatastoreConstruct from './datastore';
import AudioTranscriberJobConstruct from './batch/audioTranscriberJob';
import StreamIngestion from './streamIngestion';
import BatchEnvironmentConstruct from './batch/environment';
import VideoIngestorConstruct from './batch/videoIngestorJob';
import EmbeddingServiceConstruct from './batch/embeddingServiceJob';
import TaskMonitoringConstruct from './taskMonitoring';
import MediaServeConstruct from './mediaServeConstruct';
import RenderJobConstruct from './batch/renderJob';
import YoutubeUploader from './youtubeUploader';
import WebSocketAPIConstruct from './websocketApi';
import TwitchChatProcessingConstruct from './twitchChatProcessing';
import WidgetUpdaterConstruct from './widgetUpdater';
import { EventBus } from 'aws-cdk-lib/aws-events';
import NewPipelineConstruct from './newPipeline';

interface AppStackProps extends cdk.StackProps {
  domainName: string;
  tagOrDigest?: string;
  environmentName: string;
}

const TWITCH_USER_SECRET_BASE_PATH = 'gt/twitch/user';

export default class AppStack extends cdk.Stack {
  public readonly apiUrl: string;
  public readonly websocketUrl: string;
  public readonly userPoolId: string;
  public readonly userPoolClientId: string;
  public readonly cognitoDomain: string;
  public readonly contentUrl: string;
  public readonly redirectUri: string;
  public readonly logoutUri: string;

  constructor(scope: Construct, id: string, props: AppStackProps) {
    const { domainName, tagOrDigest, environmentName, ...restProps } = props;

    super(scope, id, restProps);

    const vpc = new ec2.Vpc(this, 'Vpc', {
      natGateways: 0,
      maxAzs: 2,
      subnetConfiguration: [
        {
          cidrMask: 24,
          name: 'Public',
          subnetType: ec2.SubnetType.PUBLIC,
        },
        {
          cidrMask: 24,
          name: 'Private',
          subnetType: ec2.SubnetType.PRIVATE_WITH_EGRESS,
        },
      ],
    });

    const userManagement = new UserManagementConstruct(this, 'UserManagement', {
      domainName,
    });

    const dataStore = new DatastoreConstruct(this, 'Datastore', { vpc });

    const openaiSecret = new secretsmanager.Secret(this, 'OpenAISecret', {
      description: 'OpenAI API key',
      removalPolicy: cdk.RemovalPolicy.RETAIN,
    });

    const youtubeAppSecret = new secretsmanager.Secret(
      this,
      'YoutubeAppSecret',
      {
        description: 'Youtube App Secret for API access in glowing-telegram',
        removalPolicy: cdk.RemovalPolicy.RETAIN,
      },
    );

    const batchEnvironment = new BatchEnvironmentConstruct(
      this,
      'BatchEnvironment',
      {
        vpc,
      },
    );

    const ingestionState = createIngestionState(this, {
      table: dataStore.videoMetadataTable,
      streamsTable: dataStore.streamsTable,
      vpc,
      databaseEndpoint: dataStore.vectorDatabase.clusterEndpoint.hostname,
      databaseSecret: dataStore.vectorDatabaseSecret,
      tagOrDigest,
    });

    const audioTranscriber = new AudioTranscriberJobConstruct(
      this,
      'AudioTranscriberJob',
      {
        outputBucket: dataStore.outputBucket,
        ingestionState,
        tagOrDigest,
      },
    );

    const videoIngester = new VideoIngestorConstruct(this, 'VideoIngesterJob', {
      jobQueue: batchEnvironment.cpuJobQueue,
      outputBucket: dataStore.outputBucket,
      ingestionState,
      videoArchiveBucket: dataStore.videoArchive,
      tagOrDigest,
    });

    const embeddingService = new EmbeddingServiceConstruct(this, 'EmbeddingService', {
      ingestionState,
      openaiSecret,
      jobQueue: batchEnvironment.cpuJobQueue,
      tagOrDigest,
    });

    const mediaServe = new MediaServeConstruct(this, 'MediaServe', {
      mediaOutputBucket: dataStore.outputBucket,
      videoMetadataTable: dataStore.videoMetadataTable,
      projectsTable: dataStore.projectsTable,
      domainName,
      tagOrDigest,
    });

    const taskMonitoring = new TaskMonitoringConstruct(this, 'TaskMonitoring', {
      tasksTable: dataStore.tasksTable,
    });

    const streamIngestion = new StreamIngestion(this, 'StreamIngestion', {
      ingestionState,
      audioTranscriberJob: audioTranscriber.jobDefinition,
      videoIngesterJob: videoIngester.jobDefinition,
      embeddingServiceJob: embeddingService.jobDefinition,
      cpuBatchJobQueue: batchEnvironment.cpuJobQueue,
      gpuBatchJobQueue: batchEnvironment.gpuJobQueue,
      videoArchive: dataStore.videoArchive,
      openaiSecret,
      mediaDistribution: mediaServe.distribution,
      taskMonitoring,
      tagOrDigest,
    });

    const renderJob = new RenderJobConstruct(this, 'RenderJob', {
      inputBucket: dataStore.videoArchive,
      outputBucket: dataStore.outputBucket,
      episodeTable: dataStore.episodesTable,
      jobQueue: batchEnvironment.cpuJobQueue,
      taskMonitoring,
      tagOrDigest,
    });

    new NewPipelineConstruct(this, 'NewPipeline', {
      vpc,
      cpuJobQueue: batchEnvironment.cpuJobQueue,
      inputBucket: dataStore.videoArchive,
      outputBucket: dataStore.outputBucket,
      mediaDomain: mediaServe.domainName,
      database: dataStore.vectorDatabase,
      databaseSecret: dataStore.vectorDatabaseSecret,
      environmentName,
      tagOrDigest,
    });

    const youtube = new YouTubeConnections(this, 'YouTubeConnections', {
      image: DockerImageCode.fromEcr(
        Repository.fromRepositoryName(this, 'YouTubeImage', 'glowing-telegram/youtube-connections'),
        { tagOrDigest: tagOrDigest ?? 'latest' },
      ),
      oauthClientSecret: youtubeAppSecret,
      redirectUri: `https://${domainName}/youtube/callback`,
    });

    const youtubeUploader = new YoutubeUploader(this, 'YoutubeUploader', {
      episodeTable: dataStore.episodesTable,
      jobQueue: batchEnvironment.cpuJobQueue,
      mediaOutputBucket: dataStore.outputBucket,
      eventBus: EventBus.fromEventBusName(this, 'EventBus', 'default'),
      management: youtube.management,
      credentials: youtube.credentials,
      taskMonitoring,
      tagOrDigest,
    });

    const websocketApi = new WebSocketAPIConstruct(this, 'WebSocketAPI', {
      userPool: userManagement.userPool,
      tasksTable: dataStore.tasksTable,
      streamWidgetsTable: dataStore.streamWidgetsTable,
      userPoolClient: userManagement.userPoolClient,
      domainName,
      tagOrDigest,
    });

    // Widget updater for scheduled background updates (e.g., countdown timers)
    new WidgetUpdaterConstruct(this, 'WidgetUpdater', {
      streamWidgetsTable: dataStore.streamWidgetsTable,
      tagOrDigest,
    });

    const twitchChatProcessing = new TwitchChatProcessingConstruct(this, 'TwitchChatProcessing', {
      chatMessagesTable: dataStore.chatMessagesTable,
      tagOrDigest,
    });

    const api = new APIConstruct(this, 'API', {
      streamIngestionFunction: streamIngestion.stepFunction,
      renderJob: {
        jobQueue: batchEnvironment.cpuJobQueue,
        jobDefinition: renderJob.jobDefinition,
      },
      userPool: userManagement.userPool,
      userPoolClients: [userManagement.userPoolClient],
      openaiSecret,

      youtubeManagement: youtube.management,
      twitchUserSecretBasePath: TWITCH_USER_SECRET_BASE_PATH,

      videoMetadataTable: dataStore.videoMetadataTable,
      streamsTable: dataStore.streamsTable,
      streamSeriesTable: dataStore.streamSeriesTable,
      episodesTable: dataStore.episodesTable,
      profilesTable: dataStore.profilesTable,
      tasksTable: dataStore.tasksTable,
      projectsTable: dataStore.projectsTable,
      chatMessagesTable: dataStore.chatMessagesTable,
      streamWidgetsTable: dataStore.streamWidgetsTable,
      chatQueue: twitchChatProcessing.chatQueue,

      youtubeUploaderAPILambda: youtubeUploader.apiLambda,

      videoArchiveBucket: dataStore.videoArchive,

      domainName,
      tagOrDigest,
    });

    // Assign public properties for cross-stack references
    this.apiUrl = api.httpApi.url || '';
    this.websocketUrl = websocketApi.webSocketApi.apiEndpoint || '';
    this.userPoolId = userManagement.userPool.userPoolId;
    this.userPoolClientId = userManagement.userPoolClient.userPoolClientId;
    this.cognitoDomain = userManagement.userPoolDomain.domainName;
    this.contentUrl = `https://${domainName}`;
    this.redirectUri = `https://${domainName}/auth-callback`;
    this.logoutUri = `https://${domainName}/`;

    // Export stack outputs for frontend configuration
    new cdk.CfnOutput(this, 'ApiUrl', {
      value: api.httpApi.url || 'N/A',
      description: `HTTP API Gateway URL - ${environmentName}`,
    });

    new cdk.CfnOutput(this, 'WebSocketApiUrl', {
      value: websocketApi.webSocketApi.apiEndpoint || 'N/A',
      description: `WebSocket API Gateway URL - ${environmentName}`,
    });

    new cdk.CfnOutput(this, 'UserPoolId', {
      value: userManagement.userPool.userPoolId,
      description: `Cognito User Pool ID - ${environmentName}`,
    });

    new cdk.CfnOutput(this, 'UserPoolClientId', {
      value: userManagement.userPoolClient.userPoolClientId,
      description: `Cognito User Pool Client ID - ${environmentName}`,
    });

    new cdk.CfnOutput(this, 'CognitoDomain', {
      value: userManagement.userPoolDomain.domainName,
      description: `Cognito User Pool Domain - ${environmentName}`,
    });

    new cdk.CfnOutput(this, 'Region', {
      value: this.region,
      description: `AWS Region - ${environmentName}`,
    });

    new cdk.CfnOutput(this, 'ContentUrl', {
      value: `https://${domainName}`,
      description: `Content URL (CloudFront distribution) - ${environmentName}`,
    });

    new cdk.CfnOutput(this, 'RedirectUri', {
      value: `https://${domainName}/auth-callback`,
      description: `OAuth Redirect URI - ${environmentName}`,
    });

    new cdk.CfnOutput(this, 'LogoutUri', {
      value: `https://${domainName}/`,
      description: `OAuth Logout URI - ${environmentName}`,
    });
  }
}

// AppStack owns the GT adapter. Processing constructs consume its IFunction.
export function createIngestionState(
  scope: Construct,
  props: {
    table: cdk.aws_dynamodb.ITable;
    streamsTable: cdk.aws_dynamodb.ITable;
    vpc: ec2.Vpc;
    databaseEndpoint: string;
    databaseSecret: secretsmanager.ISecret;
    tagOrDigest?: string;
  },
): cdk.aws_lambda.IFunction {
  const { table, vpc, databaseEndpoint, databaseSecret, tagOrDigest } = props;
  const privateSubnets = { subnetType: ec2.SubnetType.PRIVATE_WITH_EGRESS };
  vpc.addGatewayEndpoint('IngestionDynamoDB', {
    service: ec2.GatewayVpcEndpointAwsService.DYNAMODB,
    subnets: [privateSubnets],
  });
  const state = new ServiceLambda(scope, 'RecordingIngestionState', {
    repository: 'ingestion-state-lambda',
    tagOrDigest: tagOrDigest || undefined,
    lambdaOptions: {
      timeout: cdk.Duration.minutes(1),
      vpc,
      vpcSubnets: privateSubnets,
      environment: {
        METADATA_TABLE_NAME: table.tableName,
        STREAMS_TABLE_NAME: props.streamsTable.tableName,
        DATABASE_ENDPOINT: databaseEndpoint,
        DATABASE_NAME: 'vectors',
        DATABASE_SECRET_ARN: databaseSecret.secretArn,
      },
    },
  });
  databaseSecret.grantRead(state.lambda);
  table.grantReadWriteData(state.lambda);
  props.streamsTable.grant(state.lambda, 'dynamodb:GetItem', 'dynamodb:UpdateItem');
  return state.lambda;
}
