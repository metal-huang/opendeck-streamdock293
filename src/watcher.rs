use futures_lite::StreamExt;
use mirajazz::{
    device::{DeviceWatcher, list_devices},
    error::MirajazzError,
    types::{DeviceLifecycleEvent, HidDeviceInfo},
};
use openaction::device_plugin;
use tokio_util::sync::CancellationToken;

use crate::{
    DEVICES, FLUSH_NOTIFY, TOKENS, TRACKER,
    device::device_task,
    mappings::{CandidateDevice, DEVICE_NAMESPACE, Kind, QUERIES},
    next_generation, power,
};

fn get_device_id(dev: &HidDeviceInfo) -> Option<String> {
    let _kind = Kind::from_vid_pid(dev.vendor_id, dev.product_id)?;
    let serial = dev
        .serial_number
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("355499441494");
    Some(format!("{}-293v2-{}", DEVICE_NAMESPACE, serial))
}

fn device_info_to_candidate(dev: HidDeviceInfo) -> Option<CandidateDevice> {
    let id = get_device_id(&dev)?;
    let kind = Kind::from_vid_pid(dev.vendor_id, dev.product_id)?;
    Some(CandidateDevice { id, dev, kind })
}

async fn spawn_device(candidate: CandidateDevice) {
    let tracker = TRACKER.lock().await.clone();
    let generation = next_generation();
    let dev_token = CancellationToken::new();

    if let Some((old_gen, old_token)) = TOKENS
        .write()
        .await
        .insert(candidate.id.clone(), (generation, dev_token.clone()))
    {
        log::info!(
            "Cancelling previous task gen={} for {}",
            old_gen,
            candidate.id
        );
        old_token.cancel();
    }

    tracker.spawn(device_task(candidate, generation, dev_token));
}

pub async fn watcher_task(token: CancellationToken) -> Result<(), MirajazzError> {
    log::info!("Scanning for StreamDock 293V2 (0x5500:0x1001)...");
    for dev in list_devices(&QUERIES).await? {
        if let Some(candidate) = device_info_to_candidate(dev.clone()) {
            log::info!("Found connected device: {:?}", candidate.id);
            spawn_device(candidate).await;
        }
    }

    let mut watcher = DeviceWatcher::new();
    let mut watcher_stream = watcher.watch(&QUERIES).await?;
    log::info!("HID watcher ready");

    loop {
        let ev = tokio::select! {
            v = watcher_stream.next() => v,
            _ = token.cancelled() => None,
        };

        let Some(ev) = ev else {
            log::info!("Watcher shutting down");
            break Ok(());
        };

        match ev {
            DeviceLifecycleEvent::Connected(info) => {
                if let Some(candidate) = device_info_to_candidate(info) {
                    if DEVICES.read().await.contains_key(&candidate.id) {
                        continue;
                    }
                    spawn_device(candidate).await;
                }
            }
            DeviceLifecycleEvent::Disconnected(info) => {
                if let Some(id) = get_device_id(&info) {
                    if let Some((_, dev_token)) = TOKENS.write().await.remove(&id) {
                        dev_token.cancel();
                    }
                    FLUSH_NOTIFY.write().await.remove(&id);
                    if let Some((generation, _)) = DEVICES.write().await.remove(&id) {
                        power::on_device_removed(&id, generation);
                    }
                    let _ = device_plugin::unregister_device(id.clone()).await;
                    log::info!("Disconnected device {}", id);
                }
            }
        }
    }
}
