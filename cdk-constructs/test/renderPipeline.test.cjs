const assert = require('node:assert/strict');
const { test } = require('node:test');
const { startRender, reportStatus } = require('../src/renderRuntime/handlers.cjs');

test('stages a database-free render manifest and submits its reference to Batch', async () => {
  const calls = [];
  let staged = false;
  const request = { renderId: 'render-1', cutList: { version: '1.0.0', inputMedia: [{}], outputTrack: [{}] } };
  const result = await startRender(request, {
    newAttemptId: () => '9382c7f4-28e5-406f-a669-b434e74fe4be',
    outputPrefix: 'renders/',
    stage: async (key, manifest) => {
      await Promise.resolve();
      staged = true;
      calls.push(['stage', key, manifest]);
    },
    submit: async (parameters) => {
      assert.ok(staged, 'the durable manifest must exist before submitting the job');
      calls.push(['submit', parameters]);
      return 'batch-job';
    },
    publish: async (status, detail) => calls.push(['publish', status, detail]),
  });
  assert.deepEqual(result, { batchJobId: 'batch-job' });
  const attempt = '9382c7f4-28e5-406f-a669-b434e74fe4be';
  assert.deepEqual(calls, [
    ['stage', `inputs/${attempt}.json`, {
      version: 1, renderId: 'render-1', cutList: request.cutList, outputKey: `renders/${attempt}.mp4`,
    }],
    ['submit', { attempt_id: attempt, render_id: 'render-1' }],
    ['publish', 'RenderSubmitted', { version: 1, renderId: 'render-1', batchJobId: 'batch-job' }],
  ]);
});

test('publishes terminal status for jobs that never start and completed artifacts', async () => {
  const events = [];
  const deps = {
    readResult: async (key) => {
      assert.equal(key, 'results/9382c7f4-28e5-406f-a669-b434e74fe4be/batch-job.json');
      return { version: 1, renderSeconds: 45 };
    },
    publish: async (status, detail) => events.push([status, detail]),
    outputPrefix: 'renders/',
  };
  const detail = {
    jobId: 'batch-job',
    parameters: { attempt_id: '9382c7f4-28e5-406f-a669-b434e74fe4be', render_id: 'render-1' },
  };
  await reportStatus({ source: 'aws.batch', detail: { ...detail, status: 'FAILED', statusReason: 'Could not start' } }, deps);
  await reportStatus({ source: 'aws.batch', detail: { ...detail, status: 'SUCCEEDED' } }, deps);
  assert.deepEqual(events, [
    ['RenderFailed', { version: 1, renderId: 'render-1', batchJobId: 'batch-job', reason: 'Could not start' }],
    ['RenderCompleted', {
      version: 1, renderId: 'render-1', batchJobId: 'batch-job', renderSeconds: 45,
      outputKey: 'renders/9382c7f4-28e5-406f-a669-b434e74fe4be.mp4',
    }],
  ]);
});

test('submits no job for invalid input and emits only bounded progress', async () => {
  for (const cutList of [
    { version: '2.0.0', inputMedia: [{}], outputTrack: [{}] },
    { version: '1.0.0', outputTrack: [{}] },
    { version: '1.0.0', inputMedia: [{}] },
  ]) {
    const result = await startRender({ renderId: 'render-1', cutList }, {
      stage: () => assert.fail('must validate first'),
      submit: () => assert.fail('must validate first'),
    });
    assert.deepEqual(result, { rejected: 'Invalid render cut list' });
  }
  const progress = { renderId: 'render-1', batchJobId: 'batch-job', percent: 50 };
  const publish = (type, detail) => assert.deepEqual([type, detail], ['RenderProgress', { version: 1, ...progress }]);
  await reportStatus(progress, { publish });
  await assert.rejects(reportStatus({ ...progress, percent: 100 }, { publish }), /progress/);
});

test('does not reject an accepted job when publishing its submission event fails', async (t) => {
  t.mock.method(console, 'error', () => {});
  const calls = [];
  const accepted = await startRender({
    renderId: 'render-1', cutList: { version: '1.0.0', inputMedia: [{}], outputTrack: [{}] },
  }, {
    outputPrefix: 'renders/',
    newAttemptId: () => '9382c7f4-28e5-406f-a669-b434e74fe4be',
    stage: async () => {},
    submit: async () => {
      calls.push('submit');
      return 'batch-job';
    },
    publish: async () => { throw new Error('EventBridge rejected the event'); },
    recordPublishFailure: async (type, detail) => calls.push([type, detail]),
  });
  assert.deepEqual(accepted, { batchJobId: 'batch-job' });
  assert.deepEqual(calls, [
    'submit',
    ['RenderSubmitted', { version: 1, renderId: 'render-1', batchJobId: 'batch-job' }],
  ]);
});

test('routes cancellation without staging or submitting a render', async () => {
  const cancel = async (jobId) => assert.equal(jobId, 'batch-job');
  await startRender({ operation: 'cancel', batchJobId: 'batch-job' }, { cancel });
  await assert.rejects(startRender({ operation: 'cancel', batchJobId: '../other-job' }, { cancel }), /Invalid Batch job ID/);
});
