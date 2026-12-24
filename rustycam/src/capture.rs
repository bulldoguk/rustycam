use anyhow::{bail, Context, Result};
use chrono::{DateTime, Local, Utc};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};
use tokio::process::{Child, Command};
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::{CameraConfig, StorageConfig};
use crate::storage;

pub async fn start_ring_buffer(cam: &CameraConfig, cfg: &StorageConfig) -> Result<Child> {
    let buf_dir = PathBuf::from(&cfg.ring_buffer_dir).join(&cam.id);
    tokio::fs::create_dir_all(&buf_dir).await?;

    let pattern = buf_dir.join("seg%03d.ts");

    let child = Command::new("ffmpeg")
        .args([
            "-loglevel",
            "warning",
            "-rtsp_transport",
            "tcp",
            "-i",
            &cam.rtsp_url(),
            "-c",
            "copy",
            "-f",
            "segment",
            "-segment_time",
            &cfg.ring_segment_seconds.to_string(),
            "-segment_wrap",
            &cfg.ring_segments_kept.to_string(),
            "-reset_timestamps",
            "1",
            pattern.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Without this, a crashed camera task leaves its ffmpeg running and
        // writing over the segments of the one that replaces it.
        .kill_on_drop(true)
        .spawn()
        .context("Failed to spawn ffmpeg — is ffmpeg installed?")?;

    info!(
        "Ring buffer started for camera {} ({})",
        cam.id,
        cam.rtsp_url()
    );
    Ok(child)
}

pub async fn capture_event(
    cam: &CameraConfig,
    cfg: &StorageConfig,
    db: &SqlitePool,
    timestamp: DateTime<Utc>,
    topics: &[String],
) -> Result<()> {
    // Checked per event, not just at startup: the mount can disappear while we
    // are running (that is exactly how it has failed in practice), so a
    // start-up-only check would not catch it.
    if !storage::storage_available(cfg) {
        return Ok(());
    }

    let event_id = Uuid::new_v4().to_string();

    let detection_type = topics
        .iter()
        .map(|t| normalize_event_label(t.rsplit('/').next().unwrap_or(t.as_str())))
        .next()
        .unwrap_or("motion");

    // Snapshot: grab a frame directly from the RTSP stream at trigger time.
    // Faster than the camera's HTTP snapshot API and captures the exact moment.
    let snapshot = storage::snapshot_path(&cfg.base_path, &cam.id, detection_type, &timestamp);
    tokio::fs::create_dir_all(snapshot.parent().unwrap()).await?;
    frame_from_rtsp(cam, &snapshot).await?;
    tag_file(cam, &snapshot, topics, timestamp).await;
    info!("Snapshot saved: {}", snapshot.display());

    // Wait for post-event footage to accumulate in the ring buffer
    tokio::time::sleep(tokio::time::Duration::from_secs(cfg.post_event_seconds)).await;

    // Extract clip from ring buffer segments
    let clip = storage::clip_path(&cfg.base_path, &cam.id, detection_type, &timestamp);
    tokio::fs::create_dir_all(clip.parent().unwrap()).await?;
    match extract_clip(cam, cfg, &clip, &event_id, timestamp).await {
        Ok(()) => {}
        Err(e) => {
            // Clean up any partial output file ffmpeg may have created before failing
            let _ = tokio::fs::remove_file(&clip).await;
            return Err(e);
        }
    }
    // Guard against ffmpeg exiting 0 but producing an empty/header-only container
    // (can happen with -fflags +discardcorrupt when all ring buffer packets are bad)
    let clip_size = tokio::fs::metadata(&clip)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if clip_size < 1024 {
        let _ = tokio::fs::remove_file(&clip).await;
        bail!(
            "ffmpeg produced a near-empty clip ({} bytes) for camera {} — discarding",
            clip_size,
            cam.id
        );
    }
    // Clips use XMP sidecar only — writing EXIF directly into an MP4 with
    // -overwrite_original can delete or truncate the file if exiftool fails
    write_xmp_sidecar(cam, &clip, topics, timestamp).await;
    info!("Clip saved: {} ({} bytes)", clip.display(), clip_size);

    storage::insert_event(db, &event_id, cam, &timestamp, &snapshot, &clip).await?;

    Ok(())
}

fn normalize_event_label(raw: &str) -> &str {
    match raw {
        "PeopleDetect" => "person",
        "DogCatDetect" => "animal",
        "VehicleDetect" => "vehicle",
        other => other,
    }
}

async fn write_xmp_sidecar(
    cam: &CameraConfig,
    path: &Path,
    topics: &[String],
    timestamp: DateTime<Utc>,
) {
    let labels: Vec<&str> = topics
        .iter()
        .map(|t| normalize_event_label(t.rsplit('/').next().unwrap_or(t.as_str())))
        .collect();

    let local = timestamp.with_timezone(&Local);
    // ISO 8601 with offset, e.g. "2026-05-27T22:19:11-05:00"
    let xmp_dt = local.format("%Y-%m-%dT%H:%M:%S%:z").to_string();

    let sidecar = PathBuf::from(format!("{}.xmp", path.to_string_lossy()));

    let description = format!("{} — {}", cam.name, labels.join(", "));

    // First tag sets the value, subsequent tags append with +=
    let mut args: Vec<String> = vec![
        format!("-XMP-exif:DateTimeOriginal={}", xmp_dt),
        "-XMP-tiff:Make=Reolink".to_string(),
        format!("-XMP-tiff:Model={}", cam.id),
        format!("-XMP-dc:Description={}", description),
        format!("-XMP-digiKam:TagsList=camera/{}", cam.id),
    ];
    for label in &labels {
        args.push(format!("-XMP-digiKam:TagsList+=event/{}", label));
    }
    if let Some(zone) = &cam.zone {
        args.push(format!("-XMP-digiKam:TagsList+=zone/{}", zone));
    }
    args.push("-XMP-digiKam:TagsList+=site/home".into());
    args.push("-XMP-digiKam:TagsList+=source/reolink".into());
    args.push("-o".into());
    args.push(sidecar.to_string_lossy().into_owned());
    args.push(path.to_string_lossy().into_owned());

    let result = Command::new("exiftool")
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;

    match result {
        Ok(s) if s.success() => {}
        Ok(_) => warn!(
            "exiftool sidecar write returned non-zero for {}",
            path.display()
        ),
        Err(e) => warn!("exiftool not available, skipping XMP sidecar: {e}"),
    }
}

async fn tag_file(cam: &CameraConfig, path: &Path, topics: &[String], timestamp: DateTime<Utc>) {
    // Extract the last path segment of each ONVIF topic as a human-readable label
    // e.g. "tns1:RuleEngine/MyRuleDetector/PeopleDetect" → "PeopleDetect"
    let labels: Vec<&str> = topics
        .iter()
        .map(|t| normalize_event_label(t.rsplit('/').next().unwrap_or(t.as_str())))
        .collect();

    let description = format!("{} — {}", cam.name, labels.join(", "));

    let local = timestamp.with_timezone(&Local);
    // EXIF DateTimeOriginal uses "YYYY:MM:DD HH:MM:SS" format; offset is separate
    let exif_dt = local.format("%Y:%m:%d %H:%M:%S").to_string();
    let exif_offset = local.format("%:z").to_string();

    let mut args: Vec<String> = vec![
        "-Make=Reolink".to_string(),
        format!("-Model={}", cam.id),
        format!("-ImageDescription={}", description),
        format!("-Comment={}", description),
        format!("-DateTimeOriginal={}", exif_dt),
        format!("-OffsetTimeOriginal={}", exif_offset),
        "-overwrite_original".into(),
    ];
    for label in &labels {
        args.push(format!("-Keywords+=event/{}", label));
        args.push(format!("-Subject+=event/{}", label));
    }
    args.push(format!("-Keywords+=camera/{}", cam.id));
    args.push(format!("-Subject+=camera/{}", cam.id));
    if let Some(zone) = &cam.zone {
        args.push(format!("-Keywords+=zone/{}", zone));
        args.push(format!("-Subject+=zone/{}", zone));
    }
    args.push("-Keywords+=site/home".into());
    args.push("-Subject+=site/home".into());
    args.push("-Keywords+=source/reolink".into());
    args.push("-Subject+=source/reolink".into());
    args.push(path.to_string_lossy().into_owned());

    let result = Command::new("exiftool")
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;

    match result {
        Ok(s) if s.success() => {}
        Ok(_) => warn!("exiftool returned non-zero for {}", path.display()),
        Err(e) => warn!("exiftool not available, skipping metadata tagging: {e}"),
    }
}

async fn frame_from_rtsp(cam: &CameraConfig, dest: &Path) -> Result<()> {
    // Pull one frame directly from the live RTSP stream at the moment of trigger.
    // -strict unofficial: allows MJPEG output from limited-range H.264 YUV.
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-rtsp_transport",
            "tcp",
            "-i",
            &cam.rtsp_url(),
            "-frames:v",
            "1",
            "-update",
            "1",
            "-strict",
            "unofficial",
            "-q:v",
            "2",
            dest.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await?;

    if !status.success() {
        bail!("ffmpeg RTSP snapshot failed for camera {}", cam.id);
    }

    Ok(())
}

/// Ring buffer segments that hold video, oldest first.
///
/// The ring wraps numerically, so modified time is the only reliable order.
/// Zero-size files are skipped: ffmpeg briefly truncates a file at the start of
/// each new segment, when it exists but is unreadable.
fn list_segments(buf_dir: &Path) -> Vec<(SystemTime, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(buf_dir) else {
        return Vec::new();
    };
    let mut segments: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let meta = entry.metadata().ok()?;
            if path.extension()? != "ts" || meta.len() == 0 {
                return None;
            }
            Some((meta.modified().ok()?, path))
        })
        .collect();
    segments.sort();
    segments
}

