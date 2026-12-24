use anyhow::Result;
use chrono::Utc;
use sqlx::SqlitePool;
use std::time::{Duration, Instant, SystemTime};
use tracing::{info, warn};

use crate::capture;
use crate::config::{CameraConfig, StorageConfig};
use crate::onvif::{self, OnvifEvent};

const RENEW_INTERVAL_SECS: u64 = 1800; // 30 min
const PULL_TIMEOUT_SECS: u32 = 5; // long-poll window

// Only AI-classification events trigger captures. Raw MotionAlarm fires on
// bugs, leaves, etc. and is intentionally excluded here. VehicleDetection is
// also excluded — this property is on a main street, so passing traffic
// makes it too noisy to capture on.
const AI_TOPICS: &[&str] = &[
    "PeopleDetection",
    "DogCatDetection",
    "FaceDetection",
    "FieldDetector",
    "ObjectsInside",
    "MyRuleDetector",
];

/// Decide whether a batch of ONVIF events should trigger a capture.
///
/// An event triggers a capture when it's active, matches one of the
/// AI_TOPICS, and its final topic segment isn't in `excluded_topics` (the
/// per-camera override used to silence a noisy detection type on one camera
/// without affecting others that share the same AI_TOPICS entry).
fn is_triggered(events: &[OnvifEvent], excluded_topics: &[String]) -> bool {
    events.iter().any(|e| {
        e.is_active
            && AI_TOPICS.iter().any(|t| e.topic.contains(t))
            && !excluded_topics
                .iter()
                .any(|t| e.topic.ends_with(t.as_str()))
    })
}

