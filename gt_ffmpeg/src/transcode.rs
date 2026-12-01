use std::process::Stdio;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};

use crate::ffprobe::{self, MAX_VIDEO_FRAME_COUNT};

type Result<T> =
    std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug)]
pub struct HLSEntry {
    pub path: String,
    pub duration: f64,
}

#[derive(Debug)]
pub struct HLSOutput {
    /// Local path of the complete media playlist, with relative segment URIs.
    pub playlist_path: String,
    pub segments: Vec<HLSEntry>,
    /// Video frames emitted by the completed HLS encode. Compare this with
    /// the independently measured source count before publishing the preview.
    pub video_frame_count: u64,
}

impl HLSOutput {
    /// Require the preview to preserve the source recording's frame count.
    ///
    /// # Errors
    /// Rejects an invalid source count or a preview with a different count.
    pub fn validate_video_frame_count(&self, source_count: u64) -> Result<()> {
        if source_count == 0 || source_count > MAX_VIDEO_FRAME_COUNT {
            return Err("source video frame count must be a positive safe JSON integer".into());
        }
        if self.video_frame_count != source_count {
            return Err(format!(
                "HLS video frame count {} does not match source count {source_count}",
                self.video_frame_count,
            )
            .into());
        }
        Ok(())
    }
}

/// Transcode a video into HLS format.
/// Return the generated VOD playlist, its segment files, and video frame count.
/// # Arguments
/// * `temp_dir` - The temporary directory to store the transcoded files.
/// * `input` - The input video file.
/// * `offset` - The offset in seconds to treat the input video as starting from.
/// # Returns
/// The playlist path, segment paths and durations, and exact video frame count.
/// # Errors
/// This function will return an error if the transcoding process fails.
#[tracing::instrument]
pub async fn hls(
    temp_dir: &str,
    input: &str,
    offset: Option<f64>,
) -> Result<HLSOutput> {
    tracing::info!("transcode::hls");

    let hls_segment_format = format!("{}/%03d.ts", temp_dir);
    let hls_playlist_path = format!("{}/index.m3u8", temp_dir);
    let input_metadata = ffprobe::probe(input).await?;
    let stereo_audio_stream_indexes =
        stereo_audio_stream_indexes(&input_metadata);

    let mut command = Command::new("ffmpeg");

    if let Some(offset) = offset {
        // change the PTS of the video to start from the offset
        // so that the HLS segments start from the offset, as these
        // segments will be used to create the HLS playlist separately
        // from the playlist created by FFmpeg
        command.arg("-output_ts_offset").arg(offset.to_string());
    }

    command
        .arg("-hide_banner") // hides FFmpeg banners for cleaner logs
        .arg("-nostdin") // interactive quit must not publish a partial recording
        .arg("-nostats")
        .arg("-xerror") // fail instead of publishing output after media errors
        .arg("-progress")
        .arg("pipe:1") // reserve stdout for machine-readable progress
        .arg("-i") // flag to specify input video file
        .arg(input); // input video file

    let joined_four_channel_output =
        build_joined_four_channel_output(&stereo_audio_stream_indexes);
    let audio_bitrate = if joined_four_channel_output.is_some() {
        "512k"
    } else {
        "128k"
    };

    if let Some(joined_audio_output) = &joined_four_channel_output {
        command
            .arg("-filter_complex")
            .arg(&joined_audio_output.filter)
            .arg("-map")
            .arg("0:v:0")
            .arg("-map")
            .arg(&joined_audio_output.label);
    } else {
        command.arg("-map").arg("0:v:0").arg("-map").arg("0:a:0?");
    }

    command
        .arg("-c:v") // choose video codec
        .arg("libx264") // use x264 for H.264 encoding
        .arg("-preset") // sets encoding speed vs. compression tradeoff
        .arg("veryfast")
        .arg("-tune") // optimizes for specific usage
        .arg("zerolatency") // reduces latency for streaming
        .arg("-crf") // sets constant rate factor for quality
        .arg("30") // 0-51, lower is better quality. 23 is default
        // Preserve source frames when audio and video start at different
        // timestamps; automatic synchronization can duplicate or drop frames.
        .arg("-fps_mode:v")
        .arg("passthrough")
        .arg("-vf") // sets video filter
        .arg("scale=-2:480") // scales to 480p while maintaining aspect ratio
        .arg("-c:a") // choose audio codec
        .arg("aac")
        .arg("-b:a") // sets audio bitrate
        .arg(audio_bitrate)
        .arg("-ar") // sets audio sampling rate
        .arg("44100");

    if joined_four_channel_output.is_some() {
        command
            .arg("-ac") // output joined audio as four channels
            .arg("4");
    } else {
        command
            .arg("-ac") // sets number of audio channels
            .arg("2");
    }

    let mut child = command
        .arg("-f") // sets output format
        .arg("hls")
        .arg("-hls_playlist_type")
        .arg("vod")
        .arg("-hls_time") // duration per segment in seconds
        .arg("4")
        .arg("-hls_list_size") // sets maximum number of segments in playlist
        .arg("0")
        .arg("-hls_segment_filename") // naming pattern for segments
        .arg(hls_segment_format)
        .arg(hls_playlist_path.clone())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;

    // Drain progress continuously so long recordings do not accumulate logs
    // in memory or block the encoder on a full pipe. This pipeline maps exactly
    // one video stream and uses libx264, so the final counter measures encoded
    // preview frames. The ingestor compares it with its source-probe count;
    // it does not use this output counter as source metadata.
    let stdout = child.stdout.take().ok_or("missing FFmpeg progress pipe")?;
    let mut lines = BufReader::new(stdout).lines();
    let mut progress = HlsProgress::default();
    while let Some(line) = lines.next_line().await? {
        progress.push_line(&line)?;
    }

    let status = child.wait().await?;
    if !status.success() {
        return Err(
            format!("HLS transcode failed with status {}", status).into()
        );
    }
    let video_frame_count = progress.finish()?;

    // read the HLS playlist to get the list of transcoded files and their durations
    let playlist = tokio::fs::read_to_string(&hls_playlist_path).await?;
    let segments = parse_hls_playlist(temp_dir, &playlist)?;
    tracing::info!(video_frame_count, "Completed recording HLS transcode");

    Ok(HLSOutput {
        playlist_path: hls_playlist_path,
        segments,
        video_frame_count,
    })
}

