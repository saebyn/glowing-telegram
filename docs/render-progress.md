# Render progress

Render progress measures how much of the normalized output timeline FFmpeg has encoded, based on its reported video frame count at 60 frames per second. The percentage is rounded down and capped at 99%. A job can remain at 0% while inputs download and at 99% while the output uploads. The completion transaction sets progress to 100% after a successful upload.

The worker publishes increasing values at most once every five seconds, scoped to the running render job, episode, tenant and assigned Batch job. A failed progress write is logged and does not fail the render. Missing or malformed FFmpeg progress is ignored; a render can therefore complete successfully without intermediate updates.

For the current Batch job, the completion handler validates the `RenderCompleted` event's `outputKey` (`new/renders/{attemptId}.mp4`) and saves it in `render_jobs.output_key`. It uses the same key to build the episode's playback URL. The job update, playback URL and usage record share one transaction. Duplicate or stale events cannot replace a completed job's key.

Before deploying the handler, ensure the `render_jobs` table has a nullable `output_key` column of type `TEXT`. Earlier renders keep their existing playback URLs and are not backfilled.
