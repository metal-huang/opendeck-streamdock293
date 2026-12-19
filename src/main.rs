use std::{
    collections::HashMap,
    process::exit,
    sync::{Arc, LazyLock},
};

use device::{handle_error, handle_set_image};
use mirajazz::device::Device;
use openaction::{async_trait, device_plugin, global_events::*, *};
use tokio::sync::{Mutex, Notify, RwLock};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use watcher::watcher_task;

#[cfg(not(target_os = "windows"))]
use tokio::signal::unix::{SignalKind, signal};

mod device;
mod inputs;
mod mappings;
mod watcher;

pub static DEVICES: LazyLock<RwLock<HashMap<String, Device>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));
pub static TOKENS: LazyLock<RwLock<HashMap<String, CancellationToken>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));
pub static FLUSH_NOTIFY: LazyLock<RwLock<HashMap<String, Arc<Notify>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));
pub static TRACKER: LazyLock<Mutex<TaskTracker>> = LazyLock::new(|| Mutex::new(TaskTracker::new()));

struct GlobalEventHandlerImpl {}

static GLOBAL_EVENT_HANDLER: GlobalEventHandlerImpl = GlobalEventHandlerImpl {};

#[async_trait]
impl GlobalEventHandler for GlobalEventHandlerImpl {
    async fn plugin_ready(&self) -> OpenActionResult<()> {
        let tracker = TRACKER.lock().await.clone();
        let token = CancellationToken::new();
        tracker.spawn(watcher_task(token.clone()));
        TOKENS
            .write()
            .await
            .insert("_watcher_task".to_string(), token);
        log::info!("StreamDock 293V2 plugin initialized");
        Ok(())
    }

    async fn device_plugin_set_image(&self, event: SetImageEvent) -> OpenActionResult<()> {
        if event.controller.as_deref() == Some("Encoder") {
            return Ok(());
        }
        let id = event.device.clone();
        if let Some(device) = DEVICES.read().await.get(&event.device) {
            if let Err(err) = handle_set_image(device, &id, event).await {
                handle_error(&id, err).await;
            }
        } else {
            log::warn!("setImage for unknown device: {}", event.device);
        }
        Ok(())
    }

    async fn device_plugin_set_brightness(
        &self,
        event: SetBrightnessEvent,
    ) -> OpenActionResult<()> {
        let id = event.device.clone();
        if let Some(device) = DEVICES.read().await.get(&event.device)
            && let Err(err) = device.set_brightness(event.brightness).await
        {
            handle_error(&id, err).await;
        }
        Ok(())
    }

    async fn system_did_wake_up(&self, _event: SystemDidWakeUpEvent) -> OpenActionResult<()> {
        log::info!("System woke up, resetting StreamDock 293V2");
        let devices = DEVICES.read().await;
        for (id, device) in devices.iter() {
            let _ = device.reset().await;
            let _ = device_plugin::rerender_images(id.clone()).await;
        }
        Ok(())
    }
}

async fn shutdown() {
    let tokens = TOKENS.write().await;
    for token in tokens.values() {
        token.cancel();
    }
}

async fn connect() {
    set_global_event_handler(&GLOBAL_EVENT_HANDLER);
    if let Err(error) = run(std::env::args().collect()).await {
        log::error!("Failed to initialize plugin: {}", error);
        exit(1);
    }
}

#[cfg(not(target_os = "windows"))]
async fn sigterm() {
    if let Ok(mut sig) = signal(SignalKind::terminate()) {
        sig.recv().await;
    }
}

#[cfg(target_os = "windows")]
async fn sigterm() {
    std::future::pending::<()>().await;
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    simplelog::TermLogger::init(
        simplelog::LevelFilter::Info,
        simplelog::Config::default(),
        simplelog::TerminalMode::Stdout,
        simplelog::ColorChoice::Never,
    )?;

    tokio::select! {
        _ = connect() => {},
        _ = sigterm() => {},
    }

    log::info!("Shutting down");
    shutdown().await;

    let tracker = TRACKER.lock().await.clone();
    tracker.close();
    tracker.wait().await;
    log::info!("Exited cleanly");
    Ok(())
}
