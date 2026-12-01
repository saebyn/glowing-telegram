# Recording HLS previews

Video ingestion publishes a standalone HLS media playlist for each physical
recording. It uses the existing recording transcode; publishing the playlist
does not add a second encode. Streams can continue grouping recordings and using
the existing aggregate playlist endpoint.

## Metadata and object layout

The recording's DynamoDB `VideoMetadata` item contains these HLS fields:

| Field | Value |
| --- | --- |
| `hls_playlist` | The raw S3 key of the completed playlist in the ingestion **output bucket**. |
| `video_frame_count` | The exact positive integer count of video frames in the recording's first video stream, preserved in the completed HLS encode. |
| `transcode` | The existing segment array with its `{ path, duration }` shape. |

All three fields and the completed HLS step version are written in the same
metadata update. `video_frame_count` is a DynamoDB Number and a JSON integer,
bounded by `9007199254740991` so JavaScript clients can represent it exactly.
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

The ingestor uploads every segment before uploading the completed VOD playlist,
then publishes the metadata references, measured frame count, and completed
step version. A failed transcode or upload must not publish metadata for partial output. The
playlist has HTTP content type `application/vnd.apple.mpegurl`; segments use
`video/MP2T`.

## Exact video frame count

The existing HLS encode supplies `video_frame_count` through FFmpeg's
machine-readable `-progress pipe:1` output. The ingestor does not run a second
decode to count frames, and it does not estimate the count from container
duration, audio duration, or a declared frame rate. An audio tail therefore
does not extend the video frame count.

The count relies on this specific pipeline: one selected video stream
(`0:v:0`), a scale filter, libx264 encoding, and `-fps_mode:v passthrough`.
These preserve a one-to-one correspondence between decoded source video
frames and encoded preview video frames. FFmpeg's terminal `frame` counter
reports that count. Changes to the video mapping, filters, codec, or frame
synchronization must revalidate this contract; an arbitrary output packet
counter is not a general-purpose frame counter for other pipelines.

Publication requires a successful process exit, a complete VOD playlist, and
a terminal `progress=end` record containing a positive frame count and zero
duplicated and dropped frames. Missing, malformed, ambiguous, or incomplete
counters fail ingestion. Progress is read continuously without retaining the
full log. FFmpeg runs with `-nostdin` to prevent interactive early completion
and `-xerror` to stop on errors instead of accepting repaired or partial media.
This stricter error handling also applies to mapped audio and timestamp/mux
errors; recordings that previously encoded with recoverable errors may need
repair before they can be ingested successfully.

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

The HLS ingestion step changes from `v1.2.0` to `v1.3.0`. On the next ingestion
of an existing recording whose other steps are current, only HLS reruns; audio,
keyframes, metadata, silence detection, and peaks retain their current results.
Independently stale or missing steps still follow the normal version checks.
Records completed with `v1.2.0` retain their playlist but have no measured
`video_frame_count` until successfully reingested. Records predating `v1.2.0`
also lack a standalone `hls_playlist`. Consumers must treat an absent count
as unknown. This change does not schedule jobs or automatically reprocess
existing recordings.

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
stream offset should appear. The completed transcode log includes
`video_frame_count`; compare it with independently decoded source and preview
counts when validating a new FFmpeg version or pipeline change:

```sh
ffprobe -v error -select_streams v:0 -count_frames \
  -show_entries stream=nb_read_frames -of json /path/to/recording.mkv
ffprobe -v error -select_streams v:0 -count_frames \
  -show_entries stream=nb_read_frames -of json "$recording_hls_dir/index.m3u8"
```

Opt-in regression tests compare the reported count with independently decoded
source and preview frames. They cover a recording with different audio/video
start times and a longer audio tail, plus a one-frame video-only recording at
`30000/1001` frames per second. The longer fixture also verifies preserved
elapsed video timing across multiple HLS segments:

```sh
cargo +stable test -p gt_ffmpeg --test recording_hls -- --ignored
```

The normal workspace test run skips these FFmpeg-dependent integration tests.
Pure unit tests cover terminal progress parsing, invalid or incomplete counts,
duplicate/drop rejection, numeric metadata publication, historical metadata
compatibility, and the HLS step-version transition without external media tools.

After an authorized rollout and successful ingestion:

1. Check that `hls_playlist` and `transcode[].path` refer to the same recording
   and `v1.3.0` directory, that the HLS completion version was updated, and that
   `video_frame_count` is a positive integer matching the completed encode and
   independently decoded video counts.
2. Fetch the encoded CloudFront playlist URL and one referenced segment. Verify
   successful responses and their respective HTTP content types.
3. Play the direct playlist from the intended browser origin and check CORS
   for both the manifest and segment requests. Include a recording whose
   stream-relative `start_time` is nonzero when checking local seeking.
4. Confirm the existing aggregate stream playlist still plays using its stored
   segment paths. Older records keep their existing fields until reingestion
   supplies `hls_playlist` and `video_frame_count` together.

The local commands above do not access AWS. Deployment and ingestion checks are
operator follow-up steps, not actions performed by this documentation.