/// Read FFmpeg's `-progress` records without accepting a partial last record
/// or borrowing counters from an earlier one. Only the terminal record can
/// supply the count, and a successful process exit is required separately.
#[derive(Default)]
struct HlsProgress {
    frame: Option<u64>,
    dup_frames: Option<u64>,
    drop_frames: Option<u64>,
    completed_frame_count: Option<u64>,
}

impl HlsProgress {
    fn push_line(&mut self, line: &str) -> Result<()> {
        let line = line.trim();
        if line.is_empty() {
            return Ok(());
        }
        if self.completed_frame_count.is_some() {
            return Err(
                "FFmpeg progress continued after its terminal record".into()
            );
        }

        let (key, value) =
            line.split_once('=').ok_or("invalid FFmpeg progress line")?;
        let key = key.trim();
        let value = value.trim();

        if key == "progress" {
            match value {
                "continue" => {
                    self.frame = None;
                    self.dup_frames = None;
                    self.drop_frames = None;
                }
                "end" => {
                    let frame =
                        self.frame.ok_or("missing final video frame count")?;
                    if frame == 0 || frame > MAX_VIDEO_FRAME_COUNT {
                        return Err("final video frame count must be a positive safe JSON integer".into());
                    }
                    if self.dup_frames != Some(0)
                        || self.drop_frames != Some(0)
                    {
                        return Err("final progress must confirm no duplicated or dropped video frames".into());
                    }
                    self.completed_frame_count = Some(frame);
                }
                _ => return Err("invalid FFmpeg progress state".into()),
            }
            return Ok(());
        }

        let counter = match key {
            "frame" => &mut self.frame,
            "dup_frames" => &mut self.dup_frames,
            "drop_frames" => &mut self.drop_frames,
            _ => return Ok(()),
        };
        if counter.is_some() {
            return Err(
                format!("duplicate FFmpeg progress counter: {key}").into()
            );
        }
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(
                format!("invalid FFmpeg progress counter: {key}").into()
            );
        }
        *counter = Some(value.parse()?);
        Ok(())
    }

    fn finish(self) -> Result<u64> {
        self.completed_frame_count.ok_or_else(|| {
            "missing complete final FFmpeg progress record".into()
        })
    }
}

