use tokio::process::Command;

use crate::ffprobe;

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
}

/// Transcode a video into HLS format.
/// Return the generated VOD playlist and its segment files.
/// # Arguments
/// * `temp_dir` - The temporary directory to store the transcoded files.
/// * `input` - The input video file.
/// * `offset` - The offset in seconds to treat the input video as starting from.
/// # Returns
/// The playlist path and segment paths and durations in the temporary directory.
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

    let output = command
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
        // inherit stdout and stderr from the parent process, so that
        // FFmpeg output is displayed in the console
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .output()
        .await?;

    if !output.status.success() {
        return Err(format!(
            "HLS transcode failed with status {}",
            output.status
        )
        .into());
    }

    // read the HLS playlist to get the list of transcoded files and their durations
    let playlist = tokio::fs::read_to_string(&hls_playlist_path).await?;
    let segments = parse_hls_playlist(temp_dir, &playlist)?;

    Ok(HLSOutput {
        playlist_path: hls_playlist_path,
        segments,
    })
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
    use super::{build_joined_four_channel_output, parse_hls_playlist};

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
