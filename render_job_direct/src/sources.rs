use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, ensure};
use tokio_postgres::Client;
use types::CutList;

use crate::{Config, RenderJob};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Input {
    pub key: String,
    pub bucket: String,
    pub etag: Option<String>,
}

#[derive(Debug, Default)]
struct Recording {
    key: String,
    bucket: Option<String>,
    region: Option<String>,
    upload_id: Option<String>,
    upload_tenant: Option<String>,
    upload_status: Option<String>,
    upload_key: Option<String>,
    upload_bucket: Option<String>,
    upload_region: Option<String>,
    upload_etag: Option<String>,
}

pub(crate) async fn load(
    database: &Client,
    config: &Config,
    job: &RenderJob,
    cut_list: &CutList,
) -> Result<Vec<Input>> {
    let keys: BTreeSet<_> = cut_list
        .input_media
        .iter()
        .map(|media| media.s3_location.clone())
        .collect();
    let key_list: Vec<_> = keys.iter().map(String::as_str).collect();
    let rows = database.query(
        r"
        SELECT DISTINCT rec.id, rec.s3_key, rec.source_bucket, rec.source_region,
             u.id AS upload_id, u.tenant_id, u.status::text, u.object_key,
             u.bucket_name, u.bucket_region, u.object_etag
        FROM episodes AS e
        JOIN projects AS p ON p.id = e.project_id AND p.tenant_id = e.tenant_id
        JOIN episode_clips AS ec ON ec.episode_id = e.id
        JOIN project_clips AS pc ON pc.id = ec.project_clip_id AND pc.project_id = e.project_id
        JOIN clips AS c ON c.id = pc.clip_id AND c.tenant_id = e.tenant_id
        JOIN stream_segments AS rec ON rec.id = c.recording_id AND rec.stream_id = c.stream_id
        JOIN streams AS s ON s.id = rec.stream_id AND s.tenant_id = e.tenant_id
        LEFT JOIN native_ingestions AS ni ON ni.recording_id = rec.id
        LEFT JOIN upload_sessions AS u ON u.id = ni.upload_id
        WHERE e.id = $1 AND e.tenant_id = $2 AND rec.s3_key = ANY($3)
        ",
        &[&job.episode_id, &job.tenant_id, &key_list],
    ).await.context("resolve render inputs from the approved episode's recordings")?;
    plan(
        &keys,
        &job.tenant_id,
        &config.input_bucket,
        &config.upload_bucket,
        &config.upload_region,
        rows.iter().map(|row| Recording {
            key: row.get("s3_key"),
            bucket: row.get("source_bucket"),
            region: row.get("source_region"),
            upload_id: row.get("upload_id"),
            upload_tenant: row.get("tenant_id"),
            upload_status: row.get("status"),
            upload_key: row.get("object_key"),
            upload_bucket: row.get("bucket_name"),
            upload_region: row.get("bucket_region"),
            upload_etag: row.get("object_etag"),
        }),
    )
}

fn plan(
    keys: &BTreeSet<String>,
    tenant: &str,
    archive_bucket: &str,
    upload_bucket: &str,
    upload_region: &str,
    recordings: impl IntoIterator<Item = Recording>,
) -> Result<Vec<Input>> {
    let mut by_key = BTreeMap::<String, Input>::new();
    for recording in recordings {
        let is_archive = recording.bucket.is_none()
            && recording.region.is_none()
            && recording.upload_id.is_none();
        let input = if is_archive {
            Input {
                key: recording.key,
                bucket: archive_bucket.to_owned(),
                etag: None,
            }
        } else {
            landing_input(recording, tenant, upload_bucket, upload_region)?
        };
        if let Some(previous) = by_key.get(&input.key) {
            ensure!(
                input.etag.is_none() && previous.etag.is_none(),
                "an original upload key matches more than one recording",
            );
        }
        by_key.insert(input.key.clone(), input);
    }
    ensure!(
        keys.iter().eq(by_key.keys()),
        "an approved recording's original source was not found",
    );
    ensure!(
        by_key.values().any(|input| input.etag.is_some()),
        "no original uploads were matched to this render",
    );
    Ok(by_key.into_values().collect())
}

fn landing_input(
    recording: Recording,
    tenant: &str,
    bucket: &str,
    region: &str,
) -> Result<Input> {
    let provenance_error =
        || anyhow!("an original upload could not be matched to its recording");
    let upload_id = recording
        .upload_id
        .as_deref()
        .ok_or_else(provenance_error)?;
    let expected = format!("uploads/{tenant}/{upload_id}/source.");
    let key_suffix = recording.key.strip_prefix(&expected);
    let etag = recording
        .upload_etag
        .filter(|value| valid_etag(value))
        .ok_or_else(provenance_error)?;
    if recording.bucket.as_deref() != Some(bucket)
        || recording.region.as_deref() != Some(region)
        || recording.upload_bucket.as_deref() != Some(bucket)
        || recording.upload_region.as_deref() != Some(region)
        || recording.upload_tenant.as_deref() != Some(tenant)
        || recording.upload_status.as_deref() != Some("completed")
        || recording.upload_key.as_deref() != Some(&recording.key)
        || !matches!(key_suffix, Some("mp4" | "mkv"))
    {
        return Err(provenance_error());
    }
    Ok(Input {
        key: recording.key,
        bucket: bucket.to_owned(),
        etag: Some(etag),
    })
}

