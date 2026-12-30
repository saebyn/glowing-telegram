use std::{path::Path, process::Stdio};
use tokio::process::Command;

use crate::ffprobe::{ASSET_INPUT_OPTIONS, FFProbeOutput};

type Result<T> =
    std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Encode the first video and optional first audio stream of a local asset
/// as a seekable WebM preview. Leave compositing and color keying to the host.
///
/// # Errors
/// Returns an error if the probe contains no video or FFmpeg fails. The
/// destination must be a new file. Only publish it after verifying its frame
/// count against the source.
pub async fn generate_asset_preview(
    input: &Path,
    output: &Path,
    source: &FFProbeOutput,
) -> Result<()> {
    let video = source
        .streams
        .iter()
        .find(|stream| stream.codec_type == "video")
        .ok_or("asset has no video stream")?;
    if video
        .disposition
        .as_ref()
        .is_some_and(|d| d.attached_pic != 0)
    {
        return Err("first video stream contains cover art".into());
    }
    let status = preview_command(input, output, video.codec_name.as_deref())
        .status()
        .await?;
    if !status.success() {
        return Err(format!("WebM preview failed with status {status}").into());
    }
    Ok(())
}

fn preview_command(
    input: &Path,
    output: &Path,
    codec: Option<&str>,
) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-nostdin", "-n", "-v", "error", "-xerror"])
        .args(ASSET_INPUT_OPTIONS);

    // FFmpeg's native VP8/VP9 decoders discard the WebM alpha plane. Select
    // libvpx by codec because even transparent WebM can probe as yuv420p.
    match codec {
        Some("vp8") => command.args(["-c:v:0", "libvpx"]),
        Some("vp9") => command.args(["-c:v:0", "libvpx-vp9"]),
        _ => &mut command,
    };

    command
        .arg("-i")
        .arg(input)
        .args(["-map", "0:v:0", "-map", "0:a:0?"])
        .args(["-map_metadata", "-1", "-map_chapters", "-1"])
        // Preserve alpha when present. VP9 supports odd dimensions, so a
        // small asset can keep its original size without padding or cropping.
        .args(["-vf", "scale=-1:'min(480,ih)',format=yuva420p|yuv420p"])
        // Use WebM's millisecond clock without duplicating or dropping frames.
        .args(["-fps_mode:v", "passthrough", "-enc_time_base:v", "1:1000"])
        .args(["-c:v", "libvpx-vp9", "-crf", "30", "-b:v", "0"])
        .args(["-row-mt", "1", "-cpu-used", "4", "-g", "30"])
        .args(["-c:a", "libopus", "-ac", "2", "-b:a", "128k"])
        .args(["-f", "webm"])
        .arg(output)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(codec: &str) -> Vec<String> {
        preview_command(
            Path::new("/tmp/source"),
            Path::new("/tmp/preview.webm"),
            Some(codec),
        )
        .as_std()
        .get_args()
        .map(|arg| arg.to_str().unwrap().to_owned())
        .collect()
    }

    #[test]
    fn webm_alpha_decoders_are_input_options_only() {
        for (codec, decoder) in [("vp8", "libvpx"), ("vp9", "libvpx-vp9")] {
            let args = args(codec);
            assert!(args.windows(3).any(|w| w == ["-c:v:0", decoder, "-i"]));
        }
        assert!(!args("prores").iter().any(|arg| arg == "-c:v:0"));
    }

    #[test]
    fn encodes_one_video_and_optional_audio_without_retiming() {
        let args = args("h264");
        assert!(
            args.windows(4)
                .any(|w| w == ["-map", "0:v:0", "-map", "0:a:0?"])
        );
        assert!(args.windows(2).any(|w| w == ["-fps_mode:v", "passthrough"]));
        assert!(args.windows(2).any(|w| w == ["-c:v", "libvpx-vp9"]));
        assert!(args.windows(2).any(|w| w == ["-c:a", "libopus"]));
        assert!(args.iter().any(|arg| arg.contains("yuva420p|yuv420p")));
    }
}
