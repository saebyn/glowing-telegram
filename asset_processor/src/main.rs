//! Single-asset Batch worker. The host owns the queue, object keys and lifecycle.
use aws_sdk_s3::{Client, primitives::ByteStream};
use gt_ffmpeg::{
    asset_preview::generate_asset_preview,
    ffprobe::{FFProbeOutput, FFProbeStream, probe_asset},
};
use serde::Serialize;
use std::{env, path::Path};
use tokio::{fs::File, io::AsyncWriteExt};

type Result<T> =
    std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Job {
    input_bucket: String,
    output_bucket: String,
    input_key: String,
    preview_key: String,
    metadata_key: String,
}

impl Job {
    fn validate(&self) -> Result<()> {
        for key in [&self.input_key, &self.preview_key, &self.metadata_key] {
            if key.trim().is_empty() || key.starts_with("Ref::") {
                return Err("missing asset processing parameter".into());
            }
        }
        if self.preview_key == self.metadata_key
            || (self.input_bucket == self.output_bucket
                && (self.input_key == self.preview_key
                    || self.input_key == self.metadata_key))
        {
            return Err(
                "source, preview and metadata must be distinct objects".into(),
            );
        }
        Ok(())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AssetMetadata<'a> {
    schema_version: u8,
    input_key: &'a str,
    preview_key: &'a str,
    frame_count: u64,
    frame_rate: FrameRate,
    has_audio: bool,
    ffprobe_metadata: FFProbeOutput,
}

#[derive(Serialize, PartialEq, Debug)]
struct FrameRate {
    numerator: u32,
    denominator: u32,
}

fn parse_rate(rate: &str) -> Option<FrameRate> {
    let (n, d) = rate.split_once('/')?;
    let numerator = n.parse().ok()?;
    let denominator = d.parse().ok()?;
    (numerator > 0 && denominator > 0).then_some(FrameRate {
        numerator,
        denominator,
    })
}

fn has_alpha(video: &FFProbeStream) -> bool {
    // WebM carries an extra alpha plane even when ffprobe reports yuv420p.
    video.tags.as_ref().and_then(|t| t.alpha_mode.as_deref()) == Some("1")
        || video.pix_fmt.as_deref().is_some_and(|format| {
            [
                "yuva", "gbrap", "rgba", "bgra", "argb", "abgr", "ya8", "ya16",
            ]
            .iter()
            .any(|prefix| format.starts_with(prefix))
        })
}

fn metadata<'a>(
    job: &'a Job,
    mut source: FFProbeOutput,
    preview: &FFProbeOutput,
) -> Result<AssetMetadata<'a>> {
    let frame_count = source.video_frame_count()?;
    if preview.video_frame_count()? != frame_count {
        return Err("preview frame count differs from source".into());
    }
    let video = source
        .streams
        .iter()
        .find(|stream| stream.codec_type == "video")
        .ok_or("missing source video")?;
    if has_alpha(video)
        && !preview
            .streams
            .iter()
            .find(|stream| stream.codec_type == "video")
            .is_some_and(has_alpha)
    {
        return Err("preview lost source transparency".into());
    }
    let frame_rate = video
        .avg_frame_rate
        .as_deref()
        .and_then(parse_rate)
        .or_else(|| video.r_frame_rate.as_deref().and_then(parse_rate))
        .ok_or("missing or invalid source frame rate")?;
    let has_audio = source.streams.iter().any(|s| s.codec_type == "audio");
    if has_audio != preview.streams.iter().any(|s| s.codec_type == "audio") {
        return Err("preview audio presence differs from source".into());
    }
    // The local temporary path has no meaning to consumers.
    source.format.filename.clone_from(&job.input_key);
    Ok(AssetMetadata {
        schema_version: 1,
        input_key: &job.input_key,
        preview_key: &job.preview_key,
        frame_count,
        frame_rate,
        has_audio,
        ffprobe_metadata: source,
    })
}

async fn process<'a>(
    job: &'a Job,
    input: &Path,
    output: &Path,
) -> Result<AssetMetadata<'a>> {
    let source = probe_asset(input).await?;
    generate_asset_preview(input, output, &source).await?;
    let preview = probe_asset(output).await?;
    metadata(job, source, &preview)
}

#[tokio::main]
async fn main() -> Result<()> {
    let [input_key, preview_key, metadata_key]: [String; 3] = env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "expected inputKey, previewKey and metadataKey")?;
    let job = Job {
        input_bucket: env::var("INPUT_BUCKET")?,
        output_bucket: env::var("OUTPUT_BUCKET")?,
        input_key,
        preview_key,
        metadata_key,
    };
    job.validate()?;
    let config =
        aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
    let s3 = Client::new(&config);
    let work = tempfile::tempdir()?;
    let input = work.path().join("source");
    let output = work.path().join("preview.webm");
    let object = s3
        .get_object()
        .bucket(&job.input_bucket)
        .key(&job.input_key)
        .send()
        .await?;
    let mut file = File::create(&input).await?;
    let size =
        tokio::io::copy(&mut object.body.into_async_read(), &mut file).await?;
    file.flush().await?;
    drop(file);
    if object
        .content_length
        .is_some_and(|len| u64::try_from(len) != Ok(size))
    {
        return Err("incomplete asset download".into());
    }

    let result = process(&job, &input, &output).await?;
    let json = serde_json::to_vec(&result)?;
    s3.put_object()
        .bucket(&job.output_bucket)
        .key(&job.preview_key)
        .content_type("video/webm")
        .body(ByteStream::from_path(&output).await?)
        .send()
        .await?;
    // A new metadata object is only visible after the preview is available.
    s3.put_object()
        .bucket(&job.output_bucket)
        .key(&job.metadata_key)
        .content_type("application/json")
        .body(ByteStream::from(json))
        .send()
        .await?;
    println!(
        "Published preview and metadata ({} frames)",
        result.frame_count
    );
    Ok(())
}

#[cfg(test)]
mod tests;