/// Read only the complete, relative-URI MPEG-TS playlists produced above.
/// Reject partial output before an uploader can publish it.
fn parse_hls_playlist(
    temp_dir: &str,
    playlist: &str,
) -> Result<Vec<HLSEntry>> {
    if playlist.lines().next() != Some("#EXTM3U")
        || playlist.lines().last() != Some("#EXT-X-ENDLIST")
    {
        return Err("HLS output must be a complete media playlist".into());
    }

    let mut files = Vec::new();
    let mut next_duration = None;
    for line in playlist.lines() {
        if let Some(value) = line.strip_prefix("#EXTINF:") {
            if next_duration.is_some() {
                return Err("HLS segment is missing its URI".into());
            }
            let duration = value.split(',').next().unwrap().parse::<f64>()?;
            if !duration.is_finite() || duration <= 0.0 {
                return Err(
                    "HLS segment duration must be finite and positive".into(),
                );
            }
            next_duration = Some(duration);
        } else if !line.is_empty() && !line.starts_with('#') {
            // The playlist and segments are uploaded into the same directory.
            // Absolute paths, nested paths, and external URLs cannot use that
            // publication contract.
            if !line.ends_with(".ts")
                || std::path::Path::new(line)
                    .file_name()
                    .and_then(|s| s.to_str())
                    != Some(line)
            {
                return Err(
                    "HLS segment URI must be a local .ts filename".into()
                );
            }
            let duration = next_duration
                .take()
                .ok_or("HLS segment is missing its duration")?;
            files.push(HLSEntry {
                path: format!("{temp_dir}/{line}"),
                duration,
            });
        }
    }

    if files.is_empty() || next_duration.is_some() {
        return Err(
            "HLS output has no segments or an incomplete segment".into()
        );
    }

    Ok(files)
}

fn stereo_audio_stream_indexes(
    input_metadata: &ffprobe::FFProbeOutput,
) -> Vec<u32> {
    input_metadata
        .streams
        .iter()
        .filter(|stream| {
            stream.codec_type == "audio"
                && stream.channels == Some(2)
                && stream.channel_layout.as_deref() == Some("stereo")
        })
        .map(|stream| stream.index)
        .collect()
}

struct JoinedAudioOutput {
    filter: String,
    label: String,
}