/// When the camera's ring buffer last received video, if it ever did.
pub fn newest_segment_time(cfg: &StorageConfig, camera_id: &str) -> Option<SystemTime> {
    list_segments(&Path::new(&cfg.ring_buffer_dir).join(camera_id))
        .last()
        .map(|(modified, _)| *modified)
}

/// True when a running ffmpeg has stopped delivering video. `started` gives a
/// new process the same grace period before its first segment appears.
pub fn feed_stalled(
    newest: Option<SystemTime>,
    started: SystemTime,
    now: SystemTime,
    limit: Duration,
) -> bool {
    let last_sign_of_life = newest.map_or(started, |n| n.max(started));
    now.duration_since(last_sign_of_life)
        .is_ok_and(|quiet| quiet > limit)
}

/// The segments that make up one event's clip.
///
/// Fails when no video arrived after the event. A frozen feed leaves its old
/// segments on disk, and using them saves the same stale clip for every event.
fn segments_for_event(
    segments: Vec<(SystemTime, PathBuf)>,
    cfg: &StorageConfig,
    event: SystemTime,
) -> Result<Vec<PathBuf>> {
    match segments.last() {
        None => bail!("the ring buffer is empty"),
        Some((newest, _)) if *newest < event => bail!(
            "the camera feed is frozen: its newest video is {}s older than the event",
            event.duration_since(*newest).unwrap_or_default().as_secs()
        ),
        Some(_) => {}
    }

    // A segment's modified time is when it ended, so anything that ended before
    // the pre-event window has no footage of interest.
    let window_start = event - Duration::from_secs(cfg.pre_event_seconds);
    let mut segments: Vec<PathBuf> = segments
        .into_iter()
        .filter(|(modified, _)| *modified >= window_start)
        .map(|(_, path)| path)
        .collect();

    // We are called after post_event_seconds, so the newest segments cover the
    // window. More than that just adds irrelevant history.
    let window_secs = cfg.pre_event_seconds + cfg.post_event_seconds;
    let max_segs = (window_secs / cfg.ring_segment_seconds as u64 + 2) as usize;
    if segments.len() > max_segs {
        segments.drain(0..segments.len() - max_segs);
    }
    Ok(segments)
}

