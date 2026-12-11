# Reusable CDK constructs

This is a standalone TypeScript library for AWS CDK v2, used through its public
entry point, `@saebyn/glowing-telegram-cdk-constructs`. Glowing Telegram and
other host applications use the same interface. The CDK app in `../cdk/` may
depend on this package; this package must never depend on the app.

The package is intended for public distribution on npm. Constructs are added
incrementally.

## ServiceLambda

`ServiceLambda` runs an ECR image with JSON logging, a dedicated CloudWatch log
group, and active X-Ray tracing. Pass the ECR repository name as a string.
Supply an image tag or digest explicitly, or set a default in CDK context;
the construct does not assume `latest`.

```ts
import { ServiceLambda } from '@saebyn/glowing-telegram-cdk-constructs';

new ServiceLambda(stack, 'Worker', {
  repository: 'worker',
  tagOrDigest: 'v1',
});
```

To configure defaults once, add the following to `cdk.json`, or set the exported
`SERVICE_LAMBDA_CONTEXT` key on a parent scope before creating its children:

```json
{
  "context": {
    "@saebyn/glowing-telegram-cdk-constructs:serviceLambda": {
      "repositoryPrefix": "example",
      "tagOrDigest": "v1",
      "logGroupPrefix": "/example/lambda",
      "logRetentionDays": 7,
      "logGroupRemovalPolicy": "retain",
      "environment": { "LOG_LEVEL": "info" }
    }
  }
}
```

All context fields are optional. Omit trailing slashes in prefixes. The
repository prefix is prepended to the supplied name. When a log prefix is set,
the full log group name defaults to `<prefix>/<supplied-repository-name>-<construct-id>`
and must be unique in the account and region. Explicit settings take
precedence; environment variables merge by key, with `lambdaOptions.environment`
winning. Keep secrets out of context. Without a log prefix or an explicit name,
CloudFormation generates the log group name. Unless overridden, the group uses
CDK's default retention period and is retained on stack deletion.

## What belongs here

- **Reusable infrastructure behavior:** a construct should own a meaningful
  piece of wiring or policy that callers would otherwise have to reproduce.
  Don't wrap a CDK construct just to forward its props.
- **Media-specific capabilities with a host-neutral contract:** a construct can
  own job submission, retries, permissions, and failure routing. If it needs a
  particular event format or data schema, that contract must be intentionally
  shared, documented, and versioned. Turning a host's table names into props
  does not make its schema part of a shared contract.
- **Construct-owned runtime assets only:** small handlers that implement the
  construct's infrastructure behavior may be packaged with it. Workload
  implementations and their builds stay outside the package; accept compatible
  images or code assets from the caller.

Application stacks, environment discovery, deployment workflows, frontends,
host-specific schemas and migrations, and identity and tenancy policy stay
with the host. Use neutral names in shared code, docs, examples, and fixtures;
don't name specific external host applications.

## Implementation rules

1. **Make dependencies explicit.** Accept CDK interfaces for host-owned
   resources (e.g. `IBucket`, `IVpc`, `ISecret`) and props for image references
   and deployment settings. A construct may use a documented, namespaced CDK
   context key for optional defaults. Don't infer settings from environment
   variables, naming conventions, or checkout paths. Synthesis must not require
   AWS lookups, a repository checkout, or a workload build.
2. **Keep the public interface small.** Export constructs and their props from
   `src/index.ts`. Expose the resource handles callers actually need for
   composition. Prefer stable CDK v2 modules and keep CDK and `constructs` as
   peer dependencies.
3. **Use safe, composable defaults.** Use least-privilege grants, generated
   physical names by default, and stable child IDs. Allow explicit physical
   names where needed to adopt existing resources. Document resource ownership,
   grants, and other side effects. Don't silently add endpoints to a supplied
   VPC, open public access, or opt persistent data into deletion.
4. **Keep the npm artifact self-contained.** Include compiled JavaScript,
   declarations, and any library-owned runtime assets in the tarball. Resolve
   those assets from the installed package, not from the current directory or a
   path into the monorepo.

## Extracting a construct

- Move one construct (or just its reusable part) at a time. Leave host policy
  at the original call site or in a host-local adapter.
- Add synthesis assertions through the public interface. Cover multiple
  instances in the same stack where applicable. Extend the standalone consumer
  fixture as public constructs are added.
- Update existing call sites to import through the package's public entry
  point. Compare the before and after CloudFormation templates: preserve logical
  IDs, physical names, and behavior unless an explicit migration is part of the
  change. Treat resource replacements, new required permissions, and
  incompatible workload contracts as compatibility changes.

## Local validation

From this directory, run `npm ci`, `npm run build`, and `npm test`. The test
packs the library, installs the tarball into a temporary standalone app with
the CDK peers, and type-checks and synthesizes that app. It does not deploy
anything or require AWS credentials.
