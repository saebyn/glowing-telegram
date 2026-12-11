const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const { copyFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join, resolve } = require('node:path');
const { test } = require('node:test');
const { name, devDependencies } = require('../package.json');

test('the packed package can be type-checked and loaded by a standalone CDK app', (t) => {
  const packageDir = resolve(__dirname, '..');
  const consumerDir = mkdtempSync(join(tmpdir(), 'cdk-constructs-consumer-'));
  t.after(() => rmSync(consumerDir, { recursive: true, force: true }));

  const npmCli = process.env.npm_execpath;
  assert.ok(npmCli, 'Run the package test with npm test');
  const runNode = (args, cwd, stdio = 'inherit') =>
    execFileSync(process.execPath, args, { cwd, stdio, encoding: 'utf8' });

  const [{ filename, files }] = JSON.parse(runNode(
    [npmCli, 'pack', '--json', '--pack-destination', consumerDir],
    packageDir,
    ['ignore', 'pipe', 'inherit'],
  ));
  const allowedRootFiles = ['package.json', 'README.md', 'LICENSE'];
  for (const { path } of files) {
    assert.ok(path.startsWith('dist/') || allowedRootFiles.includes(path), `Unexpected package file: ${path}`);
  }

  writeFileSync(join(consumerDir, 'package.json'), JSON.stringify({ private: true }));
  copyFileSync(join(packageDir, 'fixtures', 'consumer.ts'), join(consumerDir, 'consumer.ts'));
  runNode([
    npmCli, 'install', '--ignore-scripts', '--no-audit', '--no-fund', '--prefer-offline',
    join(consumerDir, filename),
    `aws-cdk-lib@${devDependencies['aws-cdk-lib']}`,
    `constructs@${devDependencies.constructs}`,
    `@types/node@${require('@types/node/package.json').version}`,
  ], consumerDir);

  runNode([
    require.resolve('typescript/bin/tsc'),
    '--strict', '--target', 'ES2020', '--module', 'Node16', 'consumer.ts',
  ], consumerDir);
  runNode(['consumer.js'], consumerDir);
  const runtime = join(consumerDir, 'node_modules', name, 'dist', 'renderRuntime', 'index.cjs');
  runNode(['-e', `
    const assert = require('node:assert/strict');
    const runtime = require(process.argv[1]);
    assert.equal(typeof runtime.start, 'function');
    assert.equal(typeof runtime.report, 'function');
  `, runtime], consumerDir);

  const template = JSON.parse(readFileSync(join(consumerDir, 'cdk.out', 'ConsumerStack.template.json'), 'utf8'));
  const lambdas = Object.values(template.Resources).filter(({ Type }) => Type === 'AWS::Lambda::Function');
  assert.ok(lambdas.length > 0, 'The standalone app synthesized a Lambda');
});
