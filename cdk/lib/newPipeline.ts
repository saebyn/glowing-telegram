import * as cdk from 'aws-cdk-lib';
import { Construct } from 'constructs';

import * as batch from 'aws-cdk-lib/aws-batch';
import * as ec2 from 'aws-cdk-lib/aws-ec2';
import * as ecr from 'aws-cdk-lib/aws-ecr';
import * as ecs from 'aws-cdk-lib/aws-ecs';
import * as events from 'aws-cdk-lib/aws-events';
import * as targets from 'aws-cdk-lib/aws-events-targets';
import * as lambda from 'aws-cdk-lib/aws-lambda';
import * as destinations from 'aws-cdk-lib/aws-lambda-destinations';
import * as rds from 'aws-cdk-lib/aws-rds';
import * as s3 from 'aws-cdk-lib/aws-s3';
import * as secretsmanager from 'aws-cdk-lib/aws-secretsmanager';
import * as sqs from 'aws-cdk-lib/aws-sqs';
import { RenderPipeline, RENDER_EVENT_TYPES } from '@saebyn/glowing-telegram-cdk-constructs';
import ServiceLambdaConstruct from './util/serviceLambda';

export interface NewPipelineConstructProps {
  vpc: ec2.IVpc;
  cpuJobQueue: batch.IJobQueue;
  inputBucket: s3.IBucket;
  outputBucket: s3.IBucket;
  mediaDomain: string;
  database: rds.IDatabaseCluster;
  databaseSecret: secretsmanager.ISecret;
  environmentName: string;
  tagOrDigest?: string;
}

/** Postgres adapter for the shared render pipeline. */
export default class NewPipelineConstruct extends Construct {
  public readonly lambda: lambda.Function;
  public readonly failureQueue: sqs.IQueue;
  public readonly statusHandler: lambda.Function;
  public readonly jobDefinition: batch.IJobDefinition;

  constructor(scope: Construct, id: string, props: NewPipelineConstructProps) {
    super(scope, id);

    props.vpc.addInterfaceEndpoint('LambdaEndpoint', {
      service: ec2.InterfaceVpcEndpointAwsService.LAMBDA,
      subnets: { subnetType: ec2.SubnetType.PRIVATE_WITH_EGRESS },
    });
    props.vpc.addInterfaceEndpoint('SecretsManagerEndpoint', {
      service: ec2.InterfaceVpcEndpointAwsService.SECRETS_MANAGER,
      subnets: { subnetType: ec2.SubnetType.PRIVATE_WITH_EGRESS },
    });

    const renderRepository = ecr.Repository.fromRepositoryName(
      this,
      'RenderJobRepository',
      'glowing-telegram/render-job-new',
    );
    const startRepository = ecr.Repository.fromRepositoryName(
      this, 'RenderStartRepository', 'glowing-telegram/render-pipeline-start',
    );
    const reporterRepository = ecr.Repository.fromRepositoryName(
      this, 'RenderReporterRepository', 'glowing-telegram/render-pipeline-reporter',
    );
    const tagOrDigest = props.tagOrDigest ?? 'latest';
    const pipeline = new RenderPipeline(this, 'RenderPipeline', {
      jobQueue: props.cpuJobQueue,
      inputBucket: props.inputBucket,
      outputBucket: props.outputBucket,
      outputPrefix: 'new/renders/',
      assignPublicIp: true,
      image: ecs.ContainerImage.fromEcrRepository(
        renderRepository,
        tagOrDigest,
      ),
      startImage: lambda.DockerImageCode.fromEcr(startRepository, { tagOrDigest }),
      reporterImage: lambda.DockerImageCode.fromEcr(reporterRepository, { tagOrDigest }),
    });
    this.jobDefinition = pipeline.jobDefinition;
    this.failureQueue = pipeline.failureQueue;

    const databaseEnvironment = {
      DATABASE_ENDPOINT: props.database.clusterEndpoint.hostname,
      DATABASE_PORT: props.database.clusterEndpoint.port.toString(),
      DATABASE_NAME: 'vectors',
      DATABASE_SECRET_ARN: props.databaseSecret.secretArn,
    };

    const pipelineService = new ServiceLambdaConstruct(this, 'PipelineService', {
      name: 'pipeline',
      tagOrDigest: props.tagOrDigest,
      lambdaOptions: {
        functionName: `streamosaic-pipeline-${props.environmentName}`,
        description: 'Loads render inputs and records submission in Postgres',
        timeout: cdk.Duration.seconds(60),
        vpc: props.vpc,
        vpcSubnets: { subnetType: ec2.SubnetType.PRIVATE_WITH_EGRESS },
        environment: {
          ...databaseEnvironment,
          RENDER_START_FUNCTION: pipeline.start.functionName,
        },
      },
    });
    this.lambda = pipelineService.lambda;
    props.database.grantConnect(this.lambda, 'postgres');
    props.databaseSecret.grantRead(this.lambda);
    pipeline.start.grantInvoke(this.lambda);
    this.lambda.configureAsyncInvoke({
      maxEventAge: cdk.Duration.hours(6),
      onFailure: new destinations.SqsDestination(this.failureQueue),
      retryAttempts: 2,
    });
    const statusService = new ServiceLambdaConstruct(this, 'StatusService', {
      name: 'render-job-status-handler',
      tagOrDigest: props.tagOrDigest,
      lambdaOptions: {
        functionName: `streamosaic-render-status-${props.environmentName}`,
        description: 'Applies render lifecycle events to Postgres',
        timeout: cdk.Duration.seconds(30),
        vpc: props.vpc,
        vpcSubnets: { subnetType: ec2.SubnetType.PRIVATE_WITH_EGRESS },
        environment: {
          ...databaseEnvironment,
          MEDIA_DOMAIN: props.mediaDomain,
        },
      },
    });
    this.statusHandler = statusService.lambda;
    props.database.grantConnect(this.statusHandler, 'postgres');
    props.databaseSecret.grantRead(this.statusHandler);
    this.statusHandler.configureAsyncInvoke({
      maxEventAge: cdk.Duration.hours(6),
      onFailure: new destinations.SqsDestination(this.failureQueue),
      retryAttempts: 2,
    });

    new events.Rule(this, 'RenderStatusRule', {
      eventBus: pipeline.eventBus,
      eventPattern: {
        source: [pipeline.eventSource],
        detailType: [...RENDER_EVENT_TYPES],
        detail: { version: [1] },
      },
      targets: [
        new targets.LambdaFunction(this.statusHandler, {
          deadLetterQueue: this.failureQueue,
        }),
      ],
    });

    new cdk.CfnOutput(this, 'PipelineLambdaArn', {
      value: this.lambda.functionArn,
    });
  }
}
