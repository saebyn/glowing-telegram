# Recording HLS previews

Video ingestion publishes a standalone HLS media playlist for each physical
recording. It uses the existing recording transcode; publishing the playlist
does not add a second encode. Streams can continue grouping recordings and using
the existing aggregate playlist endpoint.

## Metadata and object layout

The recording's DynamoDB `VideoMetadata` item gains `hls_playlist`, an S3 key in
the ingestion **output bucket**, not a URL or a source-bucket key. The existing
`transcode` array keeps its `{ path, duration }` shape so the stream and project
playlist consumers continue working. Both fields are written in the same
metadata update.

With the configured `TRANSCODE_PREFIX=transcode`, HLS step version `v1.2.0`
publishes these objects:

```text
transcode/<full input key>/v1.2.0/index.m3u8
transcode/<full input key>/v1.2.0/000.ts
transcode/<full input key>/v1.2.0/001.ts
```

For example, source key `streams/session/recording.mkv` produces
`hls_playlist=transcode/streams/session/recording.mkv/v1.2.0/index.m3u8`.
Each `transcode[].path` names a segment in that same directory. The playlist
contains relative segment filenames such as `000.ts`, so each reference resolves
beside the playlist, within the same recording and version.

The ingestor uploads every segment before uploading the completed VOD playlist,
then publishes the metadata reference and completed step version. A failed
transcode or upload must not publish a new reference to partial output. The
playlist has HTTP content type `application/vnd.apple.mpegurl`; segments use
`video/MP2T`.

## Timeline and reprocessing

The playlist covers one recording, with playback positions measured as elapsed
time within that recording. Ingestion passes no stream timestamp offset to the
HLS helper. A recording's `start_time` within its parent stream is organizational
metadata; consumers must not add it when seeking in this preview. Clip bounds
for this source therefore use recording-local positions.

Video timestamp passthrough preserves the recording's frames and cadence when
audio and video start at different times. Raw MPEG-TS transport timestamps need
not start at zero; compare elapsed content timing when validating alignment.

The HLS ingestion step changes from `v1.1.0` to `v1.2.0`. On the next ingestion
of an existing recording whose other steps are current, only HLS reruns; audio,
keyframes, metadata, silence detection, and peaks retain their current results.
Independently stale or missing steps still follow the normal version checks.
Older records have no `hls_playlist` until successfully reingested. This change
does not schedule jobs or automatically reprocess existing recordings.

Outputs are treated as immutable for a given source key and HLS step version.
The versioned directory prevents a new step version from reusing cached media
URLs. Replacing source bytes under the same key, or changing settings that alter
HLS output, requires a new HLS step version; retries within a version assume the
same source and settings. Consumers should use the stored `hls_playlist` value
rather than reconstructing a versioned path.

## Media URL and browser access

These objects use the media CloudFront distribution's existing default S3
origin. They do not use the `/playlist/*` Lambda route. Construct the public URL
from the media distribution base URL and the stored key, percent-encoding each
key component while preserving the `/` separators:

```python
from urllib.parse import quote

def recording_hls_url(media_base_url: str, key: str) -> str:
    encoded_key = "/".join(quote(part, safe="") for part in key.split("/"))
    return media_base_url.rstrip("/") + "/" + encoded_key
```

For example, a space in a key becomes `%20`; a literal `%` becomes `%25`.
Relative segment requests remain on the same media origin.

The current media response policy allows `http://localhost:5173` and the GT
frontend's HTTPS origin. Other browser clients must check their actual origin
and add it to the configured allowlist if different. The same policy
applies to the playlist and its segments. This ingestion change does not modify
the distribution or its access policy.

## Manual validation

The local helper requires `ffmpeg` and `ffprobe` on `PATH`. From the repository
root, use a local recording and a fresh output directory; omit `--offset`:

```sh
recording_hls_dir="$(mktemp -d)"
cargo +stable run -p gt_ffmpeg -- /path/to/recording.mkv "$recording_hls_dir"
cat "$recording_hls_dir/index.m3u8"
ffmpeg -v error -i "$recording_hls_dir/index.m3u8" -f null -
```

Confirm the playlist declares VOD, ends with `#EXT-X-ENDLIST`, references only
relative segment filenames, and decodes through the recording's end. Check
playback near the beginning and end against the original recording; no parent
stream offset should appear.

An opt-in regression test generates a short recording with different audio and
video start times and checks that the preview preserves its video frames and
elapsed timing:

```sh
cargo +stable test -p gt_ffmpeg --test recording_hls -- --ignored
```

The normal workspace test run skips this FFmpeg-dependent integration test.

After an authorized rollout and successful ingestion:

1. Check that `hls_playlist` and `transcode[].path` refer to the same recording
   and `v1.2.0` directory, and that the HLS completion version was updated.
2. Fetch the encoded CloudFront playlist URL and one referenced segment. Verify
   successful responses and their respective HTTP content types.
3. Play the direct playlist from the intended browser origin and check CORS
   for both the manifest and segment requests. Include a recording whose
   stream-relative `start_time` is nonzero when checking local seeking.
4. Confirm the existing aggregate stream playlist still plays using its stored
   segment paths. Older records should remain unavailable as standalone previews
   until reingestion has supplied `hls_playlist`.

The local commands above do not access AWS. Deployment and ingestion checks are
operator follow-up steps, not actions performed by this documentation.
