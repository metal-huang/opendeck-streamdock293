use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use data_url::DataUrl;
use mirajazz::{device::Device, error::MirajazzError, state::DeviceStateUpdate};
use openaction::{device_plugin, global_events::SetImageEvent};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{
    DEVICES, FLUSH_NOTIFY, TOKENS,
    inputs::{opendeck_to_device, reset_held_state},
    mappings::{COL_COUNT, CandidateDevice, ENCODER_COUNT, KEY_COUNT, Kind, ROW_COUNT},
    power::{self, DEFAULT_BRIGHTNESS, WakeSource},
};

pub async fn device_task(candidate: CandidateDevice, generation: u64, token: CancellationToken) {
    log::info!(
        "Running device task (gen={}) for {:?}",
        generation,
        candidate
    );
    reset_held_state();

    let device = async || -> Result<Device, MirajazzError> {
        let device = Device::connect(&candidate.dev, 1, KEY_COUNT, ENCODER_COUNT)
            .await?
            .with_protocol_version(3)
            .with_packet_size(512)
            .with_stp_per_image(true)
            .with_post_stp_delay_ms(35)
            .with_max_image_bytes(10240)
            .with_supports_both_keypress_states(true);

        Ok(device)
    }()
    .await;

    let device = match device {
        Ok(device) => Arc::new(device),
        Err(err) => {
            handle_error(&candidate.id, generation, err).await;
            log::error!(
                "Device connect failed (gen={}) for {:?}",
                generation,
                candidate
            );
            return;
        }
    };

    if token.is_cancelled() {
        device.shutdown().await.ok();
        return;
    }

    let flush_notify = Arc::new(Notify::new());
    FLUSH_NOTIFY
        .write()
        .await
        .insert(candidate.id.clone(), (generation, flush_notify.clone()));
    DEVICES
        .write()
        .await
        .insert(candidate.id.clone(), (generation, device.clone()));

    match power::init_connected_device(&candidate.id, generation, DEFAULT_BRIGHTNESS, &token).await
    {
        Ok(true) => {}
        Ok(false) => {
            cleanup_generation(&candidate.id, generation).await;
            device.shutdown().await.ok();
            return;
        }
        Err(err) => {
            handle_error(&candidate.id, generation, err).await;
            log::error!(
                "Device init failed (gen={}) for {:?}",
                generation,
                candidate
            );
            device.shutdown().await.ok();
            return;
        }
    }

    if token.is_cancelled() {
        cleanup_generation(&candidate.id, generation).await;
        device.shutdown().await.ok();
        return;
    }

    log::info!(
        "Registering device {} ({}x{}, gen={})",
        candidate.id,
        COL_COUNT,
        ROW_COUNT,
        generation
    );
    if let Err(err) = device_plugin::register_device(
        candidate.id.clone(),
        candidate.kind.human_name(),
        ROW_COUNT as u8,
        COL_COUNT as u8,
        ENCODER_COUNT as u8,
        0,
    )
    .await
    {
        log::error!("Failed to register device {}: {}", candidate.id, err);
        cleanup_generation(&candidate.id, generation).await;
        device.shutdown().await.ok();
        return;
    }

    tokio::select! {
        _ = device_events_task(&candidate, generation, device.clone()) => {},
        _ = device_flush_task(&candidate.id, generation, device.clone(), flush_notify, token.clone()) => {},
        _ = device_keepalive_task(&candidate.id, generation, device.clone(), token.clone()) => {},
        _ = token.cancelled() => {}
    };

    cleanup_generation(&candidate.id, generation).await;
    log::info!("Shutting down device (gen={}) {:?}", generation, candidate);
    device.shutdown().await.ok();
    log::info!(
        "Device task finished (gen={}) for {:?}",
        generation,
        candidate
    );
}

async fn cleanup_generation(id: &str, generation: u64) {
    {
        let mut flush = FLUSH_NOTIFY.write().await;
        if flush.get(id).is_some_and(|(g, _)| *g == generation) {
            flush.remove(id);
        }
    }
    {
        let mut devices = DEVICES.write().await;
        if devices.get(id).is_some_and(|(g, _)| *g == generation) {
            devices.remove(id);
        }
    }
    {
        let mut tokens = TOKENS.write().await;
        if tokens.get(id).is_some_and(|(g, _)| *g == generation) {
            tokens.remove(id);
        }
    }
    power::on_device_removed(id, generation);
}

const IPC_UNREGISTER_TIMEOUT: Duration = Duration::from_secs(2);

async fn run_bounded_unregister<F, T>(
    timeout: Duration,
    cancel: Option<&CancellationToken>,
    unregister_fut: F,
) -> bool
where
    F: std::future::Future<Output = T>,
{
    match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => false,
            res = tokio::time::timeout(timeout, unregister_fut) => res.is_ok(),
        },
        None => tokio::time::timeout(timeout, unregister_fut).await.is_ok(),
    }
}