fn build_joined_four_channel_output(
    stereo_audio_stream_indexes: &[u32],
) -> Option<JoinedAudioOutput> {
    if stereo_audio_stream_indexes.len() != 4 {
        return None;
    }

    let mut filter_parts = Vec::with_capacity(5);
    let mut mono_labels = Vec::with_capacity(4);

    for (output_index, stream_index) in
        stereo_audio_stream_indexes.iter().enumerate()
    {
        let mono_label = format!("m{output_index}");
        filter_parts.push(format!(
            "[0:{stream_index}]pan=mono|c0=.5*c0+.5*c1[{mono_label}]"
        ));
        mono_labels.push(format!("[{mono_label}]"));
    }

    let output_label = "aout".to_string();
    filter_parts.push(format!(
        "{}join=inputs=4:channel_layout=4.0[{output_label}]",
        mono_labels.join("")
    ));

    Some(JoinedAudioOutput {
        filter: filter_parts.join(";"),
        label: format!("[{output_label}]"),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        HLSOutput, HlsProgress, MAX_VIDEO_FRAME_COUNT, Result,
        build_joined_four_channel_output, parse_hls_playlist,
    };

    #[test]
    fn validates_preview_count_against_independently_counted_source() {
        let output = HLSOutput {
            playlist_path: "recording/index.m3u8".to_string(),
            segments: vec![],
            video_frame_count: 270,
        };

        assert!(output.validate_video_frame_count(270).is_ok());
        for source_count in [0, 269, 271, MAX_VIDEO_FRAME_COUNT + 1] {
            assert!(output.validate_video_frame_count(source_count).is_err());
        }
    }

    fn read_progress(progress: &str) -> Result<u64> {
        let mut reader = HlsProgress::default();
        for line in progress.lines() {
            reader.push_line(line)?;
        }
        reader.finish()
    }

    #[test]
    fn reads_only_the_completed_video_frame_count() {
        let progress = "frame=0\nfps=0.00\ndup_frames=0\ndrop_frames=0\nprogress=continue\n\
frame=122\nstream_0_0_q=24.0\ndup_frames=0\ndrop_frames=0\nprogress=continue\n\
frame=  270\r\nfps=0.00\r\nbitrate=N/A\r\ntotal_size=N/A\r\n\
out_time=00:00:05.000000\r\ndup_frames=0\r\ndrop_frames=0\r\n\
speed=5.5x\r\nprogress=end\r\n\r\n";

        assert_eq!(read_progress(progress).unwrap(), 270);
    }

    #[test]
    fn accepts_one_frame_and_the_largest_exact_json_integer() {
        for count in [1, MAX_VIDEO_FRAME_COUNT] {
            let progress = format!(
                "frame={count}\ndup_frames=0\ndrop_frames=0\nprogress=end\n"
            );
            assert_eq!(read_progress(&progress).unwrap(), count);
        }
    }

    #[test]
    fn rejects_missing_or_incomplete_final_progress() {
        for progress in [
            "",
            "frame=270\ndup_frames=0\ndrop_frames=0\n",
            "frame=270\ndup_frames=0\ndrop_frames=0\nprogress=continue\n",
            "progress=end\n",
            "dup_frames=0\ndrop_frames=0\nprogress=end\n",
            "frame=270\ndrop_frames=0\nprogress=end\n",
            "frame=270\ndup_frames=0\nprogress=end\n",
            // Final records cannot inherit a missing counter from earlier ones.
            "frame=270\ndup_frames=0\ndrop_frames=0\nprogress=continue\ndup_frames=0\ndrop_frames=0\nprogress=end\n",
            "frame=270\ndup_frames=0\ndrop_frames=0\nprogress=continue\nframe=270\nprogress=end\n",
        ] {
            assert!(read_progress(progress).is_err(), "accepted {progress:?}");
        }
    }

    #[test]
    fn rejects_invalid_final_video_frame_counts() {
        for count in [
            "",
            "0",
            "-1",
            "+1",
            "1.5",
            "NaN",
            "N/A",
            "1_000",
            "9007199254740992",
            "18446744073709551616",
        ] {
            let progress = format!(
                "frame={count}\ndup_frames=0\ndrop_frames=0\nprogress=end\n"
            );
            assert!(read_progress(&progress).is_err(), "accepted {count:?}");
        }
    }

    #[test]
    fn rejects_dropped_duplicated_or_invalid_frame_counters() {
        for (duplicates, drops) in [
            ("1", "0"),
            ("0", "1"),
            ("-1", "0"),
            ("0", "1.0"),
            ("N/A", "0"),
            ("0", "18446744073709551616"),
        ] {
            let progress = format!(
                "frame=270\ndup_frames={duplicates}\ndrop_frames={drops}\nprogress=end\n"
            );
            assert!(
                read_progress(&progress).is_err(),
                "accepted {progress:?}"
            );
        }
    }

    #[test]
    fn rejects_ambiguous_or_malformed_progress() {
        for progress in [
            "frame=270\nframe=271\ndup_frames=0\ndrop_frames=0\nprogress=end\n",
            "frame=270\ndup_frames=0\ndup_frames=0\ndrop_frames=0\nprogress=end\n",
            "frame=270\ndup_frames=0\ndrop_frames=0\ndrop_frames=0\nprogress=end\n",
            "frame 270\ndup_frames=0\ndrop_frames=0\nprogress=end\n",
            "frame=270\ndup_frames=0\ndrop_frames=0\nprogress=unknown\n",
            "frame=270\ndup_frames=0\ndrop_frames=0\nprogress=end\nprogress=end\n",
            "frame=270\ndup_frames=0\ndrop_frames=0\nprogress=end\nframe=271\n",
        ] {
            assert!(read_progress(progress).is_err(), "accepted {progress:?}");
        }
    }

    #[test]
    fn reads_recording_playlist_without_changing_segment_durations() {
        let playlist = "#EXTM3U\n\
#EXT-X-VERSION:3\n\
#EXT-X-TARGETDURATION:4\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-PLAYLIST-TYPE:VOD\n\
#EXTINF:4.000000,\n\
000.ts\n\
#EXTINF:0.250000,\n\
001.ts\n\
#EXT-X-ENDLIST\n";

        let segments = parse_hls_playlist("/tmp/recording", playlist).unwrap();

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].path, "/tmp/recording/000.ts");
        assert_eq!(segments[0].duration, 4.0);
        assert_eq!(segments[1].path, "/tmp/recording/001.ts");
        assert_eq!(segments[1].duration, 0.25);
    }

    #[test]
    fn rejects_empty_or_partial_playlists() {
        for playlist in [
            "",
            "#EXTM3U\n#EXT-X-ENDLIST\n",
            "#EXTM3U\n#EXTINF:4,\n000.ts\n",
            "#EXTM3U\n#EXTINF:4,\n#EXT-X-ENDLIST\n",
            "#EXTM3U\n000.ts\n#EXT-X-ENDLIST\n",
            "#EXTM3U\n#EXTINF:4,\n#EXTINF:4,\n000.ts\n#EXT-X-ENDLIST\n",
        ] {
            assert!(parse_hls_playlist("/tmp/recording", playlist).is_err());
        }
    }

    #[test]
    fn rejects_segment_references_outside_the_recording_directory() {
        for uri in [
            "/tmp/000.ts",
            "../000.ts",
            "other/000.ts",
            "https://example.com/000.ts",
        ] {
            let playlist =
                format!("#EXTM3U\n#EXTINF:4,\n{uri}\n#EXT-X-ENDLIST\n");
            assert!(parse_hls_playlist("/tmp/recording", &playlist).is_err());
        }
    }

    #[test]
    fn rejects_invalid_segment_durations() {
        for duration in ["0", "-1", "NaN", "inf", "not-a-number"] {
            let playlist = format!(
                "#EXTM3U\n#EXTINF:{duration},\n000.ts\n#EXT-X-ENDLIST\n"
            );
            assert!(parse_hls_playlist("/tmp/recording", &playlist).is_err());
        }
    }

    #[test]
    fn builds_four_channel_join_filter() {
        assert_eq!(
            build_joined_four_channel_output(&[1, 2, 3, 4])
                .map(|output| (output.filter, output.label)),
            Some((
                "[0:1]pan=mono|c0=.5*c0+.5*c1[m0];\
[0:2]pan=mono|c0=.5*c0+.5*c1[m1];\
[0:3]pan=mono|c0=.5*c0+.5*c1[m2];\
[0:4]pan=mono|c0=.5*c0+.5*c1[m3];\
[m0][m1][m2][m3]join=inputs=4:channel_layout=4.0[aout]"
                    .to_string(),
                "[aout]".to_string(),
            ))
        );
    }

    #[test]
    fn does_not_build_four_channel_join_filter_without_four_inputs() {
        assert_eq!(
            build_joined_four_channel_output(&[1, 2, 3])
                .map(|output| (output.filter, output.label)),
            None
        );
    }
}
