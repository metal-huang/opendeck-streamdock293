use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use mirajazz::{device::Device, error::MirajazzError};
use openaction::device_plugin;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    DEVICES, TRACKER,
    device::{deregister_and_cleanup, handle_error_with_cancel},
};

pub const DEFAULT_BRIGHTNESS: u8 = 35;

const HID_SLEEP_TIMEOUT: Duration = Duration::from_millis(250);
const HID_CONNECT_INIT_TIMEOUT: Duration = Duration::from_secs(3);
const HID_BRIGHTNESS_TIMEOUT: Duration = Duration::from_secs(1);
const HID_WAKE_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(target_os = "windows")]
const SUSPEND_ACK_WAIT: Duration = Duration::from_millis(600);
#[cfg(target_os = "windows")]
const SHUTDOWN_ACK_WAIT: Duration = Duration::from_millis(450);
#[cfg(target_os = "windows")]
const WINDOW_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const RESUME_SETTLE_DELAY: Duration = Duration::from_millis(750);
const WAKE_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_WAKE_RETRIES: u8 = 3;
const WAKE_DEBOUNCE_WINDOW: Duration = Duration::from_secs(3);
const HEARTBEAT_WAKE_DEBOUNCE_WINDOW: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub enum SleepReason {
    Suspend = 0b001,
    Lock = 0b010,
    Shutdown = 0b100,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeSource {
    PowerResume,
    SessionUnlock,
    OpenAction,
    HeartbeatGap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrightnessUpdateAction {
    ApplyNow(u8),
    DeferUntilWake,
    IgnoreWhileSleeping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectInitAction {
    Awake { brightness: u8 },
    Asleep { saved_brightness: u8 },
    Stale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeDecision {
    NoOp,
    StayAsleep,
    Coalesced,
    Debounced,
    Schedule {
        delay: Duration,
        wake_generation: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeRetryAction {
    Schedule(WakeDecision),
    Exhausted,
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SleepDeviceTarget {
    pub id: String,
    pub generation: u64,
    pub saved_brightness: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeDeviceTarget {
    pub id: String,
    pub generation: u64,
    pub target_brightness: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DevicePowerState {
    generation: u64,
    connected_at: Instant,
    active_brightness: u8,
    last_nonzero_brightness: u8,
    saved_brightness_before_sleep: Option<u8>,
    is_sleeping: bool,
    wake_retries: u8,
}

#[derive(Debug)]
pub struct PowerStateMachine {
    reasons: u8,
    sleep_on_lock: bool,
    needs_usb_reset: bool,
    wake_pending: bool,
    wake_in_progress: bool,
    wake_generation: u64,
    last_resume_at: Option<Instant>,
    pending_wake_cutoff: Option<Instant>,
    last_wake_completed_at: Option<Instant>,
    devices: HashMap<String, DevicePowerState>,
}

impl PowerStateMachine {
    pub fn new(sleep_on_lock: bool) -> Self {
        Self {
            reasons: 0,
            sleep_on_lock,
            needs_usb_reset: false,
            wake_pending: false,
            wake_in_progress: false,
            wake_generation: 0,
            last_resume_at: None,
            pending_wake_cutoff: None,
            last_wake_completed_at: None,
            devices: HashMap::new(),
        }
    }

    pub fn is_sleeping(&self) -> bool {
        self.reasons != 0 || self.devices.values().any(|d| d.is_sleeping)
    }

    pub fn is_keepalive_suppressed(&self) -> bool {
        self.is_sleeping() || self.wake_pending || self.wake_in_progress
    }

    pub fn on_device_connected(
        &mut self,
        id: &str,
        generation: u64,
        initial_brightness: u8,
        now: Instant,
    ) -> ConnectInitAction {
        if self
            .devices
            .get(id)
            .is_some_and(|existing| generation < existing.generation)
        {
            return ConnectInitAction::Stale;
        }
        let clamped = initial_brightness.clamp(0, 100);
        let last_nonzero = if clamped > 0 {
            clamped
        } else {
            DEFAULT_BRIGHTNESS
        };
        let system_sleeping = self.reasons != 0;
        self.devices.insert(
            id.to_owned(),
            DevicePowerState {
                generation,
                connected_at: now,
                active_brightness: clamped,
                last_nonzero_brightness: last_nonzero,
                saved_brightness_before_sleep: system_sleeping.then_some(last_nonzero),
                is_sleeping: system_sleeping,
                wake_retries: 0,
            },
        );
        if system_sleeping {
            ConnectInitAction::Asleep {
                saved_brightness: last_nonzero,
            }
        } else {
            ConnectInitAction::Awake {
                brightness: clamped,
            }
        }
    }

    pub fn on_device_removed(&mut self, id: &str, generation: u64) {
        if self
            .devices
            .get(id)
            .is_some_and(|entry| entry.generation == generation)
        {
            self.devices.remove(id);
        }
    }

    pub fn on_set_brightness(
        &mut self,
        id: &str,
        generation: u64,
        brightness: u8,
    ) -> BrightnessUpdateAction {
        let clamped = brightness.clamp(0, 100);
        let system_sleeping = self.reasons != 0;

        let Some(entry) = self.devices.get_mut(id) else {
            return if system_sleeping {
                BrightnessUpdateAction::IgnoreWhileSleeping
            } else {
                BrightnessUpdateAction::ApplyNow(clamped)
            };
        };
        if entry.generation != generation {
            return BrightnessUpdateAction::IgnoreWhileSleeping;
        }

        if entry.is_sleeping || system_sleeping {
            if clamped > 0 {
                entry.active_brightness = clamped;
                entry.last_nonzero_brightness = clamped;
                entry.saved_brightness_before_sleep = Some(clamped);
                BrightnessUpdateAction::DeferUntilWake
            } else {
                BrightnessUpdateAction::IgnoreWhileSleeping
            }
        } else {
            entry.active_brightness = clamped;
            if clamped > 0 {
                entry.last_nonzero_brightness = clamped;
            }
            BrightnessUpdateAction::ApplyNow(clamped)
        }
    }

    pub fn on_enter_sleep(&mut self, reason: SleepReason) -> Vec<SleepDeviceTarget> {
        if reason == SleepReason::Lock && !self.sleep_on_lock {
            return Vec::new();
        }

        self.reasons |= reason as u8;
        if reason == SleepReason::Suspend {
            self.needs_usb_reset = true;
            self.last_resume_at = None;
        }
        self.wake_pending = false;
        self.wake_in_progress = false;
        self.pending_wake_cutoff = None;
        self.wake_generation = self.wake_generation.wrapping_add(1);

        let mut targets = Vec::new();
        for (id, entry) in &mut self.devices {
            entry.wake_retries = 0;
            if entry.is_sleeping {
                continue;
            }
            let saved = if entry.active_brightness > 0 {
                entry.active_brightness
            } else {
                entry.last_nonzero_brightness
            };
            entry.saved_brightness_before_sleep = Some(saved);
            entry.is_sleeping = true;
            targets.push(SleepDeviceTarget {
                id: id.clone(),
                generation: entry.generation,
                saved_brightness: saved,
            });
        }
        targets
    }

    pub fn on_shutdown_cancelled(&mut self, now: Instant) -> WakeDecision {
        if (self.reasons & (SleepReason::Shutdown as u8)) == 0 {
            return WakeDecision::NoOp;
        }
        self.reasons &= !(SleepReason::Shutdown as u8);
        if self.reasons != 0 {
            return WakeDecision::StayAsleep;
        }
        if self.wake_pending {
            return WakeDecision::Coalesced;
        }
        self.wake_pending = true;
        self.pending_wake_cutoff = Some(now);
        self.wake_generation = self.wake_generation.wrapping_add(1);
        WakeDecision::Schedule {
            delay: Duration::ZERO,
            wake_generation: self.wake_generation,
        }
    }

    pub fn on_wake_signal(&mut self, source: WakeSource, now: Instant) -> WakeDecision {
        match source {
            WakeSource::PowerResume => {
                self.reasons &= !(SleepReason::Suspend as u8);
                self.reasons &= !(SleepReason::Shutdown as u8);
                self.needs_usb_reset = true;
                self.last_resume_at = Some(now);
            }
            WakeSource::SessionUnlock => {
                let had_lock_or_sleep = (self.reasons & (SleepReason::Lock as u8)) != 0
                    || self.devices.values().any(|d| d.is_sleeping);
                if !self.sleep_on_lock && (self.reasons & (SleepReason::Lock as u8)) == 0 {
                    return WakeDecision::NoOp;
                }
                self.reasons &= !(SleepReason::Lock as u8);
                if !had_lock_or_sleep && !self.needs_usb_reset {
                    return WakeDecision::NoOp;
                }
            }
            WakeSource::OpenAction | WakeSource::HeartbeatGap => {
                self.reasons &= !(SleepReason::Suspend as u8);
                self.needs_usb_reset = true;
                if self.last_resume_at.is_none() {
                    self.last_resume_at = Some(now);
                }
            }
        }

        if self.reasons != 0 {
            return WakeDecision::StayAsleep;
        }

        if self.wake_pending {
            return WakeDecision::Coalesced;
        }

        let debounce_window = match source {
            WakeSource::HeartbeatGap => HEARTBEAT_WAKE_DEBOUNCE_WINDOW,
            WakeSource::SessionUnlock => Duration::ZERO,
            WakeSource::PowerResume | WakeSource::OpenAction => WAKE_DEBOUNCE_WINDOW,
        };

        if debounce_window > Duration::ZERO
            && self
                .last_wake_completed_at
                .is_some_and(|t| now.saturating_duration_since(t) < debounce_window)
        {
            self.needs_usb_reset = false;
            return WakeDecision::Debounced;
        }

        let delay = if self.needs_usb_reset {
            if source == WakeSource::SessionUnlock {
                let elapsed = self
                    .last_resume_at
                    .map_or(RESUME_SETTLE_DELAY, |t| now.saturating_duration_since(t));
                RESUME_SETTLE_DELAY.saturating_sub(elapsed)
            } else {
                RESUME_SETTLE_DELAY
            }
        } else {
            Duration::ZERO
        };

        self.wake_pending = true;
        self.pending_wake_cutoff = Some(now);
        self.wake_generation = self.wake_generation.wrapping_add(1);

        WakeDecision::Schedule {
            delay,
            wake_generation: self.wake_generation,
        }
    }

    pub fn take_wake_batch_if_current(
        &mut self,
        wake_generation: u64,
        now: Instant,
    ) -> Vec<WakeDeviceTarget> {
        if !self.wake_pending || self.wake_generation != wake_generation || self.reasons != 0 {
            return Vec::new();
        }

        self.wake_pending = false;
        let do_reset = std::mem::take(&mut self.needs_usb_reset);
        let cutoff = self.pending_wake_cutoff.take().unwrap_or(now);
        self.last_resume_at = None;
        self.last_wake_completed_at = Some(now);

        let mut targets = Vec::new();
        for (id, entry) in &mut self.devices {
            let should_wake = entry.is_sleeping || (do_reset && entry.connected_at <= cutoff);
            if !should_wake {
                continue;
            }

            let target_brightness = entry.saved_brightness_before_sleep.take().unwrap_or(
                if entry.active_brightness > 0 {
                    entry.active_brightness
                } else {
                    entry.last_nonzero_brightness
                },
            );
            entry.is_sleeping = false;
            entry.active_brightness = target_brightness;
            if target_brightness > 0 {
                entry.last_nonzero_brightness = target_brightness;
            }
            targets.push(WakeDeviceTarget {
                id: id.clone(),
                generation: entry.generation,
                target_brightness,
            });
        }
        if !targets.is_empty() {
            self.wake_in_progress = true;
        }
        targets
    }

    pub fn finish_wake_batch(&mut self) {
        self.wake_in_progress = false;
    }

    pub fn on_wake_target_succeeded(&mut self, id: &str, generation: u64) {
        if let Some(entry) = self.devices.get_mut(id)
            && entry.generation == generation
        {
            entry.wake_retries = 0;
        }
    }

    /// Restores pending wake state for a device whose wake/rerender timed out or failed transiently,
    /// scheduling a bounded retry instead of silently leaving the panel dark or blank.
    pub fn on_wake_target_timeout(
        &mut self,
        id: &str,
        generation: u64,
        target_brightness: u8,
        now: Instant,
    ) -> WakeRetryAction {
        if self.reasons != 0 {
            return WakeRetryAction::Ignored;
        }
        let Some(entry) = self.devices.get_mut(id) else {
            return WakeRetryAction::Ignored;
        };
        if entry.generation != generation {
            return WakeRetryAction::Ignored;
        }
        if entry.wake_retries >= MAX_WAKE_RETRIES {
            return WakeRetryAction::Exhausted;
        }

        entry.wake_retries += 1;
        entry.is_sleeping = true;
        entry.saved_brightness_before_sleep = Some(target_brightness);
        self.needs_usb_reset = true;
        self.last_wake_completed_at = None;

        if self.wake_pending {
            return WakeRetryAction::Schedule(WakeDecision::Coalesced);
        }

        self.wake_pending = true;
        self.pending_wake_cutoff = Some(now);
        self.wake_generation = self.wake_generation.wrapping_add(1);
        WakeRetryAction::Schedule(WakeDecision::Schedule {
            delay: WAKE_RETRY_DELAY,
            wake_generation: self.wake_generation,
        })
    }
}

pub fn sleep_on_lock_enabled() -> bool {
    !matches!(
        std::env::var("STREAMDOCK293_SLEEP_ON_LOCK")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("0" | "false" | "no" | "off")
    )
}

#[derive(Debug, PartialEq, Eq)]
enum BoundedOutcome<T> {
    Completed(T),
    TimedOut,
    Cancelled,
}

async fn run_bounded_io<F, T>(
    timeout: Duration,
    token: &CancellationToken,
    fut: F,
) -> BoundedOutcome<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::select! {
        biased;
        _ = token.cancelled() => BoundedOutcome::Cancelled,
        res = tokio::time::timeout(timeout, fut) => match res {
            Ok(val) => BoundedOutcome::Completed(val),
            Err(_) => BoundedOutcome::TimedOut,
        }
    }
}

#[derive(Debug)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
enum PowerCommand {
    DeviceConnected {
        id: String,
        generation: u64,
        initial_brightness: u8,
        device_token: CancellationToken,
        reply: tokio::sync::oneshot::Sender<Result<bool, MirajazzError>>,
    },
    SetBrightness {
        id: String,
        brightness: u8,
    },
    EnterSleep {
        reason: SleepReason,
        ack: Option<std::sync::mpsc::SyncSender<()>>,
    },
    ShutdownCancelled,
    WakeSignal {
        source: WakeSource,
    },
    ExecuteWake {
        wake_generation: u64,
    },
}

static POWER_STATE: LazyLock<Mutex<PowerStateMachine>> =
    LazyLock::new(|| Mutex::new(PowerStateMachine::new(sleep_on_lock_enabled())));
static POWER_TX: LazyLock<Mutex<Option<mpsc::UnboundedSender<PowerCommand>>>> =
    LazyLock::new(|| Mutex::new(None));

fn lock_state() -> std::sync::MutexGuard<'static, PowerStateMachine> {
    POWER_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn is_sleeping() -> bool {
    lock_state().is_sleeping()
}

pub fn is_keepalive_suppressed() -> bool {
    lock_state().is_keepalive_suppressed()
}

pub fn on_device_removed(id: &str, generation: u64) {
    lock_state().on_device_removed(id, generation);
}

pub async fn init_connected_device(
    id: &str,
    generation: u64,
    initial_brightness: u8,
    token: &CancellationToken,
) -> Result<bool, MirajazzError> {
    if token.is_cancelled() {
        return Ok(false);
    }

    let tx = POWER_TX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();

    let Some(tx) = tx else {
        log::debug!(
            "Skipping init for {} (gen={}) because power monitor is not running",
            id,
            generation
        );
        return Ok(false);
    };

    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if tx
        .send(PowerCommand::DeviceConnected {
            id: id.to_owned(),
            generation,
            initial_brightness,
            device_token: token.clone(),
            reply: reply_tx,
        })
        .is_err()
    {
        return Ok(false);
    }

    tokio::select! {
        biased;
        _ = token.cancelled() => Ok(false),
        res = reply_rx => match res {
            Ok(result) => result,
            Err(_) => Ok(false),
        },
    }
}

pub fn request_set_brightness(id: &str, brightness: u8) {
    let tx = POWER_TX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(tx) = tx {
        let _ = tx.send(PowerCommand::SetBrightness {
            id: id.to_owned(),
            brightness,
        });
    }
}

pub fn trigger_wake(source: WakeSource) {
    let tx = POWER_TX
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(tx) = tx {
        let _ = tx.send(PowerCommand::WakeSignal { source });
    }
}

pub async fn start_power_monitor(token: CancellationToken) {
    let sleep_on_lock = sleep_on_lock_enabled();
    {
        let mut state = lock_state();
        state.sleep_on_lock = sleep_on_lock;
    }

    let (tx, rx) = mpsc::unbounded_channel();
    {
        let mut guard = POWER_TX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(tx.clone());
    }

    let tracker = TRACKER.lock().await.clone();
    tracker.spawn(power_worker_task(tx, rx, sleep_on_lock, token));
}

async fn power_worker_task(
    tx: mpsc::UnboundedSender<PowerCommand>,
    mut rx: mpsc::UnboundedReceiver<PowerCommand>,
    sleep_on_lock: bool,
    token: CancellationToken,
) {
    #[cfg(target_os = "windows")]
    let win_handle = win32::spawn_window_thread(tx.clone(), sleep_on_lock);
    #[cfg(not(target_os = "windows"))]
    let _ = sleep_on_lock;

    let tracker = TRACKER.lock().await.clone();

    loop {
        let cmd = tokio::select! {
            biased;
            _ = token.cancelled() => break,
            maybe_cmd = rx.recv() => match maybe_cmd {
                Some(cmd) => cmd,
                None => break,
            }
        };

        match cmd {
            PowerCommand::DeviceConnected {
                id,
                generation,
                initial_brightness,
                device_token,
                reply,
            } => {
                let result = execute_device_connected(
                    &id,
                    generation,
                    initial_brightness,
                    &token,
                    &device_token,
                )
                .await;
                let _ = reply.send(result);
            }
            PowerCommand::SetBrightness { id, brightness } => {
                execute_set_brightness(&id, brightness, &token).await;
            }
            PowerCommand::EnterSleep { reason, ack } => {
                let targets = lock_state().on_enter_sleep(reason);
                if !targets.is_empty() {
                    log::info!(
                        "Entering sleep ({:?}) for {} device(s)",
                        reason,
                        targets.len()
                    );
                }
                for target in targets {
                    if token.is_cancelled() {
                        break;
                    }
                    sleep_device_target(target, &token).await;
                }
                if let Some(ack) = ack {
                    let _ = ack.try_send(());
                }
            }
            PowerCommand::ShutdownCancelled => {
                let decision = lock_state().on_shutdown_cancelled(Instant::now());
                handle_wake_decision(decision, &tx, &tracker, &token).await;
            }
            PowerCommand::WakeSignal { source } => {
                let decision = lock_state().on_wake_signal(source, Instant::now());
                match decision {
                    WakeDecision::StayAsleep => {
                        log::info!(
                            "Wake signal ({:?}) received while session remains locked",
                            source
                        );
                    }
                    WakeDecision::Coalesced | WakeDecision::Debounced => {
                        log::debug!("Wake signal ({:?}) coalesced/debounced", source);
                    }
                    WakeDecision::NoOp => {}
                    WakeDecision::Schedule { .. } => {
                        handle_wake_decision(decision, &tx, &tracker, &token).await;
                    }
                }
            }
            PowerCommand::ExecuteWake { wake_generation } => {
                execute_wake_batch(wake_generation, &tx, &tracker, &token).await;
            }
        }
    }

    {
        let mut guard = POWER_TX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }
    rx.close();
    drop(rx);

    #[cfg(target_os = "windows")]
    if let Some(handle) = win_handle {
        win32::stop_window_thread(handle).await;
    }
}

fn schedule_delayed_wake(
    delay: Duration,
    wake_generation: u64,
    tx: &mpsc::UnboundedSender<PowerCommand>,
    tracker: &tokio_util::task::TaskTracker,
    token: &CancellationToken,
) {
    let tx = tx.clone();
    let token = token.clone();
    tracker.spawn(async move {
        tokio::select! {
            _ = token.cancelled() => {}
            _ = tokio::time::sleep(delay) => {
                let _ = tx.send(PowerCommand::ExecuteWake { wake_generation });
            }
        }
    });
}

async fn handle_wake_decision(
    decision: WakeDecision,
    tx: &mpsc::UnboundedSender<PowerCommand>,
    tracker: &tokio_util::task::TaskTracker,
    token: &CancellationToken,
) {
    if let WakeDecision::Schedule {
        delay,
        wake_generation,
    } = decision
    {
        if delay.is_zero() {
            execute_wake_batch(wake_generation, tx, tracker, token).await;
        } else {
            schedule_delayed_wake(delay, wake_generation, tx, tracker, token);
        }
    }
}

async fn sleep_device_target(target: SleepDeviceTarget, token: &CancellationToken) {
    let entry = DEVICES.read().await.get(&target.id).cloned();
    let Some((current_gen, device)) = entry else {
        return;
    };
    if current_gen != target.generation {
        return;
    }

    match run_bounded_io(HID_SLEEP_TIMEOUT, token, async {
        device.set_brightness(0).await?;
        device.sleep().await
    })
    .await
    {
        BoundedOutcome::Completed(Ok(())) => {
            log::info!(
                "Put device {} (gen={}, saved_brightness={}) to sleep",
                target.id,
                target.generation,
                target.saved_brightness
            );
        }
        BoundedOutcome::Completed(Err(err)) => {
            log::warn!(
                "Failed to sleep device {} (gen={}): {}",
                target.id,
                target.generation,
                err
            );
        }
        BoundedOutcome::TimedOut => {
            log::warn!(
                "Timed out putting device {} (gen={}) to sleep",
                target.id,
                target.generation
            );
        }
        BoundedOutcome::Cancelled => {
            log::debug!(
                "Cancelled sleep for device {} (gen={}) during shutdown",
                target.id,
                target.generation
            );
        }
    }
}

async fn execute_device_connected(
    id: &str,
    generation: u64,
    initial_brightness: u8,
    worker_token: &CancellationToken,
    device_token: &CancellationToken,
) -> Result<bool, MirajazzError> {
    if worker_token.is_cancelled() || device_token.is_cancelled() {
        return Ok(false);
    }

    let (device, action) = {
        let devices = DEVICES.read().await;
        let Some((current_gen, device)) = devices.get(id) else {
            return Ok(false);
        };
        if *current_gen != generation {
            return Ok(false);
        }
        let action =
            lock_state().on_device_connected(id, generation, initial_brightness, Instant::now());
        (device.clone(), action)
    };

    let outcome = match action {
        ConnectInitAction::Stale => return Ok(false),
        ConnectInitAction::Awake { brightness } => {
            run_bounded_io(HID_CONNECT_INIT_TIMEOUT, worker_token, async {
                tokio::select! {
                    biased;
                    _ = device_token.cancelled() => None,
                    res = async {
                        device.set_brightness(brightness).await?;
                        device.clear_all_button_images().await?;
                        device.flush().await
                    } => Some(res),
                }
            })
            .await
        }
        ConnectInitAction::Asleep { saved_brightness } => {
            log::info!(
                "Device {} (gen={}) connected while sleeping; keeping panel dark (saved_brightness={})",
                id,
                generation,
                saved_brightness
            );
            run_bounded_io(HID_CONNECT_INIT_TIMEOUT, worker_token, async {
                tokio::select! {
                    biased;
                    _ = device_token.cancelled() => None,
                    res = async {
                        device.set_brightness(0).await?;
                        device.clear_all_button_images().await?;
                        device.flush().await?;
                        device.sleep().await
                    } => Some(res),
                }
            })
            .await
        }
    };

    match outcome {
        BoundedOutcome::Completed(Some(Ok(()))) => Ok(true),
        BoundedOutcome::Completed(Some(Err(err))) => Err(err),
        BoundedOutcome::Completed(None) | BoundedOutcome::Cancelled => Ok(false),
        BoundedOutcome::TimedOut => {
            log::warn!(
                "Timed out initializing device {} (gen={}) after {:?}",
                id,
                generation,
                HID_CONNECT_INIT_TIMEOUT
            );
            Ok(false)
        }
    }
}

async fn execute_set_brightness(id: &str, brightness: u8, token: &CancellationToken) {
    if token.is_cancelled() {
        return;
    }

    let entry = DEVICES.read().await.get(id).cloned();
    let Some((generation, device)) = entry else {
        return;
    };
    let action = lock_state().on_set_brightness(id, generation, brightness);
    if let BrightnessUpdateAction::ApplyNow(clamped) = action {
        match run_bounded_io(
            HID_BRIGHTNESS_TIMEOUT,
            token,
            device.set_brightness(clamped),
        )
        .await
        {
            BoundedOutcome::Completed(Ok(())) | BoundedOutcome::Cancelled => {}
            BoundedOutcome::Completed(Err(err)) => {
                handle_error_with_cancel(id, generation, err, Some(token)).await;
            }
            BoundedOutcome::TimedOut => {
                log::warn!(
                    "Timed out setting brightness {} for device {} (gen={})",
                    clamped,
                    id,
                    generation
                );
            }
        }
    }
}

struct WakeInProgressGuard;

impl Drop for WakeInProgressGuard {
    fn drop(&mut self) {
        lock_state().finish_wake_batch();
    }
}

async fn execute_wake_batch(
    wake_generation: u64,
    tx: &mpsc::UnboundedSender<PowerCommand>,
    tracker: &tokio_util::task::TaskTracker,
    token: &CancellationToken,
) {
    let targets = lock_state().take_wake_batch_if_current(wake_generation, Instant::now());
    if targets.is_empty() {
        return;
    }
    let _wake_guard = WakeInProgressGuard;
    for target in targets {
        if token.is_cancelled() {
            break;
        }
        let entry = DEVICES.read().await.get(&target.id).cloned();
        let Some((current_gen, device)) = entry else {
            continue;
        };
        if current_gen != target.generation {
            continue;
        }

        log::info!(
            "Waking device {} (gen={}, target_brightness={})",
            target.id,
            target.generation,
            target.target_brightness
        );

        match run_bounded_io(
            HID_WAKE_TIMEOUT,
            token,
            wake_and_reset_device(&device, target.target_brightness),
        )
        .await
        {
            BoundedOutcome::Completed(Ok(())) => {}
            BoundedOutcome::Completed(Err(err)) => {
                handle_error_with_cancel(&target.id, target.generation, err, Some(token)).await;
                continue;
            }
            BoundedOutcome::TimedOut => {
                log::warn!(
                    "Timed out waking device {} (gen={}) after {:?}",
                    target.id,
                    target.generation,
                    HID_WAKE_TIMEOUT
                );
                handle_wake_timeout_retry(&target, tx, tracker, token).await;
                continue;
            }
            BoundedOutcome::Cancelled => break,
        }

        match run_bounded_io(
            HID_WAKE_TIMEOUT,
            token,
            device_plugin::rerender_images(target.id.clone()),
        )
        .await
        {
            BoundedOutcome::Completed(Ok(())) => {
                lock_state().on_wake_target_succeeded(&target.id, target.generation);
            }
            BoundedOutcome::Completed(Err(err)) => {
                log::warn!(
                    "Failed to rerender images for {} (gen={}) after wake: {}",
                    target.id,
                    target.generation,
                    err
                );
                handle_wake_timeout_retry(&target, tx, tracker, token).await;
            }
            BoundedOutcome::TimedOut => {
                log::warn!(
                    "Timed out rerendering images for {} (gen={}) after wake",
                    target.id,
                    target.generation
                );
                handle_wake_timeout_retry(&target, tx, tracker, token).await;
            }
            BoundedOutcome::Cancelled => break,
        }
    }
}

async fn handle_wake_timeout_retry(
    target: &WakeDeviceTarget,
    tx: &mpsc::UnboundedSender<PowerCommand>,
    tracker: &tokio_util::task::TaskTracker,
    token: &CancellationToken,
) {
    let action = lock_state().on_wake_target_timeout(
        &target.id,
        target.generation,
        target.target_brightness,
        Instant::now(),
    );
    match action {
        WakeRetryAction::Schedule(WakeDecision::Schedule {
            delay,
            wake_generation,
        }) => {
            log::info!(
                "Scheduling wake retry for {} (gen={}) in {:?}",
                target.id,
                target.generation,
                delay
            );
            schedule_delayed_wake(delay, wake_generation, tx, tracker, token);
        }
        WakeRetryAction::Schedule(_) | WakeRetryAction::Ignored => {}
        WakeRetryAction::Exhausted => {
            log::error!(
                "Wake retries exhausted for {} (gen={}); deregistering for reconnect",
                target.id,
                target.generation
            );
            deregister_and_cleanup(&target.id, target.generation, Some(token)).await;
        }
    }
}

async fn wake_and_reset_device(
    device: &Device,
    target_brightness: u8,
) -> Result<(), MirajazzError> {
    // Explicitly send CRT\0\0DIS before reset() so devices woken from HAN always re-enable
    // display output even when mirajazz's cached initialized flag is still true.
    let mut dis = vec![0x00, 0x43, 0x52, 0x54, 0x00, 0x00, 0x44, 0x49, 0x53];
    device.write_extended_data(&mut dis).await?;
    device.set_brightness(target_brightness).await?;
    device.reset().await?;
    Ok(())
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::sync::mpsc as std_mpsc;

    use tokio::sync::{mpsc, oneshot};
    use windows_sys::Win32::{
        Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM},
        System::{
            LibraryLoader::GetModuleHandleW,
            RemoteDesktop::{
                NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
                WTSUnRegisterSessionNotification,
            },
            Threading::GetCurrentThreadId,
        },
        UI::WindowsAndMessaging::{
            CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
            GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, MSG, PBT_APMRESUMEAUTOMATIC,
            PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PostMessageW, PostQuitMessage,
            PostThreadMessageW, RegisterClassExW, SetWindowLongPtrW, TranslateMessage,
            UnregisterClassW, WM_APP, WM_CLOSE, WM_DESTROY, WM_ENDSESSION, WM_NCCREATE,
            WM_POWERBROADCAST, WM_QUERYENDSESSION, WM_QUIT, WM_WTSSESSION_CHANGE, WNDCLASSEXW,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPED, WTS_SESSION_LOCK,
            WTS_SESSION_UNLOCK,
        },
    };

    use super::{
        PowerCommand, SHUTDOWN_ACK_WAIT, SUSPEND_ACK_WAIT, SleepReason, WINDOW_STOP_TIMEOUT,
        WakeSource,
    };

    const WM_APP_STOP: u32 = WM_APP + 1;

    struct DoneSignalOnDrop(Option<oneshot::Sender<()>>);

    impl Drop for DoneSignalOnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    pub struct WindowThreadHandle {
        pub(super) hwnd: isize,
        pub(super) thread_id: u32,
        done_rx: oneshot::Receiver<()>,
        join_handle: Option<std::thread::JoinHandle<()>>,
    }

    #[cfg(test)]
    impl WindowThreadHandle {
        pub(super) fn from_test_parts(
            hwnd: isize,
            thread_id: u32,
            done_rx: oneshot::Receiver<()>,
            join_handle: std::thread::JoinHandle<()>,
        ) -> Self {
            Self {
                hwnd,
                thread_id,
                done_rx,
                join_handle: Some(join_handle),
            }
        }
    }

    struct Win32Context {
        tx: mpsc::UnboundedSender<PowerCommand>,
        wts_registered: bool,
    }

    pub fn spawn_window_thread(
        tx: mpsc::UnboundedSender<PowerCommand>,
        sleep_on_lock: bool,
    ) -> Option<WindowThreadHandle> {
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<(isize, u32)>(1);
        let (done_tx, done_rx) = oneshot::channel::<()>();

        let join_handle = match std::thread::Builder::new()
            .name("power-monitor".to_string())
            .spawn(move || run_window_loop(tx, sleep_on_lock, ready_tx, done_tx))
        {
            Ok(handle) => handle,
            Err(err) => {
                log::error!("Failed to spawn Windows power monitor thread: {}", err);
                return None;
            }
        };

        match ready_rx.recv() {
            Ok((hwnd, thread_id)) if hwnd != 0 => Some(WindowThreadHandle {
                hwnd,
                thread_id,
                done_rx,
                join_handle: Some(join_handle),
            }),
            _ => {
                let _ = join_handle.join();
                None
            }
        }
    }

    pub async fn stop_window_thread(handle: WindowThreadHandle) {
        let _ = stop_window_thread_with_timeout(handle, WINDOW_STOP_TIMEOUT).await;
    }

    pub(super) async fn stop_window_thread_with_timeout(
        mut handle: WindowThreadHandle,
        timeout: std::time::Duration,
    ) -> bool {
        let hwnd = handle.hwnd as HWND;
        let thread_id = handle.thread_id;
        // SAFETY: hwnd was created on the power-monitor thread; if PostMessageW fails
        // (e.g. window already closed), fall back to PostThreadMessageW(WM_QUIT).
        unsafe {
            if hwnd.is_null() || PostMessageW(hwnd, WM_APP_STOP, 0, 0) == 0 {
                let err = if hwnd.is_null() { 0 } else { GetLastError() };
                log::warn!(
                    "PostMessageW(WM_APP_STOP) failed (hwnd_null={}, err={}); falling back to WM_QUIT",
                    hwnd.is_null(),
                    err
                );
                if thread_id != 0 && PostThreadMessageW(thread_id, WM_QUIT, 0, 0) == 0 {
                    log::warn!(
                        "PostThreadMessageW(WM_QUIT) also failed (err={})",
                        GetLastError()
                    );
                }
            }
        }

        // Wait on the oneshot completion signal instead of blocking a Tokio blocking-pool thread
        // in JoinHandle::join(). If the OS thread fails to exit in time, detach it by dropping
        // the JoinHandle so runtime shutdown can never hang waiting on blocking tasks.
        match tokio::time::timeout(timeout, &mut handle.done_rx).await {
            Ok(_) => {
                if let Some(join_handle) = handle.join_handle.take() {
                    let _ = join_handle.join();
                }
                true
            }
            Err(_) => {
                log::warn!(
                    "Timed out after {:?} waiting for Windows power monitor thread to exit; detaching thread",
                    timeout
                );
                drop(handle.join_handle.take());
                false
            }
        }
    }

    fn utf16_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn run_window_loop(
        tx: mpsc::UnboundedSender<PowerCommand>,
        sleep_on_lock: bool,
        ready_tx: std_mpsc::SyncSender<(isize, u32)>,
        done_tx: oneshot::Sender<()>,
    ) {
        let _done_signal = DoneSignalOnDrop(Some(done_tx));
        // SAFETY: All Win32 pointers live for the duration of this thread or are transferred
        // cleanly to GWLP_USERDATA and freed on WM_DESTROY.
        unsafe {
            let thread_id = GetCurrentThreadId();
            let class_name = utf16_z(&format!("OpenDeckStreamDock293PowerMonitor_{}", thread_id));
            let window_name = utf16_z("StreamDock293PowerMonitor");
            let hinstance = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinstance,
                lpszClassName: class_name.as_ptr(),
                ..Default::default()
            };

            if RegisterClassExW(&wc) == 0 {
                log::warn!("RegisterClassExW for power monitor returned 0");
            }

            let ctx = Box::new(Win32Context {
                tx,
                wts_registered: false,
            });
            let ctx_ptr = Box::into_raw(ctx);

            // A hidden top-level overlapped window (NOT HWND_MESSAGE) is required so Windows
            // delivers broadcast power and end-session messages (WM_POWERBROADCAST / WM_QUERYENDSESSION).
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name.as_ptr(),
                window_name.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                ctx_ptr as *const core::ffi::c_void,
            );

            if hwnd.is_null() {
                log::error!("CreateWindowExW failed for Windows power monitor");
                drop(Box::from_raw(ctx_ptr));
                let _ = UnregisterClassW(class_name.as_ptr(), hinstance);
                let _ = ready_tx.send((0, thread_id));
                return;
            }

            if sleep_on_lock {
                let registered = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) != 0;
                if registered {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Win32Context;
                    if !ptr.is_null() {
                        (*ptr).wts_registered = true;
                    }
                    log::info!("Windows session lock/unlock monitor registered");
                } else {
                    log::warn!("WTSRegisterSessionNotification failed; lock-screen sleep disabled");
                }
            } else {
                log::info!("Lock-screen sleep disabled by STREAMDOCK293_SLEEP_ON_LOCK");
            }

            let _ = ready_tx.send((hwnd as isize, thread_id));

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            // If exited via WM_QUIT fallback before WM_DESTROY ran, destroy window now so
            // GWLP_USERDATA and WTS registration are still released cleanly.
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(class_name.as_ptr(), hinstance);
        }
    }

    fn send_sleep_and_wait(
        tx: &mpsc::UnboundedSender<PowerCommand>,
        reason: SleepReason,
        timeout: std::time::Duration,
    ) {
        let (ack_tx, ack_rx) = std_mpsc::sync_channel::<()>(1);
        if tx
            .send(PowerCommand::EnterSleep {
                reason,
                ack: Some(ack_tx),
            })
            .is_ok()
        {
            let _ = ack_rx.recv_timeout(timeout);
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_NCCREATE => {
                // SAFETY: lparam points to CREATESTRUCTW during WM_NCCREATE.
                unsafe {
                    let cs = lparam as *const CREATESTRUCTW;
                    if !cs.is_null() {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
                    }
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_APP_STOP | WM_CLOSE => {
                // SAFETY: Destroying our own hidden window on its owning thread.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                // SAFETY: Recover and drop the Win32Context stored in GWLP_USERDATA once.
                unsafe {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Win32Context;
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    if !ptr.is_null() {
                        let ctx = Box::from_raw(ptr);
                        if ctx.wts_registered {
                            let _ = WTSUnRegisterSessionNotification(hwnd);
                        }
                        drop(ctx);
                    }
                    PostQuitMessage(0);
                }
                0
            }
            WM_POWERBROADCAST => {
                // SAFETY: Win32Context outlives message processing until WM_DESTROY.
                let ctx = unsafe {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Win32Context;
                    if ptr.is_null() { None } else { Some(&*ptr) }
                };
                if let Some(ctx) = ctx {
                    match wparam as u32 {
                        PBT_APMSUSPEND => {
                            log::info!("Windows PBT_APMSUSPEND received");
                            send_sleep_and_wait(&ctx.tx, SleepReason::Suspend, SUSPEND_ACK_WAIT);
                            return 1;
                        }
                        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                            log::info!("Windows power resume received (event={})", wparam);
                            let _ = ctx.tx.send(PowerCommand::WakeSignal {
                                source: WakeSource::PowerResume,
                            });
                            return 1;
                        }
                        _ => {}
                    }
                }
                // SAFETY: Standard Win32 default fallback.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_QUERYENDSESSION => {
                // SAFETY: Win32Context outlives message processing until WM_DESTROY.
                let ctx = unsafe {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Win32Context;
                    if ptr.is_null() { None } else { Some(&*ptr) }
                };
                if let Some(ctx) = ctx {
                    log::info!("Windows WM_QUERYENDSESSION received");
                    send_sleep_and_wait(&ctx.tx, SleepReason::Shutdown, SHUTDOWN_ACK_WAIT);
                }
                1
            }
            WM_ENDSESSION => {
                // SAFETY: Win32Context outlives message processing until WM_DESTROY.
                let ctx = unsafe {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Win32Context;
                    if ptr.is_null() { None } else { Some(&*ptr) }
                };
                if let Some(ctx) = ctx {
                    if wparam != 0 {
                        log::info!("Windows WM_ENDSESSION (ending=true) received");
                        send_sleep_and_wait(&ctx.tx, SleepReason::Shutdown, SHUTDOWN_ACK_WAIT);
                    } else {
                        log::info!("Windows WM_ENDSESSION (ending=false) received");
                        let _ = ctx.tx.send(PowerCommand::ShutdownCancelled);
                    }
                }
                0
            }
            WM_WTSSESSION_CHANGE => {
                // SAFETY: Win32Context outlives message processing until WM_DESTROY.
                let ctx = unsafe {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Win32Context;
                    if ptr.is_null() { None } else { Some(&*ptr) }
                };
                if let Some(ctx) = ctx {
                    match wparam as u32 {
                        WTS_SESSION_LOCK => {
                            log::info!("Windows session locked");
                            let _ = ctx.tx.send(PowerCommand::EnterSleep {
                                reason: SleepReason::Lock,
                                ack: None,
                            });
                            return 0;
                        }
                        WTS_SESSION_UNLOCK => {
                            log::info!("Windows session unlocked");
                            let _ = ctx.tx.send(PowerCommand::WakeSignal {
                                source: WakeSource::SessionUnlock,
                            });
                            return 0;
                        }
                        _ => {}
                    }
                }
                // SAFETY: Standard Win32 default fallback.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            // SAFETY: Standard Win32 default fallback.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brightness_saved_before_sleep_and_restored_on_wake() {
        let t0 = Instant::now();
        let mut sm = PowerStateMachine::new(true);
        sm.on_device_connected("dev1", 1, DEFAULT_BRIGHTNESS, t0);

        assert_eq!(
            sm.on_set_brightness("dev1", 1, 75),
            BrightnessUpdateAction::ApplyNow(75)
        );

        let targets = sm.on_enter_sleep(SleepReason::Suspend);
        assert_eq!(
            targets,
            vec![SleepDeviceTarget {
                id: "dev1".to_string(),
                generation: 1,
                saved_brightness: 75,
            }]
        );
        assert!(sm.is_sleeping());

        // Host idle/lock brightness=0 arriving while asleep must not clobber saved brightness
        assert_eq!(
            sm.on_set_brightness("dev1", 1, 0),
            BrightnessUpdateAction::IgnoreWhileSleeping
        );

        let t1 = t0 + Duration::from_secs(60);
        let decision = sm.on_wake_signal(WakeSource::PowerResume, t1);
        let WakeDecision::Schedule {
            delay,
            wake_generation,
        } = decision
        else {
            panic!("expected Schedule, got {:?}", decision);
        };
        assert_eq!(delay, RESUME_SETTLE_DELAY);

        let wake_targets = sm.take_wake_batch_if_current(wake_generation, t1 + delay);
        assert_eq!(
            wake_targets,
            vec![WakeDeviceTarget {
                id: "dev1".to_string(),
                generation: 1,
                target_brightness: 75,
            }]
        );
        assert!(!sm.is_sleeping());
    }

    #[test]
    fn nonzero_brightness_update_while_sleeping_becomes_wake_target() {
        let t0 = Instant::now();
        let mut sm = PowerStateMachine::new(true);
        sm.on_device_connected("dev1", 1, 40, t0);
        sm.on_enter_sleep(SleepReason::Lock);

        assert_eq!(
            sm.on_set_brightness("dev1", 1, 88),
            BrightnessUpdateAction::DeferUntilWake
        );

        let decision = sm.on_wake_signal(WakeSource::SessionUnlock, t0 + Duration::from_secs(5));
        let WakeDecision::Schedule {
            delay,
            wake_generation,
        } = decision
        else {
            panic!("expected Schedule");
        };
        assert_eq!(delay, Duration::ZERO);

        let targets = sm.take_wake_batch_if_current(wake_generation, t0 + Duration::from_secs(5));
        assert_eq!(targets[0].target_brightness, 88);
    }

    #[test]
    fn wake_burst_dedupe_and_debounce() {
        let t0 = Instant::now();
        let mut sm = PowerStateMachine::new(true);
        sm.on_device_connected("dev1", 1, 50, t0);
        sm.on_enter_sleep(SleepReason::Suspend);

        let t1 = t0 + Duration::from_secs(30);
        let d1 = sm.on_wake_signal(WakeSource::PowerResume, t1);
        let WakeDecision::Schedule {
            wake_generation,
            delay,
        } = d1
        else {
            panic!("expected Schedule");
        };

        // Second PBT_APMRESUMESUSPEND, OpenAction systemDidWakeUp, and early HeartbeatGap coalesce
        assert_eq!(
            sm.on_wake_signal(WakeSource::PowerResume, t1 + Duration::from_millis(5)),
            WakeDecision::Coalesced
        );
        assert_eq!(
            sm.on_wake_signal(WakeSource::OpenAction, t1 + Duration::from_millis(25)),
            WakeDecision::Coalesced
        );
        assert_eq!(
            sm.on_wake_signal(WakeSource::HeartbeatGap, t1 + Duration::from_millis(50)),
            WakeDecision::Coalesced
        );

        let batch = sm.take_wake_batch_if_current(wake_generation, t1 + delay);
        assert_eq!(batch.len(), 1);

        // Late OpenAction and 8s keepalive HeartbeatGap after wake completes are debounced
        assert_eq!(
            sm.on_wake_signal(WakeSource::OpenAction, t1 + Duration::from_secs(2)),
            WakeDecision::Debounced
        );
        assert_eq!(
            sm.on_wake_signal(WakeSource::HeartbeatGap, t1 + Duration::from_secs(8)),
            WakeDecision::Debounced
        );
    }

    #[test]
    fn heartbeat_gap_triggers_wake_when_no_recent_wake_occurred() {
        let t0 = Instant::now();
        let mut sm = PowerStateMachine::new(true);
        sm.on_device_connected("dev1", 1, 55, t0);

        let decision = sm.on_wake_signal(WakeSource::HeartbeatGap, t0 + Duration::from_secs(30));
        let WakeDecision::Schedule {
            delay,
            wake_generation,
        } = decision
        else {
            panic!("expected Schedule, got {:?}", decision);
        };
        assert_eq!(delay, RESUME_SETTLE_DELAY);

        let batch = sm.take_wake_batch_if_current(wake_generation, t0 + Duration::from_secs(31));
        assert_eq!(
            batch,
            vec![WakeDeviceTarget {
                id: "dev1".to_string(),
                generation: 1,
                target_brightness: 55,
            }]
        );
    }

    #[test]
    fn lock_plus_suspend_stays_asleep_on_resume_until_unlock() {
        let t0 = Instant::now();
        let mut sm = PowerStateMachine::new(true);
        sm.on_device_connected("dev1", 1, 65, t0);

        assert_eq!(sm.on_enter_sleep(SleepReason::Lock).len(), 1);
        // Suspend while already locked is idempotent (no duplicate sleep command)
        assert!(sm.on_enter_sleep(SleepReason::Suspend).is_empty());

        // Resume while still locked must keep screen dark
        let t_resume = t0 + Duration::from_secs(120);
        assert_eq!(
            sm.on_wake_signal(WakeSource::PowerResume, t_resume),
            WakeDecision::StayAsleep
        );
        assert_eq!(
            sm.on_wake_signal(WakeSource::OpenAction, t_resume + Duration::from_millis(20)),
            WakeDecision::StayAsleep
        );
        assert!(sm.is_sleeping());

        // Unlock 200ms after resume waits only remaining 550ms settle delay
        let t_unlock = t_resume + Duration::from_millis(200);
        let d = sm.on_wake_signal(WakeSource::SessionUnlock, t_unlock);
        let WakeDecision::Schedule {
            delay,
            wake_generation,
        } = d
        else {
            panic!("expected Schedule, got {:?}", d);
        };
        assert_eq!(delay, Duration::from_millis(550));

        let targets = sm.take_wake_batch_if_current(wake_generation, t_unlock + delay);
        assert_eq!(targets[0].target_brightness, 65);
        assert!(!sm.is_sleeping());
    }

    #[test]
    fn sleep_on_lock_disabled_ignores_lock_and_unlock() {
        let t0 = Instant::now();
        let mut sm = PowerStateMachine::new(false);
        sm.on_device_connected("dev1", 1, 50, t0);

        assert!(sm.on_enter_sleep(SleepReason::Lock).is_empty());
        assert!(!sm.is_sleeping());
        assert_eq!(
            sm.on_wake_signal(WakeSource::SessionUnlock, t0 + Duration::from_secs(5)),
            WakeDecision::NoOp
        );
    }

    #[test]
    fn generation_guard_protects_cleanup_and_reconnect_during_wake_settle() {
        let t0 = Instant::now();
        let mut sm = PowerStateMachine::new(true);
        sm.on_device_connected("dev1", 2, 70, t0);

        // Stale gen=1 removal must not remove gen=2
        sm.on_device_removed("dev1", 1);
        assert_eq!(sm.on_enter_sleep(SleepReason::Suspend).len(), 1);

        // Resume triggers settle window
        let t_resume = t0 + Duration::from_secs(10);
        let WakeDecision::Schedule {
            wake_generation, ..
        } = sm.on_wake_signal(WakeSource::PowerResume, t_resume)
        else {
            panic!("expected Schedule");
        };

        // Re-suspend before settle finishes supersedes wake_generation
        sm.on_enter_sleep(SleepReason::Suspend);
        assert!(
            sm.take_wake_batch_if_current(wake_generation, t_resume + RESUME_SETTLE_DELAY)
                .is_empty()
        );

        // New resume, and device disconnects & reconnects as gen=3 during settle delay
        let t_resume2 = t_resume + Duration::from_secs(20);
        let WakeDecision::Schedule {
            wake_generation: wg2,
            ..
        } = sm.on_wake_signal(WakeSource::PowerResume, t_resume2)
        else {
            panic!("expected Schedule");
        };
        sm.on_device_removed("dev1", 2);
        sm.on_device_connected(
            "dev1",
            3,
            DEFAULT_BRIGHTNESS,
            t_resume2 + Duration::from_millis(200),
        );

        // Brand-new gen=3 connected after resume must NOT be reset again
        let batch = sm.take_wake_batch_if_current(wg2, t_resume2 + RESUME_SETTLE_DELAY);
        assert!(batch.is_empty());
    }

    #[test]
    fn shutdown_dedupes_and_recovers_if_cancelled() {
        let t0 = Instant::now();
        let mut sm = PowerStateMachine::new(true);
        sm.on_device_connected("dev1", 1, 80, t0);

        // WM_QUERYENDSESSION sleeps device
        assert_eq!(sm.on_enter_sleep(SleepReason::Shutdown).len(), 1);
        // WM_ENDSESSION(TRUE) right after is deduplicated
        assert!(sm.on_enter_sleep(SleepReason::Shutdown).is_empty());

        // WM_ENDSESSION(FALSE) cancels shutdown and restores brightness=80
        let d = sm.on_shutdown_cancelled(t0 + Duration::from_millis(100));
        let WakeDecision::Schedule {
            delay,
            wake_generation,
        } = d
        else {
            panic!("expected Schedule");
        };
        assert_eq!(delay, Duration::ZERO);

        let targets =
            sm.take_wake_batch_if_current(wake_generation, t0 + Duration::from_millis(100));
        assert_eq!(targets[0].target_brightness, 80);
        assert!(!sm.is_sleeping());
    }

    #[test]
    fn device_connected_while_locked_starts_asleep_and_wakes_on_unlock() {
        let t0 = Instant::now();
        let mut sm = PowerStateMachine::new(true);

        // Lock happens before device hotplugs
        assert!(sm.on_enter_sleep(SleepReason::Lock).is_empty());
        assert!(sm.is_sleeping());

        assert_eq!(
            sm.on_device_connected("dev1", 1, DEFAULT_BRIGHTNESS, t0 + Duration::from_secs(2)),
            ConnectInitAction::Asleep {
                saved_brightness: DEFAULT_BRIGHTNESS,
            }
        );
        assert!(sm.is_sleeping());
        assert!(sm.is_keepalive_suppressed());

        // Unlock must wake the hotplugged device and restore brightness
        let d = sm.on_wake_signal(WakeSource::SessionUnlock, t0 + Duration::from_secs(5));
        let WakeDecision::Schedule {
            delay,
            wake_generation,
        } = d
        else {
            panic!("expected Schedule, got {:?}", d);
        };
        assert_eq!(delay, Duration::ZERO);

        let batch = sm.take_wake_batch_if_current(wake_generation, t0 + Duration::from_secs(5));
        assert_eq!(
            batch,
            vec![WakeDeviceTarget {
                id: "dev1".to_string(),
                generation: 1,
                target_brightness: DEFAULT_BRIGHTNESS,
            }]
        );
        // Keepalive remains suppressed while wake batch is actively executing
        assert!(sm.is_keepalive_suppressed());
        sm.finish_wake_batch();
        assert!(!sm.is_keepalive_suppressed());
    }

    #[test]
    fn keepalive_suppressed_while_wake_pending_and_executing() {
        let t0 = Instant::now();
        let mut sm = PowerStateMachine::new(true);
        assert_eq!(
            sm.on_device_connected("dev1", 1, 60, t0),
            ConnectInitAction::Awake { brightness: 60 }
        );
        assert!(!sm.is_keepalive_suppressed());

        let WakeDecision::Schedule {
            wake_generation, ..
        } = sm.on_wake_signal(WakeSource::HeartbeatGap, t0 + Duration::from_secs(30))
        else {
            panic!("expected Schedule");
        };
        assert!(sm.is_keepalive_suppressed());

        let batch = sm.take_wake_batch_if_current(wake_generation, t0 + Duration::from_secs(31));
        assert_eq!(batch.len(), 1);
        assert!(sm.is_keepalive_suppressed());

        sm.finish_wake_batch();
        assert!(!sm.is_keepalive_suppressed());
    }

    #[test]
    fn wake_timeout_requeues_until_success_or_exhausted() {
        let t0 = Instant::now();
        let mut sm = PowerStateMachine::new(true);
        sm.on_device_connected("dev1", 1, 72, t0);
        sm.on_enter_sleep(SleepReason::Suspend);

        let t1 = t0 + Duration::from_secs(10);
        let WakeDecision::Schedule {
            wake_generation: wg1,
            delay,
        } = sm.on_wake_signal(WakeSource::PowerResume, t1)
        else {
            panic!("expected Schedule");
        };

        let batch1 = sm.take_wake_batch_if_current(wg1, t1 + delay);
        assert_eq!(batch1.len(), 1);
        assert_eq!(batch1[0].target_brightness, 72);

        // First wake times out -> must restore sleeping/saved brightness and schedule retry
        let t_retry1 = t1 + delay + HID_WAKE_TIMEOUT;
        let WakeRetryAction::Schedule(WakeDecision::Schedule {
            delay: r_delay,
            wake_generation: wg2,
        }) = sm.on_wake_target_timeout("dev1", 1, 72, t_retry1)
        else {
            panic!("expected Schedule retry");
        };
        assert_eq!(r_delay, WAKE_RETRY_DELAY);
        assert!(sm.is_sleeping());
        assert!(sm.is_keepalive_suppressed());
        sm.finish_wake_batch();
        assert!(sm.is_keepalive_suppressed());

        // Second attempt runs and succeeds
        let batch2 = sm.take_wake_batch_if_current(wg2, t_retry1 + r_delay);
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2[0].target_brightness, 72);
        sm.on_wake_target_succeeded("dev1", 1);
        sm.finish_wake_batch();
        assert!(!sm.is_sleeping());
        assert!(!sm.is_keepalive_suppressed());

        // Exhausting MAX_WAKE_RETRIES triggers Exhausted for reconnect cleanup
        let mut t = t_retry1 + Duration::from_secs(5);
        for attempt in 0..MAX_WAKE_RETRIES {
            let act = sm.on_wake_target_timeout("dev1", 1, 72, t);
            let WakeRetryAction::Schedule(WakeDecision::Schedule {
                wake_generation: wg,
                ..
            }) = act
            else {
                panic!("attempt {} expected Schedule, got {:?}", attempt, act);
            };
            let b = sm.take_wake_batch_if_current(wg, t + WAKE_RETRY_DELAY);
            assert_eq!(b.len(), 1);
            sm.finish_wake_batch();
            t += WAKE_RETRY_DELAY + HID_WAKE_TIMEOUT;
        }
        assert_eq!(
            sm.on_wake_target_timeout("dev1", 1, 72, t),
            WakeRetryAction::Exhausted
        );
    }

    #[tokio::test]
    async fn bounded_io_cancels_hung_future_so_tracker_exits_promptly() {
        let tracker = tokio_util::task::TaskTracker::new();
        let token = CancellationToken::new();
        let task_token = token.clone();

        tracker.spawn(async move {
            let outcome = run_bounded_io(
                Duration::from_secs(60),
                &task_token,
                std::future::pending::<()>(),
            )
            .await;
            assert_eq!(outcome, BoundedOutcome::Cancelled);
        });
        tracker.close();

        tokio::time::sleep(Duration::from_millis(20)).await;
        token.cancel();

        tokio::time::timeout(Duration::from_millis(500), tracker.wait())
            .await
            .expect("tracker.wait() must return promptly after cancellation");
    }

    #[tokio::test]
    async fn bounded_io_times_out_hung_device_without_blocking_next_device() {
        let token = CancellationToken::new();

        let first = run_bounded_io(
            Duration::from_millis(30),
            &token,
            std::future::pending::<u8>(),
        )
        .await;
        assert_eq!(first, BoundedOutcome::TimedOut);

        let second = run_bounded_io(Duration::from_millis(200), &token, async { 42u8 }).await;
        assert_eq!(second, BoundedOutcome::Completed(42));
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_hidden_window_starts_and_stops_cleanly() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let handle = win32::spawn_window_thread(tx, true).expect("window thread should start");
        win32::stop_window_thread(handle).await;
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn windows_stop_window_thread_recovers_when_postmessage_fails() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut handle = win32::spawn_window_thread(tx, true).expect("window thread should start");
        // Use an invalid non-null HWND so PostMessageW fails with ERROR_INVALID_WINDOW_HANDLE
        // and exercises the WM_QUIT thread-message fallback.
        handle.hwnd = 1;
        win32::stop_window_thread(handle).await;
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_stop_window_thread_timeout_detaches_without_blocking_runtime_drop() {
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let stuck_thread = std::thread::spawn(move || {
            // Simulate a wedged thread that ignores messages until process exit.
            let _ = release_rx.recv();
            let _ = done_tx.send(());
        });

        let handle = win32::WindowThreadHandle::from_test_parts(0, 0, done_rx, stuck_thread);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .expect("build runtime");

        let started = Instant::now();
        let joined_cleanly = rt.block_on(win32::stop_window_thread_with_timeout(
            handle,
            Duration::from_millis(50),
        ));
        assert!(!joined_cleanly);

        // Dropping the Tokio runtime must return immediately even while the detached OS thread
        // is still parked (proving no Tokio blocking-pool thread is wedged on join()).
        drop(rt);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "runtime drop must not hang when window thread fails to exit"
        );

        let _ = release_tx.send(());
    }
}