fn valid_etag(value: &str) -> bool {
    let Some(inner) =
        value.strip_prefix('"').and_then(|v| v.strip_suffix('"'))
    else {
        return false;
    };
    let (digest, parts) = inner
        .split_once('-')
        .map_or((inner, None), |(d, n)| (d, Some(n)));
    digest.len() == 32
        && digest.bytes().all(|b| b.is_ascii_hexdigit())
        && parts.is_none_or(|n| {
            !n.is_empty()
                && !n.starts_with('0')
                && n.bytes().all(|b| b.is_ascii_digit())
        })
}

pub(crate) fn download_error(
    original_upload: bool,
    status: Option<u16>,
    error: impl std::error::Error + Send + Sync + 'static,
) -> anyhow::Error {
    match (original_upload, status) {
        (true, Some(404)) => anyhow!(
            "an original upload expired or is no longer available; re-upload it to render again"
        ),
        (true, Some(412)) => anyhow!(
            "an original source no longer matches the uploaded recording; re-upload it to render again"
        ),
        _ => anyhow::Error::new(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NATIVE_KEY: &str = "uploads/tenant-a/upload-b/source.mp4";
    const ARCHIVE_KEY: &str = "recordings/stream/clip.mkv";
    const ETAG: &str = r#""28ea38d6a2ecadf56653d5b71dfaea9a-3""#;

    fn direct() -> Recording {
        Recording {
            key: NATIVE_KEY.into(),
            bucket: Some("landing".into()),
            region: Some("us-west-2".into()),
            upload_id: Some("upload-b".into()),
            upload_tenant: Some("tenant-a".into()),
            upload_status: Some("completed".into()),
            upload_key: Some(NATIVE_KEY.into()),
            upload_bucket: Some("landing".into()),
            upload_region: Some("us-west-2".into()),
            upload_etag: Some(ETAG.into()),
        }
    }

    fn resolve(
        keys: &[&str],
        recordings: Vec<Recording>,
    ) -> Result<Vec<Input>> {
        plan(
            &keys.iter().map(|key| (*key).to_owned()).collect(),
            "tenant-a",
            "gt-archive",
            "landing",
            "us-west-2",
            recordings,
        )
    }

    #[test]
    fn mixed_episode_resolves_exact_keys_and_conditional_source_only_for_uploads()
     {
        let inputs = resolve(
            &[NATIVE_KEY, ARCHIVE_KEY],
            vec![
                direct(),
                Recording {
                    key: ARCHIVE_KEY.into(),
                    ..Recording::default()
                },
            ],
        )
        .unwrap();
        assert_eq!(
            inputs,
            [
                Input {
                    key: ARCHIVE_KEY.into(),
                    bucket: "gt-archive".into(),
                    etag: None
                },
                Input {
                    key: NATIVE_KEY.into(),
                    bucket: "landing".into(),
                    etag: Some(ETAG.into())
                },
            ]
        );
    }

    #[test]
    fn fails_closed_on_foreign_or_incomplete_upload_provenance() {
        for record in [
            Recording {
                upload_tenant: Some("tenant-other".into()),
                ..direct()
            },
            Recording {
                upload_bucket: Some("other-bucket".into()),
                ..direct()
            },
            Recording {
                upload_region: Some("us-east-1".into()),
                ..direct()
            },
            Recording {
                upload_key: Some(ARCHIVE_KEY.into()),
                ..direct()
            },
            Recording {
                upload_status: Some("finalizing".into()),
                ..direct()
            },
            Recording {
                upload_etag: Some("*".into()),
                ..direct()
            },
            Recording {
                upload_etag: None,
                ..direct()
            },
            Recording {
                upload_id: None,
                ..direct()
            },
        ] {
            assert!(resolve(&[NATIVE_KEY], vec![record]).is_err());
        }
    }

    #[test]
    fn refuses_missing_or_ambiguous_keys() {
        assert!(resolve(&[NATIVE_KEY, ARCHIVE_KEY], vec![direct()]).is_err());
        assert!(
            resolve(
                &[NATIVE_KEY],
                vec![
                    direct(),
                    Recording {
                        key: NATIVE_KEY.into(),
                        ..Recording::default()
                    }
                ]
            )
            .is_err()
        );
    }

    #[test]
    fn missing_after_admission_is_actionable_for_uploads_not_archive() {
        let mapped = |native, status| {
            download_error(
                native,
                Some(status),
                std::io::Error::other("request error"),
            )
        };
        assert!(mapped(true, 404).to_string().contains("expired"));
        assert!(mapped(true, 412).to_string().contains("no longer matches"));
        assert_eq!(mapped(false, 404).to_string(), "request error");
        assert_eq!(mapped(true, 403).to_string(), "request error");
    }
}