async fn extract_clip(
    cam: &CameraConfig,
    cfg: &StorageConfig,
    output: &Path,
    event_id: &str,
    timestamp: DateTime<Utc>,
) -> Result<()> {
    let buf_dir = PathBuf::from(&cfg.ring_buffer_dir).join(&cam.id);

    let segments = segments_for_event(list_segments(&buf_dir), cfg, timestamp.into())
        .with_context(|| format!("No clip for camera {}", cam.id))?;

    // Write ffmpeg concat manifest — use event_id to avoid concurrent captures
    // overwriting each other's manifest (captures are spawned as background tasks)
    let concat_path = buf_dir.join(format!("concat_{}.txt", event_id));
    let manifest: String = segments
        .iter()
        .map(|p| format!("file '{}'\n", p.display()))
        .collect();
    tokio::fs::write(&concat_path, &manifest).await?;

    let status = Command::new("ffmpeg")
        .args([
            "-loglevel",
            "warning",
            "-fflags",
            "+discardcorrupt+igndts",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            concat_path.to_str().unwrap(),
            "-c",
            "copy",
            "-fflags",
            "+igndts",
            output.to_str().unwrap(),
        ])
        .status()
        .await?;

    let _ = tokio::fs::remove_file(&concat_path).await;

    if !status.success() {
        bail!("ffmpeg clip extraction failed for camera {}", cam.id);
    }

    Ok(())
}