pub async fn run(config: CameraConfig, storage_cfg: StorageConfig, db: SqlitePool) -> Result<()> {
    info!("[{}] Camera task starting ({})", config.id, config.ip);

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs((PULL_TIMEOUT_SECS + 5) as u64))
        .build()?;

    let mut ring = capture::start_ring_buffer(&config, &storage_cfg).await?;
    let mut ring_started = SystemTime::now();
    let mut subscription = onvif::subscribe(&http, &config).await?;

    // Wait for the ring buffer to accumulate pre_event_seconds of footage
    // before accepting triggers, so clips always have full pre-event context.
    let warmup_until = Instant::now() + Duration::from_secs(storage_cfg.pre_event_seconds);

    // Session tracking for capture debounce: a "session" is a run of triggers
    // close enough together to be the same visit. We capture once at session
    // start, then suppress further triggers until either the session goes
    // idle (no triggers for idle_debounce_seconds) or runs long enough that
    // a new visitor may have arrived (max_session_seconds), at which point
    // we capture again and start a new session.
    let mut session_start: Option<Instant> = None;
    let mut last_seen: Option<Instant> = None;
    let mut last_renew = Instant::now();

    loop {
        // Restart the ring buffer if ffmpeg died, or if it is still running but
        // no longer delivering video. Checked first, so a failing ONVIF
        // subscription cannot hold it up.
        let problem = match ring.try_wait() {
            Ok(Some(_)) => Some("process exited"),
            Ok(None) => capture::feed_stalled(
                capture::newest_segment_time(&storage_cfg, &config.id),
                ring_started,
                SystemTime::now(),
                Duration::from_secs(storage_cfg.feed_stall_seconds),
            )
            .then_some("feed is frozen (no new video)"),
            Err(e) => {
                warn!("[{}] Ring buffer status check error: {e}", config.id);
                None
            }
        };
        if let Some(problem) = problem {
            warn!("[{}] Ring buffer {problem}, restarting", config.id);
            // Kill and wait: two ffmpegs must never write the same segments.
            let _ = ring.kill().await;
            match capture::start_ring_buffer(&config, &storage_cfg).await {
                Ok(r) => {
                    ring = r;
                    ring_started = SystemTime::now();
                    // No new warm-up here: a photo with a short clip beats
                    // ignoring visitors each time a bad feed restarts.
                }
                Err(e) => {
                    warn!("[{}] Failed to restart ring buffer: {e}", config.id);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            }
        }

        // Renew ONVIF subscription before it expires
        if last_renew.elapsed() > Duration::from_secs(RENEW_INTERVAL_SECS) {
            if let Err(e) = onvif::renew(&http, &subscription, &config).await {
                warn!("[{}] Renew failed ({e}), re-subscribing", config.id);
                match onvif::subscribe(&http, &config).await {
                    Ok(s) => subscription = s,
                    Err(e) => {
                        warn!("[{}] Re-subscribe failed: {e}", config.id);
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        continue;
                    }
                }
            }
            last_renew = Instant::now();
        }

        // Long-poll: blocks here up to PULL_TIMEOUT_SECS, returns immediately on event
        let events =
            match onvif::pull_messages(&http, &subscription, &config, PULL_TIMEOUT_SECS).await {
                Ok(e) => e,
                Err(e) => {
                    warn!("[{}] pull_messages error: {e}, re-subscribing", config.id);
                    match onvif::subscribe(&http, &config).await {
                        Ok(s) => {
                            subscription = s;
                        }
                        Err(e) => warn!("[{}] Re-subscribe failed: {e}", config.id),
                    }
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    continue;
                }
            };

        if !is_triggered(&events, &config.excluded_topics) {
            continue;
        }

        // Don't capture until the ring buffer has enough pre-event footage
        if Instant::now() < warmup_until {
            info!(
                "[{}] Triggered but ring buffer still warming up, skipping",
                config.id
            );
            continue;
        }

        let active_topics: Vec<String> = events
            .iter()
            .filter(|e| e.is_active)
            .map(|e| e.topic.clone())
            .collect();
        info!("[{}] Triggered — topics: {:?}", config.id, active_topics);

        // Session-based debounce
        let now = Instant::now();
        let idle_gap = last_seen.map_or(Duration::from_secs(0), |t| now.duration_since(t));
        let session_age = session_start.map_or(Duration::from_secs(0), |t| now.duration_since(t));
        last_seen = Some(now);

        let in_session = session_start.is_some()
            && idle_gap < Duration::from_secs(storage_cfg.idle_debounce_seconds);

        if in_session && session_age < Duration::from_secs(storage_cfg.max_session_seconds) {
            info!("[{}] Debounced (same session)", config.id);
            continue;
        }

        // Either a fresh session (idle gap exceeded) or the current session
        // ran long enough that a new visitor may have shown up — capture and
        // start a new session clock.
        session_start = Some(now);

        let timestamp = Utc::now();
        let config = config.clone();
        let storage_cfg = storage_cfg.clone();
        let db = db.clone();

        tokio::spawn(async move {
            if let Err(e) =
                capture::capture_event(&config, &storage_cfg, &db, timestamp, &active_topics).await
            {
                tracing::error!("[{}] Capture error: {e:#}", config.id);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(topic: &str, is_active: bool) -> OnvifEvent {
        OnvifEvent {
            topic: topic.to_string(),
            is_active,
        }
    }

    #[test]
    fn person_detection_triggers() {
        let events = vec![event("tns1:RuleEngine/MyRuleDetector/PeopleDetect", true)];
        assert!(is_triggered(&events, &[]));
    }

    #[test]
    fn inactive_event_does_not_trigger() {
        let events = vec![event("tns1:RuleEngine/MyRuleDetector/PeopleDetect", false)];
        assert!(!is_triggered(&events, &[]));
    }

    #[test]
    fn raw_motion_does_not_trigger() {
        let events = vec![event("tns1:RuleEngine/CellMotionDetector/Motion", true)];
        assert!(!is_triggered(&events, &[]));
    }

    #[test]
    fn vehicle_detect_triggers_by_default() {
        // MyRuleDetector is in AI_TOPICS, so a custom Reolink rule reporting
        // VehicleDetect still triggers unless explicitly excluded.
        let events = vec![event("tns1:RuleEngine/MyRuleDetector/VehicleDetect", true)];
        assert!(is_triggered(&events, &[]));
    }

    #[test]
    fn excluded_topic_suppresses_matching_event() {
        let events = vec![event("tns1:RuleEngine/MyRuleDetector/VehicleDetect", true)];
        let excluded = vec!["VehicleDetect".to_string()];
        assert!(!is_triggered(&events, &excluded));
    }

    #[test]
    fn excluded_topic_does_not_suppress_other_events() {
        // excluded_topics on one camera must not silence unrelated detection
        // types reported through the same MyRuleDetector ONVIF rule.
        let events = vec![event("tns1:RuleEngine/MyRuleDetector/PeopleDetect", true)];
        let excluded = vec!["VehicleDetect".to_string()];
        assert!(is_triggered(&events, &excluded));
    }

    #[test]
    fn mixed_batch_triggers_if_any_event_qualifies() {
        let events = vec![
            event("tns1:RuleEngine/CellMotionDetector/Motion", true),
            event("tns1:RuleEngine/MyRuleDetector/PeopleDetect", true),
        ];
        assert!(is_triggered(&events, &[]));
    }
}
