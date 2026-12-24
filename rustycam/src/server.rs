use axum::{routing::get, Json, Router};
use serde_json::{json, Value};
use std::time::SystemTime;
use tracing::info;

use crate::capture;
use crate::config::{ServerConfig, StorageConfig};
use crate::storage;

/// Reads the ring buffers directly instead of trusting the camera tasks, so a
/// stuck task cannot report itself healthy.
fn status(storage_cfg: &StorageConfig, camera_ids: &[String]) -> Value {
    let (storage_mounted, events_dropped) = storage::storage_status();
    let now = SystemTime::now();
    let mut feeds_ok = true;
    let mut cameras = serde_json::Map::new();
    for id in camera_ids {
        let age = capture::newest_segment_time(storage_cfg, id)
            .map(|t| now.duration_since(t).unwrap_or_default().as_secs());
        let ok = age.is_some_and(|a| a <= storage_cfg.feed_stall_seconds);
        feeds_ok &= ok;
        cameras.insert(
            id.clone(),
            json!({ "feed_ok": ok, "last_video_seconds_ago": age }),
        );
    }
    json!({
        "storage_mounted": storage_mounted,
        "events_dropped": events_dropped,
        "feeds_ok": feeds_ok,
        "cameras": cameras,
    })
}

pub async fn run(
    cfg: ServerConfig,
    storage_cfg: StorageConfig,
    camera_ids: Vec<String>,
) -> anyhow::Result<()> {
    // /health keeps returning a bare "ok" — anything already probing it stays working.
    // /status is the machine-readable one, so HA can alert on storage going away
    // or a camera feed freezing, instead of nobody noticing for days.
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route(
            "/status",
            get(move || async move { Json(status(&storage_cfg, &camera_ids)) }),
        );

    let addr = format!("{}:{}", cfg.bind, cfg.port);
    info!("Health endpoint on http://{addr}/health, status on http://{addr}/status");

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::test_support::{ring_cfg, write_segment};

    #[test]
    fn status_flags_only_the_frozen_and_missing_feeds() {
        let cfg = ring_cfg("status");
        write_segment(&cfg, "live", "seg000.ts", 2);
        write_segment(&cfg, "frozen", "seg000.ts", 600);
        let ids = ["live", "frozen", "never_started"].map(String::from);

        let s = status(&cfg, &ids);
        assert_eq!(s["feeds_ok"], false);
        assert_eq!(s["cameras"]["live"]["feed_ok"], true);
        assert_eq!(s["cameras"]["frozen"]["feed_ok"], false);
        assert_eq!(s["cameras"]["never_started"]["feed_ok"], false);
        assert_eq!(status(&cfg, &ids[..1])["feeds_ok"], true);

        let _ = std::fs::remove_dir_all(&cfg.base_path);
    }
}