#[cfg(test)]
pub mod test_support {
    use super::*;

    pub fn ring_cfg(name: &str) -> StorageConfig {
        let base =
            std::env::temp_dir().join(format!("rustycam_ring_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        StorageConfig {
            base_path: base.display().to_string(),
            ring_buffer_dir: base.join("ring").display().to_string(),
            ring_segment_seconds: 5,
            ring_segments_kept: 12,
            pre_event_seconds: 15,
            post_event_seconds: 15,
            idle_debounce_seconds: 30,
            max_session_seconds: 60,
            feed_stall_seconds: 30,
            require_mount: false,
        }
    }

    /// Writes a segment last modified `age_secs` ago.
    pub fn write_segment(cfg: &StorageConfig, camera_id: &str, name: &str, age_secs: u64) {
        let dir = Path::new(&cfg.ring_buffer_dir).join(camera_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), b"video").unwrap();
        std::fs::File::options()
            .write(true)
            .open(dir.join(name))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(age_secs))
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_known_labels() {
        assert_eq!(normalize_event_label("PeopleDetect"), "person");
        assert_eq!(normalize_event_label("DogCatDetect"), "animal");
        assert_eq!(normalize_event_label("VehicleDetect"), "vehicle");
    }

    #[test]
    fn passes_through_unknown_labels() {
        assert_eq!(normalize_event_label("FieldDetector"), "FieldDetector");
    }

    use test_support::{ring_cfg, write_segment};

    fn ago(secs: u64) -> SystemTime {
        SystemTime::now() - Duration::from_secs(secs)
    }

    fn clip_names(cfg: &StorageConfig, event: SystemTime) -> Result<Vec<String>> {
        let segments = list_segments(&Path::new(&cfg.ring_buffer_dir).join("cam"));
        Ok(segments_for_event(segments, cfg, event)?
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect())
    }

    #[test]
    fn frozen_feed_gives_an_error_not_an_old_clip() {
        // Found 2026-12-24: ffmpeg hung without exiting, and every event was
        // saved as the same old clip.
        let cfg = ring_cfg("frozen");
        for i in 0..12 {
            write_segment(&cfg, "cam", &format!("seg{i:03}.ts"), 600 + i * 5);
        }
        let err = clip_names(&cfg, ago(15)).unwrap_err().to_string();
        assert!(err.contains("frozen"), "{err}");
        let _ = std::fs::remove_dir_all(&cfg.base_path);
    }

    #[test]
    fn clip_uses_the_event_window_in_time_order() {
        let cfg = ring_cfg("window");
        // The ring has wrapped: the lowest number is not the oldest.
        write_segment(&cfg, "cam", "seg000.ts", 1);
        write_segment(&cfg, "cam", "seg001.ts", 6);
        write_segment(&cfg, "cam", "seg002.ts", 28);
        write_segment(&cfg, "cam", "seg003.ts", 900);
        assert_eq!(
            clip_names(&cfg, ago(15)).unwrap(),
            ["seg002.ts", "seg001.ts", "seg000.ts"]
        );
        let _ = std::fs::remove_dir_all(&cfg.base_path);
    }

    #[test]
    fn empty_ring_buffer_is_an_error() {
        assert!(clip_names(&ring_cfg("empty"), ago(15)).is_err());
    }

    #[test]
    fn feed_stalls_only_after_the_limit_without_new_video() {
        let now = SystemTime::now();
        let limit = Duration::from_secs(30);
        assert!(feed_stalled(Some(ago(31)), ago(3600), now, limit));
        assert!(!feed_stalled(Some(ago(6)), ago(3600), now, limit));
        // Just restarted: old segments must not trigger another restart.
        assert!(!feed_stalled(Some(ago(600)), ago(5), now, limit));
        // Started but never delivered anything.
        assert!(feed_stalled(None, ago(31), now, limit));
    }
}