pub async fn deregister_and_cleanup(id: &str, generation: u64, cancel: Option<&CancellationToken>) {
    let is_current = {
        let devices = DEVICES.read().await;
        let tokens = TOKENS.read().await;
        devices.get(id).is_some_and(|(g, _)| *g == generation)
            || tokens.get(id).is_some_and(|(g, _)| *g == generation)
    };

    if !is_current {
        log::info!(
            "Ignoring stale cleanup for {} (gen={} already superseded)",
            id,
            generation
        );
        return;
    }

    log::info!("Deregistering device {} (gen={})", id, generation);
    if !run_bounded_unregister(
        IPC_UNREGISTER_TIMEOUT,
        cancel,
        device_plugin::unregister_device(id.to_owned()),
    )
    .await
    {
        log::warn!(
            "Unregister IPC timed out or cancelled for {} (gen={}); proceeding with local cleanup",
            id,
            generation
        );
    }

    let cancel_token = {
        let tokens = TOKENS.read().await;
        tokens
            .get(id)
            .filter(|(g, _)| *g == generation)
            .map(|(_, t)| t.clone())
    };
    if let Some(token) = cancel_token {
        token.cancel();
    }

    cleanup_generation(id, generation).await;
}

pub async fn handle_error(id: &str, generation: u64, err: MirajazzError) -> bool {
    handle_error_with_cancel(id, generation, err, None).await
}

pub async fn handle_error_with_cancel(
    id: &str,
    generation: u64,
    err: MirajazzError,
    cancel: Option<&CancellationToken>,
) -> bool {
    log::error!("Device {} (gen={}) error: {}", id, generation, err);

    if matches!(err, MirajazzError::ImageError(_) | MirajazzError::BadData) {
        return true;
    }

    deregister_and_cleanup(id, generation, cancel).await;
    false
}

async fn device_flush_task(
    id: &str,
    generation: u64,
    device: Arc<Device>,
    notify: Arc<Notify>,
    token: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = notify.notified() => {}
            _ = token.cancelled() => break,
        }

        loop {
            tokio::select! {
                _ = notify.notified() => {}
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(32)) => break,
            }
        }

        log::info!("Flushing pending images to {} (gen={})", id, generation);
        if let Err(err) = device.flush().await {
            handle_error(id, generation, err).await;
            break;
        }
    }
}

struct HeartbeatGapDetector {
    threshold: Duration,
    last_monotonic: Instant,
    last_wall: SystemTime,
}

impl HeartbeatGapDetector {
    fn new(threshold: Duration, now_monotonic: Instant, now_wall: SystemTime) -> Self {
        Self {
            threshold,
            last_monotonic: now_monotonic,
            last_wall: now_wall,
        }
    }

    /// Detects OS suspend gaps using both monotonic and wall-clock deltas so platforms where
    /// `Instant` pauses during suspend (e.g. Linux `CLOCK_MONOTONIC`) still observe wakeups.
    fn observe(&mut self, now_monotonic: Instant, now_wall: SystemTime) -> Option<Duration> {
        let monotonic_gap = now_monotonic.saturating_duration_since(self.last_monotonic);
        let wall_gap = now_wall
            .duration_since(self.last_wall)
            .unwrap_or(Duration::ZERO);
        self.last_monotonic = now_monotonic;
        self.last_wall = now_wall;

        let effective_gap = monotonic_gap.max(wall_gap);
        (effective_gap > self.threshold).then_some(effective_gap)
    }
}

async fn device_keepalive_task(
    id: &str,
    generation: u64,
    device: Arc<Device>,
    token: CancellationToken,
) {
    const HEARTBEAT_SECS: u64 = 8;
    let mut interval = tokio::time::interval(Duration::from_secs(HEARTBEAT_SECS));
    interval.tick().await;
    let mut gap_detector = HeartbeatGapDetector::new(
        Duration::from_secs(HEARTBEAT_SECS * 2),
        Instant::now(),
        SystemTime::now(),
    );
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = token.cancelled() => break,
        }

        let detected_gap = gap_detector.observe(Instant::now(), SystemTime::now());

        if power::is_keepalive_suppressed() {
            continue;
        }

        if let Some(gap) = detected_gap {
            log::info!(
                "Heartbeat gap {:?} detected for {} (gen={}); triggering wake recovery and skipping keepalive",
                gap,
                id,
                generation
            );
            power::trigger_wake(WakeSource::HeartbeatGap);
            continue;
        }

        if let Err(err) = device.keep_alive().await {
            log::warn!("Keepalive failed for {} (gen={}): {}", id, generation, err);
            handle_error(id, generation, err).await;
            break;
        }
    }
}

