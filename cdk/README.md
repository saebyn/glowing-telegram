# Welcome to your CDK TypeScript project

The CDK CLI requires Node.js 22 or newer. CI uses Node.js 24 for synthesis
and deployment.

The `cdk.json` file tells the CDK Toolkit how to execute your app.

For constructs intended to work in multiple host applications, see the
[reusable constructs package and extraction rules](../cdk-constructs/README.md).
Build that package (`cd ../cdk-constructs && npm ci && npm run build`) before
running `npm ci` in this directory. Reinstall here after rebuilding the
library to pick up local changes.

[`cdk.json`](cdk.json) defines the static `ServiceLambda` defaults, including
the application's ECR namespace and CloudWatch log settings. The deployment's
`IMAGE_VERSION` is passed explicitly through `tagOrDigest` and overrides the
default image tag when set.

## Useful commands

* `npm run build`   compile typescript to js
* `npm run watch`   watch for changes and compile
* `npm run test`    perform the jest unit tests
* `npx cdk deploy`  deploy this stack to your default AWS account/region
* `npx cdk diff`    compare deployed stack with current state
* `npx cdk synth`   emits the synthesized CloudFormation template
