import { RemovalPolicy } from 'aws-cdk-lib';
import * as ecr from 'aws-cdk-lib/aws-ecr';
import * as lambda from 'aws-cdk-lib/aws-lambda';
import * as logs from 'aws-cdk-lib/aws-logs';
import { Construct } from 'constructs';

export const SERVICE_LAMBDA_CONTEXT = '@saebyn/glowing-telegram-cdk-constructs:serviceLambda';

type LogGroupRemovalPolicy = Exclude<RemovalPolicy, RemovalPolicy.SNAPSHOT>;

export interface ServiceLambdaDefaults {
  readonly repositoryPrefix?: string;
  readonly tagOrDigest?: string;
  readonly logGroupPrefix?: string;
  readonly logRetentionDays?: logs.RetentionDays;
  readonly logGroupRemovalPolicy?: LogGroupRemovalPolicy;
  readonly environment?: Readonly<Record<string, string>>;
}

export interface ServiceLambdaProps {
  /** ECR repository name, relative to the configured prefix if present. */
  readonly repository: string;
  /** Required unless a default tag or digest is set in context. */
  readonly tagOrDigest?: string;
  /** Override the container image's command. */
  readonly command?: string[];
  /** Override the full log group name. */
  readonly logGroupName?: string;
  readonly logRetentionDays?: logs.RetentionDays;
  readonly logGroupRemovalPolicy?: LogGroupRemovalPolicy;
  readonly lambdaOptions?: Omit<lambda.FunctionOptions,
    'logGroup' | 'logRetention' | 'logRetentionRole' | 'logRetentionRetryOptions' |
    'logFormat' | 'loggingFormat' | 'tracing'
  >;
}

/**
 * An ECR-backed Lambda with JSON logs, a dedicated log group, and active tracing.
 *
 * Added as a proof of concept for extracting CDK constructs into this package.
 * Most host applications will likely prefer to use the CDK constructs
 * directly rather than adopt these conventions.
 */
export class ServiceLambda extends Construct {
  public readonly lambda: lambda.Function;
  public readonly logGroup: logs.LogGroup;

  constructor(scope: Construct, id: string, props: ServiceLambdaProps) {
    super(scope, id);

    const settings = resolveServiceLambdaSettings(this, id, props);
    const repository = ecr.Repository.fromRepositoryName(this, 'Repository', settings.repositoryName);
    this.logGroup = new logs.LogGroup(this, 'LogGroup', {
      logGroupName: settings.logGroupName,
      retention: settings.logRetentionDays,
      removalPolicy: settings.logGroupRemovalPolicy,
    });
    this.lambda = new lambda.Function(this, 'Lambda', {
      ...props.lambdaOptions,
      code: lambda.Code.fromEcrImage(repository, { tagOrDigest: settings.tagOrDigest, cmd: props.command }),
      handler: lambda.Handler.FROM_IMAGE,
      runtime: lambda.Runtime.FROM_IMAGE,
      logGroup: this.logGroup,
      loggingFormat: lambda.LoggingFormat.JSON,
      tracing: lambda.Tracing.ACTIVE,
      environment: settings.environment,
    });
  }
}

function resolveServiceLambdaSettings(scope: Construct, id: string, props: ServiceLambdaProps) {
  const defaults = readDefaults(scope);
  if (typeof props.repository !== 'string' || !props.repository.trim()) {
    throw new Error(`${scope.node.path}: repository must be a non-empty ECR repository name`);
  }
  const tagOrDigest = props.tagOrDigest ?? defaults.tagOrDigest;
  if (!tagOrDigest) {
    throw new Error(`${scope.node.path}: supply tagOrDigest or set ${SERVICE_LAMBDA_CONTEXT}.tagOrDigest`);
  }

  let repositoryName = props.repository;
  if (defaults.repositoryPrefix) {
    repositoryName = `${defaults.repositoryPrefix}/${repositoryName}`;
  }

  let defaultLogGroupName: string | undefined;
  if (defaults.logGroupPrefix) {
    defaultLogGroupName = `${defaults.logGroupPrefix}/${props.repository}-${id}`;
  }

  return {
    repositoryName,
    tagOrDigest,
    logGroupName: props.logGroupName ?? defaultLogGroupName,
    logRetentionDays: props.logRetentionDays ?? defaults.logRetentionDays,
    logGroupRemovalPolicy: props.logGroupRemovalPolicy ?? defaults.logGroupRemovalPolicy ?? RemovalPolicy.RETAIN,
    environment: { ...defaults.environment, ...props.lambdaOptions?.environment },
  };
}

function readDefaults(scope: Construct): ServiceLambdaDefaults {
  const defaults: unknown = scope.node.tryGetContext(SERVICE_LAMBDA_CONTEXT);
  if (defaults === undefined) return {};
  if (!isRecord(defaults)) {
    throw new Error(`${SERVICE_LAMBDA_CONTEXT} must be an object`);
  }

  for (const key of ['repositoryPrefix', 'tagOrDigest', 'logGroupPrefix']) {
    const value = defaults[key];
    if (value !== undefined && (typeof value !== 'string' || !value.trim())) {
      throw new Error(`${SERVICE_LAMBDA_CONTEXT}.${key} must be a non-empty string`);
    }
  }

  const { logRetentionDays, logGroupRemovalPolicy, environment } = defaults;
  if (logRetentionDays !== undefined &&
    (typeof logRetentionDays !== 'number' || !Object.values(logs.RetentionDays).includes(logRetentionDays))) {
    throw new Error(`${SERVICE_LAMBDA_CONTEXT}.logRetentionDays must be a CloudWatch Logs retention value`);
  }
  if (logGroupRemovalPolicy !== undefined && logGroupRemovalPolicy !== RemovalPolicy.RETAIN &&
    logGroupRemovalPolicy !== RemovalPolicy.DESTROY && logGroupRemovalPolicy !== RemovalPolicy.RETAIN_ON_UPDATE_OR_DELETE) {
    throw new Error(`${SERVICE_LAMBDA_CONTEXT}.logGroupRemovalPolicy must be retain, destroy, or retain-on-update-or-delete`);
  }
  if (environment !== undefined && (!isRecord(environment) || Object.values(environment).some((value) => typeof value !== 'string'))) {
    throw new Error(`${SERVICE_LAMBDA_CONTEXT}.environment must be an object with string values`);
  }

  return defaults as ServiceLambdaDefaults;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}