async fn device_events_task(
    candidate: &CandidateDevice,
    generation: u64,
    device: Arc<Device>,
) -> Result<(), MirajazzError> {
    let reader = device.get_reader(crate::inputs::process_input);
    log::info!(
        "Input reader ready for {} (gen={})",
        candidate.id,
        generation
    );

    loop {
        let updates = match reader.read(None).await {
            Ok(updates) => updates,
            Err(e) => {
                if !handle_error(&candidate.id, generation, e).await {
                    break;
                }
                continue;
            }
        };

        for update in updates {
            log::info!("Key update: {:?}", update);
            let id = candidate.id.clone();

            match update {
                DeviceStateUpdate::ButtonDown(key) => {
                    let _ = device_plugin::key_down(id, key).await;
                }
                DeviceStateUpdate::ButtonUp(key) => {
                    let _ = device_plugin::key_up(id, key).await;
                }
                _ => {}
            }
        }
    }

    Ok(())
}

pub async fn handle_set_image(
    device: &Device,
    id: &str,
    generation: u64,
    evt: SetImageEvent,
) -> Result<(), MirajazzError> {
    match (evt.position, evt.image) {
        (Some(position), Some(image_uri)) => {
            let Ok(url) = DataUrl::process(image_uri.as_str()) else {
                log::error!("Invalid data URL for button {}", position);
                return Ok(());
            };
            let Ok((body, _fragment)) = url.decode_to_vec() else {
                log::error!("Failed to decode data URL for button {}", position);
                return Ok(());
            };

            let image = image::load_from_memory(body.as_slice())?;
            let kind = Kind::from_vid_pid(device.vid, device.pid).unwrap();
            let wire = opendeck_to_device(position);
            log::info!(
                "setImage pos={} wire_id={} raw_bytes={}",
                position,
                wire + 1,
                body.len()
            );

            device
                .set_button_image(wire, kind.image_format(), image)
                .await?;

            let notify = {
                let guard = FLUSH_NOTIFY.read().await;
                guard
                    .get(id)
                    .filter(|(g, _)| *g == generation)
                    .map(|(_, n)| n.clone())
            };
            if let Some(notify) = notify {
                notify.notify_one();
            }
        }
        (Some(position), None) => {
            let wire = opendeck_to_device(position);
            log::info!("clearKey pos={} wire_id={}", position, wire + 1);
            device.clear_button_image(wire).await?;

            let notify = {
                let guard = FLUSH_NOTIFY.read().await;
                guard
                    .get(id)
                    .filter(|(g, _)| *g == generation)
                    .map(|(_, n)| n.clone())
            };
            if let Some(notify) = notify {
                notify.notify_one();
            }
        }
        (None, None) => {
            log::info!("clearAll keys");
            device.clear_all_button_images().await?;
            device.flush().await?;
        }
        _ => {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_gap_detector_handles_normal_monotonic_wall_and_backwards_ntp() {
        let m0 = Instant::now();
        let w0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut detector = HeartbeatGapDetector::new(Duration::from_secs(16), m0, w0);

        // Normal 8s heartbeat tick -> no gap
        let m1 = m0 + Duration::from_secs(8);
        let w1 = w0 + Duration::from_secs(8);
        assert_eq!(detector.observe(m1, w1), None);

        // Monotonic clock advances across wake (e.g. Windows QPC) -> triggers gap
        let m2 = m1 + Duration::from_secs(45);
        let w2 = w1 + Duration::from_secs(45);
        assert_eq!(detector.observe(m2, w2), Some(Duration::from_secs(45)));

        // Linux CLOCK_MONOTONIC frozen during suspend: monotonic delta is only 8s,
        // while wall clock jumps by 120s -> still triggers wake fallback
        let m3 = m2 + Duration::from_secs(8);
        let w3 = w2 + Duration::from_secs(120);
        assert_eq!(detector.observe(m3, w3), Some(Duration::from_secs(120)));

        // Backwards NTP step -> saturates wall_gap to 0, must not false-trigger or panic
        let m4 = m3 + Duration::from_secs(8);
        let w4 = w3 - Duration::from_secs(300);
        assert_eq!(detector.observe(m4, w4), None);
    }

    #[tokio::test]
    async fn bounded_unregister_returns_promptly_on_timeout_and_cancel() {
        // Hung unregister IPC times out cleanly so local cleanup always runs
        let completed = run_bounded_unregister(
            Duration::from_millis(30),
            None,
            std::future::pending::<()>(),
        )
        .await;
        assert!(!completed);

        // Hung unregister IPC cancels immediately when worker token is cancelled
        let token = CancellationToken::new();
        let cancel_clone = token.clone();
        let waiter = tokio::spawn(async move {
            run_bounded_unregister(
                Duration::from_secs(60),
                Some(&cancel_clone),
                std::future::pending::<()>(),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(15)).await;
        token.cancel();
        let completed = tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("cancelled unregister must return promptly")
            .expect("task join");
        assert!(!completed);
    }
}
