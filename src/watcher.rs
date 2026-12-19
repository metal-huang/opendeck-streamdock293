use futures_lite::StreamExt;
use mirajazz::{
    device::{DeviceWatcher, list_devices},
    error::MirajazzError,
    types::{DeviceLifecycleEvent, HidDeviceInfo},
};
use openaction::device_plugin;
use tokio_util::sync::CancellationToken;

use crate::{
    DEVICES, TOKENS, TRACKER,
    device::device_task,
    mappings::{CandidateDevice, DEVICE_NAMESPACE, Kind, QUERIES},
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

pub async fn watcher_task(token: CancellationToken) -> Result<(), MirajazzError> {
    let tracker = TRACKER.lock().await.clone();

    log::info!("Scanning for StreamDock 293V2 (0x5500:0x1001)...");
    for dev in list_devices(&QUERIES).await? {
        if let Some(candidate) = device_info_to_candidate(dev.clone()) {
            log::info!("Found connected device: {:?}", candidate.id);
            let dev_token = CancellationToken::new();
            TOKENS
                .write()
                .await
                .insert(candidate.id.clone(), dev_token.clone());
            tracker.spawn(device_task(candidate, dev_token));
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
                    let dev_token = CancellationToken::new();
                    TOKENS
                        .write()
                        .await
                        .insert(candidate.id.clone(), dev_token.clone());
                    tracker.spawn(device_task(candidate, dev_token));
                }
            }
            DeviceLifecycleEvent::Disconnected(info) => {
                if let Some(id) = get_device_id(&info) {
                    if let Some(dev_token) = TOKENS.write().await.remove(&id) {
                        dev_token.cancel();
                    }
                    DEVICES.write().await.remove(&id);
                    let _ = device_plugin::unregister_device(id.clone()).await;
                    log::info!("Disconnected device {}", id);
                }
            }
        }
    }
}
