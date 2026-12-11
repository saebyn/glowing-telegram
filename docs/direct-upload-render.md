# Direct-upload episode rendering

`DirectUploadRender` is opt-in. No existing GT stacks construct it. Give it
the host's upload bucket and region, the existing archive and render-output
buckets, the database and VPC, a compatible CPU Batch queue, and an explicit
image for `render_job_direct`. The VPC must already provide Secrets Manager,
Batch, and database connectivity. The worker's Batch task also needs S3 access
in both source regions.

- Build the standalone image target with `docker buildx bake render_job_direct`.
- The construct reuses the existing `pipeline` and `render-job-status-handler`
  images in separate Lambda resources. It exports `DirectUploadRenderPipelineArn`
  for the host API to allowlist when enabling native-source rendering.
- The request is unchanged: `{ operation: "startRender", tenantId, episodeId,
  renderJobId }`. CutList 1.0.0 still stores exact half-open, recording-local
  frames and the original literal `s3Location` key. The worker uses the same
  FFmpeg options and output path as `render_job_new`.
- The worker joins each key through the tenant-owned approved episode's saved
  placements and recording. A selected segment without native provenance uses
  the configured archive bucket. A selected native segment must match a
  completed upload owned by the same tenant, in the configured landing
  bucket/region, with its verified ETag. Ambiguous or missing input provenance
  fails closed.
- The worker fetches the original bytes into job-local scratch with `If-Match`.
  If lifecycle deleted the object after API admission or the bytes no longer
  match, the render job fails with a re-upload instruction. It never falls
  back to the archive or previews for a native object, and never writes an
  original back to S3.

Run with a Streamosaic database that includes its native-ingestion migration.
Refs [Streamosaic #208](https://github.com/saebyn/streamosaic/issues/208).
