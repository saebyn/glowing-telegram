import * as library from '@saebyn/glowing-telegram-cdk-constructs';
import { App, Stack } from 'aws-cdk-lib';
import { CfnBucket } from 'aws-cdk-lib/aws-s3';

// Load the installed library at runtime even before it has a construct to instantiate.
void library;

const app = new App({ outdir: 'cdk.out' });
const stack = new Stack(app, 'ConsumerStack');
new CfnBucket(stack, 'SmokeTestBucket');
app.synth();
