const idPattern = /^[a-zA-Z0-9_-]{1,128}$/;
const attemptPattern = /^[a-f0-9-]{36}$/;

async function startRender(request, deps) {
  if (request.operation === 'cancel') {
    if (!idPattern.test(request.batchJobId ?? '')) throw new Error('Invalid Batch job ID');
    await deps.cancel(request.batchJobId);
    return {};
  }
  const { renderId, cutList } = request;
  if (typeof renderId !== 'string' || !renderId.trim() || renderId.length > 256) {
    return { rejected: 'Invalid render ID' };
  }
  if (cutList?.version !== '1.0.0' ||
      !Array.isArray(cutList.inputMedia) || !cutList.inputMedia.length ||
      !Array.isArray(cutList.outputTrack) || !cutList.outputTrack.length) {
    return { rejected: 'Invalid render cut list' };
  }
  const attemptId = deps.newAttemptId();
  await deps.stage(`inputs/${attemptId}.json`, {
    version: 1, renderId, cutList, outputKey: `${deps.outputPrefix}${attemptId}.mp4`,
  });
  const batchJobId = await deps.submit({ attempt_id: attemptId, render_id: renderId });
  if (!batchJobId) throw new Error('Batch did not return a job ID');
  const detail = { version: 1, renderId, batchJobId };
  try {
    await deps.publish('RenderSubmitted', detail);
  } catch (error) {
    // Batch already accepted the job. Never report a rejected submission or resubmit.
    console.error('Failed to publish RenderSubmitted', { detail, error });
    await deps.recordPublishFailure?.('RenderSubmitted', detail).catch(console.error);
  }
  return { batchJobId };
}

async function reportStatus(event, deps) {
  if (event.source !== 'aws.batch') {
    const { renderId, batchJobId, percent } = event;
    if (typeof renderId !== 'string' || !renderId.trim() || renderId.length > 256 ||
        !idPattern.test(batchJobId ?? '') || !Number.isInteger(percent) || percent < 1 || percent > 99) {
      throw new Error('Invalid render progress');
    }
    await deps.publish('RenderProgress', { version: 1, renderId, batchJobId, percent });
    return;
  }

  const { status, jobId: batchJobId, parameters, statusReason, container } = event.detail;
  if (status !== 'FAILED' && status !== 'SUCCEEDED') return;
  const { attempt_id: attemptId, render_id: renderId } = parameters ?? {};
  if (!idPattern.test(batchJobId ?? '') || !attemptPattern.test(attemptId ?? '') ||
      typeof renderId !== 'string' || !renderId.trim() || renderId.length > 256) {
    throw new Error('Batch event is missing render correlation');
  }
  const detail = { version: 1, renderId, batchJobId };
  if (status === 'FAILED') {
    const reason = statusReason || container?.reason || 'AWS Batch render job failed';
    await deps.publish('RenderFailed', { ...detail, reason: reason.slice(0, 4000) });
    return;
  }
  const result = await deps.readResult(`results/${attemptId}/${batchJobId}.json`);
  if (result.version !== 1 || !Number.isInteger(result.renderSeconds) || result.renderSeconds <= 0 ||
      result.renderSeconds > 2147483647) {
    throw new Error('Invalid render result manifest');
  }
  await deps.publish('RenderCompleted', {
    ...detail, renderSeconds: result.renderSeconds, outputKey: `${deps.outputPrefix}${attemptId}.mp4`,
  });
}

module.exports = { startRender, reportStatus };
