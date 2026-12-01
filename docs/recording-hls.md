# Recording HLS previews

Video ingestion publishes a standalone HLS media playlist for each physical
recording. It uses the existing recording transcode; publishing the playlist
does not add a second encode. Streams can continue grouping recordings and using
the existing aggregate playlist endpoint.

## Metadata and object layout

Each recorded segment has its own DynamoDB `VideoMetadata` item, keyed by the
source recording's S3 key. Its source and preview fields include:

| Field | Value |
| --- | --- |
| `hls_playlist` | The raw S3 key of the completed playlist in the ingestion **output bucket**. |
| `video_frame_count` | The exact number of video frames in this recorded segment, counted directly from the source recording. |
| `transcode` | The existing segment array with its `{ path, duration }` shape. |

The metadata step owns `video_frame_count` and the raw source `metadata`.
The HLS step owns `hls_playlist` and `transcode`. When both steps run, their
results and completion versions share the final metadata update. A metadata
refresh can also publish the count without generating new HLS output.
`video_frame_count` is a DynamoDB Number and a JSON integer, bounded by
`9007199254740991` so JavaScript clients can represent it exactly.
The shared video metadata schema and generated Rust/TypeScript types make the
playlist key and count optional for compatibility with older records.

With the configured `TRANSCODE_PREFIX=transcode`, HLS step version `v1.3.0`
publishes these objects:

```text
transcode/<full input key>/v1.3.0/index.m3u8
transcode/<full input key>/v1.3.0/000.ts
transcode/<full input key>/v1.3.0/001.ts
```

For example, source key `streams/session/recording.mkv` produces
`hls_playlist=transcode/streams/session/recording.mkv/v1.3.0/index.m3u8`.
Each `transcode[].path` names a segment in that same directory. The playlist
contains relative segment filenames such as `000.ts`, so each reference resolves
beside the playlist, within the same recording and version.

The ingestor verifies that the completed HLS encode has the same number of
video frames as the source probe before uploading any preview output. It then
uploads every HLS segment before uploading the completed VOD playlist and
publishes results after all requested ingestion steps succeed. A failed probe,
count comparison, transcode, or upload cannot publish a new preview reference.
The playlist has HTTP content type `application/vnd.apple.mpegurl`; segments use
`video/MP2T`.

## Exact video frame count

Source metadata extraction uses `ffprobe -count_frames` to decode the complete
recording and read its `nb_read_frames` counter. The first video track within
that file supplies `video_frame_count`, matching the HLS selection `0:v:0`.
This happens independently of HLS generation. It adds a full source decode to
the metadata step; the lightweight probe used to choose HLS audio mapping
does not perform frame counting.

The full probe retains all stream metadata, including audio. It does not
substitute a container-declared `nb_frames`, duration, frame rate, or an HLS
output count for the measured source count. A longer audio tail therefore
does not extend `video_frame_count`.

FFprobe runs with `-v error` and `-err_detect +explode`. A successful exit is
insufficient: a truncated recording can produce a positive partial count and
exit successfully while reporting an error on stderr. The probe rejects any
error-level stderr, a failed exit, invalid JSON, or a missing, zero, or unsafe
source count. Its output pipes are read concurrently, and the first reported
error terminates the probe without accumulating an unbounded error log.
Because all streams are decoded, errors in audio or other streams also reject
the counted metadata result.

The HLS encode separately reports its output count through FFmpeg's
machine-readable `-progress pipe:1` output. Its single-video-stream libx264
pipeline, scale filter, and `-fps_mode:v passthrough` are intended to preserve
every source video frame. Ingestion requires the actual completed output count
to equal the independently measured source count before uploading the preview.
An arbitrary output packet counter is not a general-purpose frame counter;
changes to the video mapping or codec must revalidate the HLS counter contract.

