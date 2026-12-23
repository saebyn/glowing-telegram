use anyhow::{Context, Result, bail, ensure};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use std::fmt::Write;

const ENCODE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Both arguments are raw S3 keys. Encode each directory exactly once.
pub fn relative_prefix(destination: &str, recording: &str) -> Result<String> {
    fn directories(key: &str) -> Result<Vec<&str>> {
        let mut parts: Vec<_> = key.split('/').collect();
        ensure!(
            key.ends_with(".m3u8")
                && parts.iter().all(|p| !matches!(*p, "" | "." | "..")),
            "invalid playlist key"
        );
        parts.pop();
        Ok(parts)
    }
    let from = directories(destination)?;
    let to = directories(recording)?;
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut prefix = "../".repeat(from.len() - shared);
    for folder in &to[shared..] {
        write!(prefix, "{}/", utf8_percent_encode(folder, ENCODE))?;
    }
    Ok(prefix)
}

#[derive(Default)]
pub struct Playlist {
    body: String,
    target: u32,
}

impl Playlist {
    /// Accept the video ingestor's complete, unencrypted MPEG-TS VOD format.
    /// Reject unsupported directives instead of silently dropping their semantics.
    pub fn append(&mut self, prefix: &str, manifest: &str) -> Result<()> {
        let mut lines = manifest.lines();
        ensure!(
            lines.next() == Some("#EXTM3U")
                && lines.next_back() == Some("#EXT-X-ENDLIST"),
            "incomplete media playlist"
        );
        if !self.body.is_empty() {
            self.body.push_str("#EXT-X-DISCONTINUITY\n");
        }
        let mut segments = 0;
        let mut pending = false;
        let mut target = None;
        for line in lines {
            if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
                ensure!(target.is_none(), "duplicate target duration");
                let seconds = value.parse::<u32>()?;
                target = Some(seconds);
                self.target = self.target.max(seconds);
            } else if let Some(value) = line.strip_prefix("#EXTINF:") {
                ensure!(!pending, "segment missing URI");
                let (duration, _) =
                    value.split_once(',').context("invalid EXTINF")?;
                let seconds = duration.parse::<f64>()?;
                ensure!(
                    seconds.is_finite()
                        && seconds > 0.0
                        && seconds <= f64::from(u32::MAX),
                    "invalid segment duration"
                );
                // Preserve the original precision while sizing the shared target.
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss
                )]
                let ceiling = seconds.ceil() as u32;
                self.target = self.target.max(ceiling);
                writeln!(self.body, "{line}")?;
                pending = true;
            } else if line.starts_with("#EXT-X-VERSION:")
                || line.starts_with("#EXT-X-MEDIA-SEQUENCE:")
                || line == "#EXT-X-PLAYLIST-TYPE:VOD"
                || line.is_empty()
            {
                continue;
            } else if line.starts_with('#') {
                bail!("unsupported recording playlist directive");
            } else {
                ensure!(
                    pending
                        && line.ends_with(".ts")
                        && line.bytes().all(|c| c.is_ascii_alphanumeric()
                            || b"._-".contains(&c)),
                    "expected a local transport stream filename"
                );
                writeln!(self.body, "{prefix}{line}")?;
                pending = false;
                segments += 1;
            }
        }
        ensure!(
            segments > 0 && !pending && target.is_some(),
            "invalid recording playlist"
        );
        Ok(())
    }

    pub fn finish(self) -> String {
        format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n{}#EXT-X-ENDLIST\n",
            self.target, self.body
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4.000000,\n000.ts\n#EXTINF:0.250000,\n001.ts\n#EXT-X-ENDLIST\n";

    #[test]
    fn assembles_vod_with_one_boundary_and_relative_references() {
        let mut output = Playlist::default();
        let prefix =
            relative_prefix("s/index.m3u8", "s/r 1/#a%/index.m3u8").unwrap();
        output.append(&prefix, FIRST).unwrap();
        assert!(!output.body.contains("DISCONTINUITY"));
        let prefix =
            relative_prefix("s/index.m3u8", "other/index.m3u8").unwrap();
        output.append(&prefix, "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\n000.ts\n#EXT-X-ENDLIST\n").unwrap();
        assert_eq!(
            output.finish(),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4.000000,\nr%201/%23a%25/000.ts\n#EXTINF:0.250000,\nr%201/%23a%25/001.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:6.0,\n../other/000.ts\n#EXT-X-ENDLIST\n"
        );
    }

    #[test]
    fn invalid_inputs_cannot_silently_drop_segments() {
        for bad in ["", "foo", "/index.m3u8", "r/../x.m3u8"] {
            assert!(relative_prefix("stream.m3u8", bad).is_err());
        }
        for bad in ["../000.ts", "https://bad/000.ts", "#EXT-X-ENDLIST", ""] {
            assert!(
                Playlist::default()
                    .append("", &FIRST.replace("000.ts", bad))
                    .is_err()
            );
        }
        for bad in [
            FIRST.replace("4.000000", "NaN"),
            FIRST.replace("#EXT-X-ENDLIST", ""),
            FIRST.replace("000.ts", "#EXT-X-KEY:METHOD=AES-128\n000.ts"),
        ] {
            assert!(Playlist::default().append("", &bad).is_err());
        }
    }
}
