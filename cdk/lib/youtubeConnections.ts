import * as cdk from 'aws-cdk-lib';
import { Construct } from 'constructs';
import * as cloudwatch from 'aws-cdk-lib/aws-cloudwatch';
import * as dynamodb from 'aws-cdk-lib/aws-dynamodb';
import * as events from 'aws-cdk-lib/aws-events';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as kms from 'aws-cdk-lib/aws-kms';
import * as lambda from 'aws-cdk-lib/aws-lambda';
import * as sources from 'aws-cdk-lib/aws-lambda-event-sources';
import * as logs from 'aws-cdk-lib/aws-logs';
import * as secretsmanager from 'aws-cdk-lib/aws-secretsmanager';
import * as sqs from 'aws-cdk-lib/aws-sqs';
import * as ecr from 'aws-cdk-lib/aws-ecr';

export interface YouTubeConnectionsProps {
  /** JSON secret with client_id and client_secret for the registered OAuth app. */
  readonly oauthClientSecret: secretsmanager.ISecret;
  /** Fixed OAuth redirect URI registered by the host; never supplied by callers. */
  readonly redirectUri: string;
  readonly eventBus: events.IEventBus;
  /** Immutable tag or digest of the published Rust Lambda image. */
  readonly tagOrDigest: string;
  /** Override when the image is hosted in a different repository/account. */
  readonly imageRepository?: ecr.IRepository;
}

/**
 * Independently deployable, internal YouTube connection management.
 * The host authenticates callers and resolves trusted tenant context.
 * No public endpoints, legacy tables, or identity-provider dependencies.
 */
export default class YouTubeConnections extends Construct {
  public readonly managementFunction: lambda.IFunction;
  public readonly credentialsFunction: lambda.IFunction;
  public readonly eventFailureQueue: sqs.IQueue;
  public readonly eventFailureAlarm: cloudwatch.IAlarm;

  constructor(scope: Construct, id: string, props: YouTubeConnectionsProps) {
    super(scope, id);

    const table = new dynamodb.Table(this, 'Connections', {
      partitionKey: { name: 'pk', type: dynamodb.AttributeType.STRING },
      sortKey: { name: 'sk', type: dynamodb.AttributeType.STRING },
      billingMode: dynamodb.BillingMode.PAY_PER_REQUEST,
      timeToLiveAttribute: 'expiresAt',
      stream: dynamodb.StreamViewType.NEW_AND_OLD_IMAGES,
      pointInTimeRecoverySpecification: { pointInTimeRecoveryEnabled: true },
      removalPolicy: cdk.RemovalPolicy.RETAIN,
      deletionProtection: true,
    });
    const key = new kms.Key(this, 'CredentialKey', {
      enableKeyRotation: true,
      removalPolicy: cdk.RemovalPolicy.RETAIN,
      description: 'Application-level encryption of YouTube connection credentials',
    });

    const repository = props.imageRepository ?? ecr.Repository.fromRepositoryName(
      this, 'ImageRepository', 'glowing-telegram/youtube-connections',
    );
    const code = lambda.Code.fromEcrImage(repository, { tagOrDigest: props.tagOrDigest });
    const environment = {
      TABLE_NAME: table.tableName,
      TOKEN_KEY_ID: key.keyArn,
      OAUTH_CLIENT_SECRET_ARN: props.oauthClientSecret.secretArn,
      REDIRECT_URI: props.redirectUri,
    };
    const newFunction = (
      name: string,
      role: string,
      variables: Record<string, string>,
    ): lambda.Function => {
      const logGroup = new logs.LogGroup(this, name + 'Logs', {
        retention: logs.RetentionDays.ONE_WEEK,
        removalPolicy: cdk.RemovalPolicy.DESTROY,
      });
      return new lambda.Function(this, name, {
        runtime: lambda.Runtime.FROM_IMAGE,
        handler: lambda.Handler.FROM_IMAGE,
        code,
        environment: { ...variables, SERVICE_ROLE: role },
        timeout: cdk.Duration.seconds(45),
        memorySize: 256,
        logGroup,
      });
    };

    const management = newFunction('Management', 'management', environment);
    const credentials = newFunction('Credentials', 'credentials', environment);
    // The two functions have independent IAM roles. Callers only invoke the
    // operations they need; they never receive table or KMS permissions.
    for (const fn of [management, credentials]) {
      fn.addToRolePolicy(new iam.PolicyStatement({
        actions: ['dynamodb:GetItem', 'dynamodb:PutItem'],
        resources: [table.tableArn],
      }));
      key.grantEncryptDecrypt(fn);
      props.oauthClientSecret.grantRead(fn);
    }
    management.addToRolePolicy(new iam.PolicyStatement({
      actions: ['dynamodb:Query'],
      resources: [table.tableArn],
    }));
    this.managementFunction = management;
    this.credentialsFunction = credentials;

    const failures = new sqs.Queue(this, 'EventFailures', {
      encryption: sqs.QueueEncryption.SQS_MANAGED,
      retentionPeriod: cdk.Duration.days(14),
      enforceSSL: true,
    });
    this.eventFailureQueue = failures;
    this.eventFailureAlarm = new cloudwatch.Alarm(this, 'EventDeliveryAlarm', {
      metric: failures.metricApproximateNumberOfMessagesVisible({
        period: cdk.Duration.minutes(1),
        statistic: 'Maximum',
      }),
      threshold: 1,
      evaluationPeriods: 1,
      comparisonOperator: cloudwatch.ComparisonOperator.GREATER_THAN_OR_EQUAL_TO_THRESHOLD,
      treatMissingData: cloudwatch.TreatMissingData.NOT_BREACHING,
    });

    const publisher = newFunction('Publisher', 'events', {
      EVENT_BUS_NAME: props.eventBus.eventBusName,
    });
    props.eventBus.grantPutEventsTo(publisher);
    publisher.addEventSource(new sources.DynamoEventSource(table, {
      startingPosition: lambda.StartingPosition.TRIM_HORIZON,
      batchSize: 10,
      reportBatchItemFailures: true,
      retryAttempts: 10,
      maxRecordAge: cdk.Duration.hours(12),
      onFailure: new sources.SqsDlq(failures),
    }));
  }

  public grantManageConnections(grantee: iam.IGrantable): iam.Grant {
    return this.managementFunction.grantInvoke(grantee);
  }

  public grantUseConnection(grantee: iam.IGrantable): iam.Grant {
    return this.credentialsFunction.grantInvoke(grantee);
  }
}