HLS validation also requires a successful process exit, a complete VOD
playlist, and a terminal `progress=end` record with zero duplicated and dropped
frames. Missing, malformed, ambiguous, or incomplete counters fail ingestion.
Progress is read continuously without retaining the full log. FFmpeg runs with
`-nostdin` and `-xerror`; mapped audio and timestamp/mux errors also fail the
encode. Recordings with recoverable media errors may require repair before
successful ingestion.

The count is independent of frame-rate detection and does not assert that a
recording has a constant frame rate. Existing frame-rate declarations remain
unchanged.

## Timeline and reprocessing

The playlist covers one recording, with playback positions measured as elapsed
time within that recording. Ingestion passes no stream timestamp offset to the
HLS helper. A recording's `start_time` within its parent stream is organizational
metadata; consumers must not add it when seeking in this preview. Clip bounds
for this source therefore use recording-local positions.

Video timestamp passthrough preserves the recording's frames and cadence when
audio and video start at different times. Raw MPEG-TS transport timestamps need
not start at zero; compare elapsed content timing when validating alignment.

The metadata step changes from `v1.0.0` to `v1.1.0`, and HLS changes from
`v1.2.0` to `v1.3.0`. On the next ingestion of a previously completed recording,
source metadata and HLS rerun; current audio, keyframes, silence detection, and
peaks retain their results. Every HLS rerun refreshes source metadata so its
comparison uses a freshly measured count. A stale metadata step can also rerun
on its own when HLS is already current.

Independently stale or missing steps still follow the normal version checks.
Older records retain their existing fields until successful reingestion.
The count becomes available after the source metadata step completes; it is
not derived from a stored preview. Records predating HLS `v1.2.0` also lack a
standalone `hls_playlist`. Consumers must treat an absent count as unknown.
This change does not schedule jobs or automatically reprocess existing recordings.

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
stream offset should appear. The local helper logs the HLS output frame count;
compare it with independently decoded source and preview counts when validating
a new FFmpeg version or pipeline change:

```sh
ffprobe -v error -select_streams v:0 -count_frames \
  -show_entries stream=nb_read_frames -of json /path/to/recording.mkv
ffprobe -v error -select_streams v:0 -count_frames \
  -show_entries stream=nb_read_frames -of json "$recording_hls_dir/index.m3u8"
```

Opt-in regression tests measure source metadata before creating HLS output,
then compare the source count with independently decoded frames and the
completed preview. They cover a recording with different audio/video start
times and a longer audio tail, plus a one-frame video-only recording at
`30000/1001` frames per second. The longer fixture also verifies preserved
audio metadata, rejection of a truncated source and a mismatched preview
count, and elapsed video timing across multiple HLS segments:

```sh
cargo +stable test -p gt_ffmpeg --test recording_hls -- --ignored
```

The normal workspace test run skips these FFmpeg-dependent integration tests.
Pure unit tests cover source count selection and validation, terminal progress
parsing, preview count mismatch, duplicate/drop rejection, source metadata
publication without HLS, historical metadata compatibility, and step-version
dependencies without external media tools.

After an authorized rollout and successful ingestion:

1. Check that `hls_playlist` and `transcode[].path` refer to the same recording
   and `v1.3.0` directory, that the HLS completion version was updated, and that
   the source metadata version is `v1.1.0`, and `video_frame_count` is a positive
   integer matching the source's decoded video count and the validated preview.
2. Fetch the encoded CloudFront playlist URL and one referenced segment. Verify
   successful responses and their respective HTTP content types.
3. Play the direct playlist from the intended browser origin and check CORS
   for both the manifest and segment requests. Include a recording whose
   stream-relative `start_time` is nonzero when checking local seeking.
4. Confirm the existing aggregate stream playlist still plays using its stored
   segment paths. Older records keep their existing fields until their
   corresponding ingestion steps supply updated source metadata and previews.

The local commands above do not access AWS. Deployment and ingestion checks are
operator follow-up steps, not actions performed by this documentation.
