use std::{sync::Arc, time::Duration};

use data_url::DataUrl;
use mirajazz::{device::Device, error::MirajazzError, state::DeviceStateUpdate};
use openaction::{device_plugin, global_events::SetImageEvent};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{
    DEVICES, FLUSH_NOTIFY, TOKENS,
    inputs::{opendeck_to_device, reset_held_state},
    mappings::{COL_COUNT, CandidateDevice, ENCODER_COUNT, KEY_COUNT, Kind, ROW_COUNT},
};

pub async fn device_task(candidate: CandidateDevice, token: CancellationToken) {
    log::info!("Running device task for {:?}", candidate);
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

        device.set_brightness(35).await?;
        device.clear_all_button_images().await?;
        device.flush().await?;

        Ok(device)
    }()
    .await;

    let device = match device {
        Ok(device) => device,
        Err(err) => {
            handle_error(&candidate.id, err).await;
            log::error!("Device init failed for {:?}", candidate);
            return;
        }
    };

    let flush_notify = Arc::new(Notify::new());
    FLUSH_NOTIFY
        .write()
        .await
        .insert(candidate.id.clone(), flush_notify.clone());
    DEVICES.write().await.insert(candidate.id.clone(), device);

    log::info!(
        "Registering device {} ({}x{})",
        candidate.id,
        COL_COUNT,
        ROW_COUNT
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
        FLUSH_NOTIFY.write().await.remove(&candidate.id);
        DEVICES.write().await.remove(&candidate.id);
        return;
    }

    tokio::select! {
        _ = device_events_task(&candidate) => {},
        _ = device_flush_task(&candidate.id, flush_notify, token.clone()) => {},
        _ = device_keepalive_task(&candidate.id, token.clone()) => {},
        _ = token.cancelled() => {}
    };

    FLUSH_NOTIFY.write().await.remove(&candidate.id);
    log::info!("Shutting down device {:?}", candidate);

    if let Some(device) = DEVICES.read().await.get(&candidate.id) {
        device.shutdown().await.ok();
    }

    log::info!("Device task finished for {:?}", candidate);
}

pub async fn handle_error(id: &str, err: MirajazzError) -> bool {
    log::error!("Device {} error: {}", id, err);

    if matches!(err, MirajazzError::ImageError(_) | MirajazzError::BadData) {
        return true;
    }

    log::info!("Deregistering device {}", id);
    let _ = device_plugin::unregister_device(id.to_owned()).await;

    if let Some(token) = TOKENS.read().await.get(id) {
        token.cancel();
    }

    DEVICES.write().await.remove(id);
    false
}

async fn device_flush_task(id: &str, notify: Arc<Notify>, token: CancellationToken) {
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

        let flush_result = {
            let guard = DEVICES.read().await;
            if let Some(device) = guard.get(id) {
                log::info!("Flushing pending images to {}", id);
                device.flush().await
            } else {
                Ok(())
            }
        };
        if let Err(err) = flush_result {
            handle_error(id, err).await;
            break;
        }
    }
}

async fn device_keepalive_task(id: &str, token: CancellationToken) {
    let mut interval = tokio::time::interval(Duration::from_secs(8));
    interval.tick().await;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = token.cancelled() => break,
        }
        let res = {
            let guard = DEVICES.read().await;
            if let Some(device) = guard.get(id) {
                device.keep_alive().await
            } else {
                Ok(())
            }
        };
        if let Err(err) = res {
            log::warn!("Keepalive failed for {}: {}", id, err);
            handle_error(id, err).await;
            break;
        }
    }
}

async fn device_events_task(candidate: &CandidateDevice) -> Result<(), MirajazzError> {
    let reader = {
        let guard = DEVICES.read().await;
        match guard.get(&candidate.id) {
            Some(device) => device.get_reader(crate::inputs::process_input),
            None => return Ok(()),
        }
    };

    log::info!("Input reader ready for {}", candidate.id);

    loop {
        let updates = match reader.read(None).await {
            Ok(updates) => updates,
            Err(e) => {
                if !handle_error(&candidate.id, e).await {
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

            if let Some(notify) = FLUSH_NOTIFY.read().await.get(id) {
                notify.notify_one();
            }
        }
        (Some(position), None) => {
            let wire = opendeck_to_device(position);
            log::info!("clearKey pos={} wire_id={}", position, wire + 1);
            device.clear_button_image(wire).await?;

            if let Some(notify) = FLUSH_NOTIFY.read().await.get(id) {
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
