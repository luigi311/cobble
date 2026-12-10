//! High-level Pebble connection: lifecycle, pairing, endpoint dispatch, AppMessage API.
//!
//! `Pebble` owns:
//!   * a bluer GATT *client* connection used for the fed9 pairing/connectivity
//!     handshake, and
//!   * an automatically selected reverse-v2 GATT client or forward GATT server.
//!
//! Pairing: `connect()` handles first-time bonding. It registers a temporary
//! auto-accept bluer agent, writes 0x09 to the pairing-trigger characteristic
//! so the WATCH initiates bonding (confirm on the watch screen), falls back to
//! host-initiated pair() if the watch stays quiet, and on failure removes the
//! stale BlueZ bond and retries once from scratch.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Local;
use tokio::{
    sync::{Mutex as AsyncMutex, oneshot, watch},
    time::timeout,
};
use tracing::{debug, warn};

use crate::{
    endpoints::{
        Endpoint,
        app_fetch::{build_app_fetch_busy, build_app_fetch_invalid_uuid, build_app_fetch_start},
        app_message::{AppMessageValue, build_app_message_push},
        app_run_state::{AppRunStateCmd, build_app_run_state},
        blob_db::{
            BlobDB2Incoming, BlobDBId, BlobDBStatus, NotificationCategory, WeatherType,
            build_blobdb_delete, build_blobdb_insert, build_blobdb2_mark_all_dirty,
            build_notification, build_preference_insert,
        },
        datalog::build_report_sessions,
        health::{build_activate_health_blob, build_health_sync_request, build_hrm_blob},
        music::{
            MusicPlaybackState, MusicRepeat, MusicShuffle, build_update_current_track,
            build_update_play_state, build_update_player_info, build_update_volume,
        },
        pebble_pack,
        phone_control::{build_call_end, build_call_start, build_incoming_call, build_missed_call},
        put_bytes::{
            PutBytesObjectType, PutBytesResponse, build_abort, build_app_init, build_commit,
            build_install, build_put, calculate_crc32,
        },
        reset::{ResetCommand, build_reset},
        screenshot::{build_screenshot_request, decode_to_rgba},
        system::{
            WatchColorInfo, WatchVersionInfo, build_watch_color_request,
            build_watch_version_request,
        },
        time::build_set_utc,
    },
    error::PebbleError,
    pbw::{PbwBundle, PbwInfo},
};

mod connection;
mod dispatch;
mod firmware;
mod inner;
mod language;
mod lifecycle;
mod weather;

use dispatch::rand_u16;
pub use inner::{
    AckHandler, AppFetchHandler, AppMessageHandler, AppRunStateHandler, BatteryHandler,
    HealthDataHandler, MusicActionHandler, NackHandler, PhoneActionHandler, Screenshot,
    WatchPrefHandler,
};
pub(crate) use inner::{PebbleInner, RawScreenshot, ScreenshotAccumulator};

/// How long the watch may take to answer an ordinary PutBytes command.
const PUT_BYTES_TIMEOUT: Duration = Duration::from_secs(20);

pub struct Pebble {
    pub address: String,
    pub adapter_name: String,
    inner: Arc<Mutex<PebbleInner>>,
    connected_tx: Arc<watch::Sender<bool>>,
    connected_rx: watch::Receiver<bool>,
    app_message_operation: Arc<AsyncMutex<()>>,
    preference_operation: Arc<AsyncMutex<()>>,
    install_operation: Arc<AsyncMutex<()>>,
    language_operation: Arc<AsyncMutex<()>>,
    weather_operation: Arc<AsyncMutex<()>>,
    lifecycle: Arc<lifecycle::ConnectionLifecycle>,
    cancel_epoch: std::sync::atomic::AtomicU64,
}

/// Confirmed byte-level progress for a PBW or firmware installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallProgress {
    /// Payload bytes acknowledged by the watch across all objects.
    pub transferred_bytes: u32,
    /// Total payload bytes to transfer.
    pub total_bytes: u32,
}

/// Payload bytes sent per PutBytes command.
const PUT_CHUNK_SIZE: usize = 2000;

fn initial_install_progress(bundle: &PbwBundle) -> Result<InstallProgress, PebbleError> {
    let total_bytes = std::iter::once(bundle.executable.len())
        .chain(bundle.resources.iter().map(Vec::len))
        .chain(bundle.worker.iter().map(Vec::len))
        .try_fold(0_u32, |total, blob| {
            let size = u32::try_from(blob)
                .map_err(|_| PebbleError::Other("PBW object exceeds PutBytes size limit".into()))?;
            total
                .checked_add(size)
                .ok_or_else(|| PebbleError::Other("PBW payload exceeds progress size limit".into()))
        })?;
    Ok(InstallProgress {
        transferred_bytes: 0,
        total_bytes,
    })
}

struct AppFetchPendingGuard {
    inner: Arc<Mutex<PebbleInner>>,
    uuid: uuid::Uuid,
}

impl Drop for AppFetchPendingGuard {
    fn drop(&mut self) {
        self.inner
            .lock()
            .unwrap()
            .app_fetch_pending
            .remove(&self.uuid);
    }
}

struct PutBytesPendingGuard {
    inner: Arc<Mutex<PebbleInner>>,
}

impl Drop for PutBytesPendingGuard {
    fn drop(&mut self) {
        self.inner.lock().unwrap().put_bytes_pending.take();
    }
}

struct BlobDbPendingGuard {
    inner: Arc<Mutex<PebbleInner>>,
    token: u16,
}

impl Drop for BlobDbPendingGuard {
    fn drop(&mut self) {
        self.inner
            .lock()
            .unwrap()
            .blobdb_pending
            .remove(&self.token);
    }
}

struct PutBytesSessionGuard<'a> {
    pebble: &'a Pebble,
    cookie: u32,
    finished: bool,
}

impl Drop for PutBytesSessionGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self
                .pebble
                .send_pebble(Endpoint::PutBytes, &build_abort(self.cookie));
        }
    }
}

#[cfg(test)]
mod connection_state_tests {
    use super::*;

    #[tokio::test]
    async fn stale_connected_notification_is_not_a_disconnect() {
        let (tx, rx) = watch::channel(false);
        tx.send(true).unwrap();
        let mut cloned = rx.clone();
        let mut waiting = Box::pin(wait_for_disconnected(&mut cloned));

        assert!(
            timeout(Duration::from_millis(10), &mut waiting)
                .await
                .is_err()
        );
        tx.send(false).unwrap();
        assert!(
            timeout(Duration::from_millis(100), &mut waiting)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn closed_connection_channel_is_a_disconnect() {
        let (tx, mut rx) = watch::channel(true);
        drop(tx);
        assert!(
            timeout(Duration::from_millis(100), wait_for_disconnected(&mut rx))
                .await
                .is_ok()
        );
    }

    #[test]
    fn cancellation_guards_remove_pending_protocol_waiters() {
        let inner = Arc::new(Mutex::new(PebbleInner::new()));
        let uuid = uuid::Uuid::new_v4();

        let (fetch_sender, _fetch_receiver) = oneshot::channel();
        inner
            .lock()
            .unwrap()
            .app_fetch_pending
            .insert(uuid, fetch_sender);
        drop(AppFetchPendingGuard {
            inner: Arc::clone(&inner),
            uuid,
        });
        assert!(!inner.lock().unwrap().app_fetch_pending.contains_key(&uuid));

        let (put_sender, _put_receiver) = oneshot::channel::<PutBytesResponse>();
        inner.lock().unwrap().put_bytes_pending = Some(put_sender);
        drop(PutBytesPendingGuard {
            inner: Arc::clone(&inner),
        });
        assert!(inner.lock().unwrap().put_bytes_pending.is_none());

        let token = 27;
        let (blob_sender, _blob_receiver) = oneshot::channel::<BlobDBStatus>();
        inner
            .lock()
            .unwrap()
            .blobdb_pending
            .insert(token, blob_sender);
        drop(BlobDbPendingGuard {
            inner: Arc::clone(&inner),
            token,
        });
        assert!(!inner.lock().unwrap().blobdb_pending.contains_key(&token));
    }

    #[tokio::test]
    async fn app_message_sends_wait_for_the_active_delivery() {
        let pebble = Arc::new(Pebble::new("00:00:00:00:00:00", "hci0"));
        pebble.connected_tx.send(true).unwrap();
        let sending_pebble = Arc::clone(&pebble);
        let active_delivery = pebble.app_message_operation.lock().await;
        let mut send = tokio::spawn(async move {
            sending_pebble
                .send_app_message(
                    "01234567-89ab-cdef-0123-456789abcdef",
                    HashMap::new(),
                    false,
                    0.1,
                )
                .await
        });

        assert!(timeout(Duration::from_millis(10), &mut send).await.is_err());
        drop(active_delivery);
        assert!(
            timeout(Duration::from_secs(1), send)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceWriteConfirmation {
    /// The watch accepted the BlobDB write; legacy watches cannot be refreshed.
    Accepted,
    /// The watch accepted the write and returned the exact bytes during readback.
    ReadBack,
}

async fn wait_for_disconnected(rx: &mut watch::Receiver<bool>) {
    loop {
        if !*rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

impl Pebble {
    pub fn new(address: &str, adapter: &str) -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            address: address.to_string(),
            adapter_name: adapter.to_string(),
            inner: Arc::new(Mutex::new(PebbleInner::new())),
            connected_tx: Arc::new(tx),
            connected_rx: rx,
            app_message_operation: Arc::new(AsyncMutex::new(())),
            preference_operation: Arc::new(AsyncMutex::new(())),
            install_operation: Arc::new(AsyncMutex::new(())),
            language_operation: Arc::new(AsyncMutex::new(())),
            weather_operation: Arc::new(AsyncMutex::new(())),
            lifecycle: lifecycle::ConnectionLifecycle::shared(adapter, address),
            cancel_epoch: std::sync::atomic::AtomicU64::new(0),
        }
    }

    // ---- handler registration ----

    pub fn on_app_message(&self, handler: AppMessageHandler) {
        self.inner
            .lock()
            .unwrap()
            .app_message_handlers
            .push(handler);
    }

    pub fn on_ack(&self, handler: AckHandler) {
        self.inner.lock().unwrap().ack_handlers.push(handler);
    }

    pub fn on_nack(&self, handler: NackHandler) {
        self.inner.lock().unwrap().nack_handlers.push(handler);
    }

    pub fn on_health(&self, handler: HealthDataHandler) {
        self.inner.lock().unwrap().health_handlers.push(handler);
    }

    /// Register a handler called with the watch battery percentage (0–100)
    /// whenever it changes (and once with the initial value on connect).
    pub fn on_battery(&self, handler: BatteryHandler) {
        self.inner.lock().unwrap().battery_handlers.push(handler);
    }

    /// The latest known watch battery percentage (0–100), or `None` if not yet read.
    pub fn battery_level(&self) -> Option<u8> {
        self.inner.lock().unwrap().battery_level
    }

    /// Register a handler called when an app opens/closes on the watch:
    /// `(app_uuid, running)` where `running` is true on launch, false on exit.
    pub fn on_app_run_state(&self, handler: AppRunStateHandler) {
        self.inner
            .lock()
            .unwrap()
            .app_run_state_handlers
            .push(handler);
    }

    /// Register a handler for AppFetch requests that are not part of the
    /// currently executing foreground PBW installation.
    pub fn on_app_fetch(&self, handler: AppFetchHandler) {
        self.inner.lock().unwrap().app_fetch_handlers.push(handler);
    }

    /// Register a handler called with each media-control action the watch sends
    /// (play/pause/next/volume/get-current-track).
    pub fn on_music_action(&self, handler: MusicActionHandler) {
        self.inner
            .lock()
            .unwrap()
            .music_action_handlers
            .push(handler);
    }

    /// Register a handler called when the watch sends a phone control action
    /// (answer / hangup).
    pub fn on_phone_action(&self, handler: PhoneActionHandler) {
        self.inner
            .lock()
            .unwrap()
            .phone_action_handlers
            .push(handler);
    }

    pub fn on_watch_pref(&self, handler: WatchPrefHandler) {
        self.inner.lock().unwrap().watch_pref_handlers.push(handler);
    }

    // ---- liveness ----

    pub fn is_connected(&self) -> bool {
        *self.connected_rx.borrow()
    }

    pub async fn wait_disconnected(&self) {
        let mut rx = self.connected_rx.clone();
        wait_for_disconnected(&mut rx).await;
    }

    // ---- connect / disconnect ----

    /// Cancel startup, fail pending requests, and await transport and physical link teardown.
    pub async fn disconnect(&self) {
        self.cancel_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(done) = self.clear_connection()
            && let Err(error) = done.wait().await
        {
            warn!("connection teardown failed: {error}");
        }
    }

    fn clear_connection(&self) -> Option<crate::transport::lifecycle::Completion> {
        Self::clear_connection_for(&self.inner, &self.connected_tx, &self.lifecycle, None)
    }

    /// Clear a matching session and enqueue owned teardown after all issued BLE requests.
    /// Fail protocol waiters immediately; stale monitors leave newer sessions untouched.
    fn clear_connection_for(
        state: &Arc<Mutex<PebbleInner>>,
        connected: &tokio::sync::watch::Sender<bool>,
        lifecycle: &Arc<lifecycle::ConnectionLifecycle>,
        expected: Option<u64>,
    ) -> Option<crate::transport::lifecycle::Completion> {
        let (done, pending, handlers) = {
            let mut inner = state.lock().unwrap();
            if expected.is_some_and(|expected| inner.connection_id != expected) {
                return None;
            }
            inner.connection_id = inner.connection_id.wrapping_add(1);
            let _ = connected.send(false);
            let transport = inner.transport.take();
            if let Some(transport) = &transport {
                transport.stop();
            }
            let subscriptions = std::mem::take(&mut inner.subscriptions);
            for subscription in &subscriptions {
                subscription.stop();
            }
            let tasks = std::mem::take(&mut inner.connection_tasks);
            for task in &tasks {
                task.0.abort();
            }
            let device = inner.device.take();
            let requests = std::mem::take(&mut inner.connection_requests);
            let pending: Vec<_> = inner.pending.drain().collect();
            let handlers = inner.nack_handlers.clone();
            inner.pending_order.clear();
            inner.datalog_sessions.clear();
            inner.blobdb2_pending.clear();
            inner.blobdb_pending.clear();
            inner.watch_version_pending.clear();
            inner.watch_capabilities = None;
            inner.watch_color_pending.clear();
            inner.language_pending.clear();
            inner.app_fetch_pending.clear();
            inner.put_bytes_pending.take();
            inner.firmware_start_pending.take();
            inner.blob_db_version = 0;
            inner.observed_preferences.clear();
            if let Some(acc) = inner.screenshot.take() {
                let _ = acc.done.send(Err("watch disconnected".into()));
            }
            let mut cleanup = lifecycle.cleanup.lock().unwrap();
            let done = if transport.is_none()
                && subscriptions.is_empty()
                && tasks.is_empty()
                && requests.is_empty()
                && device.is_none()
            {
                cleanup.pending()
            } else {
                let keep_alive = lifecycle.clone();
                Some(cleanup.push(async move {
                    let _keep_alive = keep_alive;
                    let mut result = Ok(());
                    for request in requests {
                        let _ = request.wait().await;
                    }
                    for mut task in tasks {
                        let _ = (&mut task.0).await;
                    }
                    if let Some(transport) = transport {
                        result = transport.shutdown().await;
                    }
                    for subscription in subscriptions {
                        if let Err(error) = subscription.shutdown().await {
                            result = Err(error);
                        }
                    }
                    if let Some(device) = device {
                        // Do not cancel Disconnect after sending it: a late
                        // completion could otherwise close a replacement link.
                        return lifecycle::disconnect_device(&device).await;
                    }
                    result
                }))
            };
            (done, pending, handlers)
        };
        for (txn, sender) in pending {
            let _ = sender.send(false);
            for handler in &handlers {
                handler(txn);
            }
        }
        done
    }

    // ---- public API ----

    /// Negotiated BlobDB protocol version for the active connection.
    pub fn blob_db_version(&self) -> u8 {
        self.inner.lock().unwrap().blob_db_version
    }

    /// Query the watch's version info (endpoint 16): firmware versions, board,
    /// serial, BT address, language, and protocol capabilities. Times out after
    /// 10s if the watch doesn't reply.
    pub async fn get_watch_version(&self) -> Result<WatchVersionInfo, PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let (tx, rx) = oneshot::channel::<WatchVersionInfo>();
        self.inner.lock().unwrap().watch_version_pending.push(tx);
        let result = match self.send_pebble(Endpoint::WatchVersion, &build_watch_version_request())
        {
            Err(e) => {
                drop(rx); // cancel our waiter
                Err(e)
            }
            Ok(()) => match timeout(Duration::from_secs(10), rx).await {
                Ok(Ok(info)) => Ok(info),
                _ => Err(PebbleError::Other("watch version request timed out".into())),
            },
        };
        // Drop our now-cancelled waiter (and any other dead ones); live waiters
        // from concurrent requests are kept.
        self.inner
            .lock()
            .unwrap()
            .watch_version_pending
            .retain(|s| !s.is_closed());
        result
    }

    /// Query the watch's manufacturing color/variant (factory registry, endpoint
    /// 5001). Returns `None` if the watch reports an error or an unknown color.
    /// Times out after 10s. (libpebble3 bundles this into the version request;
    /// here it's a separate call.)
    pub async fn get_watch_color(&self) -> Result<Option<&'static WatchColorInfo>, PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let (tx, rx) = oneshot::channel::<Option<&'static WatchColorInfo>>();
        self.inner.lock().unwrap().watch_color_pending.push(tx);
        let result = match self.send_pebble(Endpoint::FactoryRegistry, &build_watch_color_request())
        {
            Err(e) => {
                drop(rx); // cancel our waiter
                Err(e)
            }
            Ok(()) => match timeout(Duration::from_secs(10), rx).await {
                Ok(Ok(color)) => Ok(color),
                _ => Err(PebbleError::Other("watch color request timed out".into())),
            },
        };
        self.inner
            .lock()
            .unwrap()
            .watch_color_pending
            .retain(|s| !s.is_closed());
        result
    }

    /// Capture the watch screen (endpoint 8000). Returns a decoded RGBA image.
    /// Times out after 30s; errors if a capture is already in progress or the
    /// watch reports a non-OK response code.
    pub async fn take_screenshot(&self) -> Result<Screenshot, PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let (tx, rx) = oneshot::channel::<Result<RawScreenshot, String>>();
        let request_id = {
            let mut guard = self.inner.lock().unwrap();
            if guard.screenshot.is_some() {
                return Err(PebbleError::Other(
                    "a screenshot is already in progress".into(),
                ));
            }
            guard.screenshot_seq += 1;
            let request_id = guard.screenshot_seq;
            guard.screenshot = Some(ScreenshotAccumulator {
                request_id,
                version: None,
                width: 0,
                height: 0,
                expected: 0,
                buffer: Vec::new(),
                done: tx,
            });
            request_id
        };
        if let Err(e) = self.send_pebble(Endpoint::Screenshot, &build_screenshot_request()) {
            self.clear_screenshot(request_id);
            return Err(e);
        }
        let result = timeout(Duration::from_secs(30), rx).await;
        // Drop the accumulator only if it's still ours and pending (timeout).
        self.clear_screenshot(request_id);
        match result {
            Ok(Ok(Ok(raw))) => {
                debug!("screenshot captured: {}x{}", raw.width, raw.height);
                Ok(Screenshot {
                    width: raw.width,
                    height: raw.height,
                    pixels: decode_to_rgba(raw.version, raw.width, raw.height, &raw.data),
                })
            }
            Ok(Ok(Err(e))) => Err(PebbleError::Other(e)),
            _ => Err(PebbleError::Other("screenshot timed out".into())),
        }
    }

    /// Drop the in-flight screenshot accumulator only if it still belongs to
    /// `request_id` — avoids clobbering a request that started after this one
    /// already completed (and the dispatch took the accumulator).
    fn clear_screenshot(&self, request_id: u64) {
        let mut guard = self.inner.lock().unwrap();
        if guard.screenshot.as_ref().map(|a| a.request_id) == Some(request_id) {
            guard.screenshot = None;
        }
    }

    /// Reboot the watch (endpoint 2003). The watch drops the BLE link; the
    /// supervisor will reconnect. Fire-and-forget (no reply).
    pub fn reboot_watch(&self) -> Result<(), PebbleError> {
        self.send_reset(ResetCommand::Reset)
    }

    /// Reboot the watch into its recovery (PRF) firmware (endpoint 2003).
    pub fn reset_into_recovery(&self) -> Result<(), PebbleError> {
        self.send_reset(ResetCommand::ResetIntoPrf)
    }

    /// Trigger a core dump on the watch (endpoint 2003).
    pub fn create_core_dump(&self) -> Result<(), PebbleError> {
        self.send_reset(ResetCommand::CoreDump)
    }

    /// Factory-reset the watch (endpoint 2003). **Destructive** — wipes all
    /// watch data and unpairs. Fire-and-forget.
    pub fn factory_reset(&self) -> Result<(), PebbleError> {
        warn!("sending FACTORY RESET to the watch");
        self.send_reset(ResetCommand::FactoryReset)
    }

    fn send_reset(&self, command: ResetCommand) -> Result<(), PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        debug!("sending reset command {command:?}");
        self.send_pebble(Endpoint::Reset, &build_reset(command))
    }

    // ---- Music (push now-playing to the watch) ----

    /// Tell the watch which media app is playing.
    pub async fn update_music_player_info(&self, pkg: &str, name: &str) -> Result<(), PebbleError> {
        debug!("music: updating player info");
        self.send_pebble(Endpoint::MusicControl, &build_update_player_info(pkg, name))
    }

    /// Push the current track. `track_length_ms`/`track_count`/`current_track`
    /// are optional but should be all-or-nothing (provide a contiguous prefix).
    pub async fn update_music_track(
        &self,
        artist: &str,
        album: &str,
        title: &str,
        track_length_ms: Option<u32>,
        track_count: Option<u32>,
        current_track: Option<u32>,
    ) -> Result<(), PebbleError> {
        debug!("music: updating current track");
        self.send_pebble(
            Endpoint::MusicControl,
            &build_update_current_track(
                artist,
                album,
                title,
                track_length_ms,
                track_count,
                current_track,
            ),
        )
    }

    /// Push playback state (state, position, play-rate %, shuffle, repeat).
    pub async fn update_music_play_state(
        &self,
        state: MusicPlaybackState,
        track_position_ms: u32,
        play_rate_pct: u32,
        shuffle: MusicShuffle,
        repeat: MusicRepeat,
    ) -> Result<(), PebbleError> {
        debug!("music: play state={state:?} pos={track_position_ms}ms rate={play_rate_pct}");
        self.send_pebble(
            Endpoint::MusicControl,
            &build_update_play_state(state, track_position_ms, play_rate_pct, shuffle, repeat),
        )
    }

    /// Push the current volume (0–100).
    pub async fn update_music_volume(&self, volume_percent: u8) -> Result<(), PebbleError> {
        if volume_percent > 100 {
            return Err(PebbleError::Other(format!(
                "music volume {volume_percent} out of range (0-100)"
            )));
        }
        debug!("music: volume={volume_percent}");
        self.send_pebble(Endpoint::MusicControl, &build_update_volume(volume_percent))
    }

    // ── Phone calls ────────────────────────────────────────────────────

    /// Push an incoming call to the watch (shows caller screen).
    pub async fn push_incoming_call(
        &self,
        cookie: u32,
        caller_number: &str,
        caller_name: &str,
    ) -> Result<(), PebbleError> {
        debug!("phone: incoming call cookie={cookie} from {caller_name}");
        self.send_pebble(
            Endpoint::PhoneControl,
            &build_incoming_call(cookie, caller_number, caller_name),
        )
    }

    /// Push a missed call notification to the watch.
    pub async fn push_missed_call(
        &self,
        cookie: u32,
        caller_number: &str,
        caller_name: &str,
    ) -> Result<(), PebbleError> {
        debug!("phone: missed call cookie={cookie} from {caller_name}");
        self.send_pebble(
            Endpoint::PhoneControl,
            &build_missed_call(cookie, caller_number, caller_name),
        )
    }

    /// Notify the watch that the call is now active (answered).
    pub async fn push_call_start(&self, cookie: u32) -> Result<(), PebbleError> {
        debug!("phone: call {cookie} started");
        self.send_pebble(Endpoint::PhoneControl, &build_call_start(cookie))
    }

    /// Notify the watch that the call has ended.
    pub async fn push_call_end(&self, cookie: u32) -> Result<(), PebbleError> {
        debug!("phone: call {cookie} ended");
        self.send_pebble(Endpoint::PhoneControl, &build_call_end(cookie))
    }

    pub async fn update_time(&self) -> Result<(), PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let now = Local::now();
        let utc_ts = now.timestamp() as u32;
        let offset_minutes = (now.offset().local_minus_utc() / 60) as i16;
        let tz_name =
            iana_time_zone::get_timezone().unwrap_or_else(|_| now.format("%Z").to_string());
        debug!("setting watch time: utc={utc_ts} offset={offset_minutes}min tz={tz_name:?}");
        self.send_pebble(
            Endpoint::Time,
            &build_set_utc(utc_ts, offset_minutes, &tz_name),
        )
    }

    pub async fn launch_app(&self, app_uuid: &str) -> Result<(), PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        debug!("launching app uuid={app_uuid}");
        let payload = build_app_run_state(AppRunStateCmd::Start, app_uuid)
            .ok_or_else(|| PebbleError::Other(format!("invalid UUID: {app_uuid}")))?;
        self.send_pebble(Endpoint::AppRunState, &payload)
    }

    pub async fn stop_app(&self, app_uuid: &str) -> Result<(), PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        debug!("stopping app uuid={app_uuid}");
        let payload = build_app_run_state(AppRunStateCmd::Stop, app_uuid)
            .ok_or_else(|| PebbleError::Other(format!("invalid UUID: {app_uuid}")))?;
        self.send_pebble(Endpoint::AppRunState, &payload)
    }

    /// Install a PBW on the connected watch.
    ///
    /// The PBW is parsed before touching the watch. The compatible variant's
    /// metadata is inserted into BlobDB, the app is launched to trigger an
    /// AppFetch request, then its executable, resources, and worker are sent as
    /// separate PutBytes sessions exactly as the official companion does.
    pub async fn install_pbw(&self, pbw: &[u8]) -> Result<PbwInfo, PebbleError> {
        self.install_pbw_with_progress(pbw, |_| {}).await
    }

    /// Install a PBW and report each confirmed payload transfer increment.
    ///
    /// The first callback reports zero transferred bytes. Subsequent callbacks
    /// only run after the watch acknowledges a PutBytes chunk, so progress
    /// reflects bytes accepted by the watch rather than bytes merely queued.
    pub async fn install_pbw_with_progress<F>(
        &self,
        pbw: &[u8],
        mut on_progress: F,
    ) -> Result<PbwInfo, PebbleError>
    where
        F: FnMut(InstallProgress),
    {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let _operation = self.install_operation.lock().await;
        self.ensure_not_rebooting()?;
        let watch = self.get_watch_version().await?;
        let bundle = PbwBundle::parse(pbw, watch.watch_type())?;
        let mut progress = initial_install_progress(&bundle)?;
        on_progress(progress);
        let uuid = bundle.info.uuid;
        let (fetch_sender, fetch_receiver) = oneshot::channel();
        self.inner
            .lock()
            .unwrap()
            .app_fetch_pending
            .insert(uuid, fetch_sender);
        let _fetch_guard = AppFetchPendingGuard {
            inner: Arc::clone(&self.inner),
            uuid,
        };

        async {
            let token = rand_u16();
            let key = *uuid.as_bytes();
            let metadata = bundle.metadata_blob();
            let insert = build_blobdb_insert(BlobDBId::App, &key, &metadata, token)
                .map_err(|error| PebbleError::Other(error.into()))?;
            let status = self
                .send_blobdb_confirmed(token, "PBW app metadata", &insert)
                .await?;
            if status != BlobDBStatus::Success {
                return Err(PebbleError::Other(format!(
                    "watch rejected PBW app metadata: {status:?}"
                )));
            }

            // A launch makes the watch request the just-added app if its binary
            // is not resident. Registering the waiter before the BlobDB insert
            // also covers firmware that fetches eagerly.
            self.launch_app(&uuid.to_string()).await?;
            let mut connected = self.connected_rx.clone();
            let app_id = match timeout(Duration::from_secs(20), async {
                tokio::select! {
                    request = fetch_receiver => request.map_err(|_| PebbleError::Other("AppFetch request channel closed".into())),
                    _ = wait_for_disconnected(&mut connected) => Err(PebbleError::NotConnected),
                }
            })
            .await
            {
                Ok(result) => result?,
                Err(_) => {
                    return Err(PebbleError::Timeout(format!(
                        "waiting for AppFetch request for {uuid}"
                    )));
                }
            };

            self.send_pebble(Endpoint::AppFetch, &build_app_fetch_start())?;
            self.transfer_app_blob(
                app_id,
                PutBytesObjectType::AppExecutable,
                &bundle.executable,
                &mut progress,
                &mut on_progress,
            )
            .await?;
            if let Some(resources) = &bundle.resources {
                self.transfer_app_blob(
                    app_id,
                    PutBytesObjectType::AppResource,
                    resources,
                    &mut progress,
                    &mut on_progress,
                )
                .await?;
            }
            if let Some(worker) = &bundle.worker {
                self.transfer_app_blob(
                    app_id,
                    PutBytesObjectType::Worker,
                    worker,
                    &mut progress,
                    &mut on_progress,
                )
                .await?;
            }
            Ok(bundle.info)
        }
        .await
    }

    /// Parse a PBW for the connected watch without changing watch state.
    pub async fn inspect_pbw(&self, pbw: &[u8]) -> Result<PbwInfo, PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let watch = self.get_watch_version().await?;
        Ok(PbwBundle::parse(pbw, watch.watch_type())?.info)
    }

    /// Fulfill an unsolicited AppFetch request from a retained PBW.
    pub async fn fulfill_app_fetch(&self, pbw: &[u8], app_id: u32) -> Result<PbwInfo, PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let _operation = match self.install_operation.try_lock() {
            Ok(operation) => operation,
            Err(_) => {
                self.send_pebble(Endpoint::AppFetch, &build_app_fetch_busy())?;
                return Err(PebbleError::Other(
                    "another PBW transfer is already in progress".into(),
                ));
            }
        };
        if let Err(error) = self.ensure_not_rebooting() {
            self.send_pebble(Endpoint::AppFetch, &build_app_fetch_busy())?;
            return Err(error);
        }
        let watch = match self.get_watch_version().await {
            Ok(watch) => watch,
            Err(error) => {
                let _ = self.send_pebble(Endpoint::AppFetch, &build_app_fetch_invalid_uuid());
                return Err(error);
            }
        };
        let bundle = match PbwBundle::parse(pbw, watch.watch_type()) {
            Ok(bundle) => bundle,
            Err(error) => {
                let _ = self.send_pebble(Endpoint::AppFetch, &build_app_fetch_invalid_uuid());
                return Err(error);
            }
        };
        self.send_pebble(Endpoint::AppFetch, &build_app_fetch_start())?;
        let mut progress = initial_install_progress(&bundle)?;
        let mut ignore_progress = |_| {};
        self.transfer_app_bundle(app_id, &bundle, &mut progress, &mut ignore_progress)
            .await?;
        Ok(bundle.info)
    }

    /// Reject an AppFetch request whose PBW is not retained locally.
    pub fn reject_app_fetch(&self) -> Result<(), PebbleError> {
        self.send_pebble(Endpoint::AppFetch, &build_app_fetch_invalid_uuid())
    }

    /// Remove an application's BlobDB metadata from the connected watch.
    pub async fn uninstall_app(&self, app_uuid: &str) -> Result<(), PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let uuid = uuid::Uuid::parse_str(app_uuid)
            .map_err(|error| PebbleError::Other(format!("invalid UUID: {error}")))?;
        let _operation = self.install_operation.lock().await;
        let _ = self.stop_app(app_uuid).await;
        let token = rand_u16();
        let payload = build_blobdb_delete(BlobDBId::App, uuid.as_bytes(), token);
        let status = self
            .send_blobdb_confirmed(token, "PBW app metadata delete", &payload)
            .await?;
        if matches!(
            status,
            BlobDBStatus::Success | BlobDBStatus::KeyDoesNotExist
        ) {
            Ok(())
        } else {
            Err(PebbleError::Other(format!(
                "watch rejected PBW app removal: {status:?}"
            )))
        }
    }

    async fn transfer_app_bundle<F>(
        &self,
        app_id: u32,
        bundle: &PbwBundle,
        progress: &mut InstallProgress,
        on_progress: &mut F,
    ) -> Result<(), PebbleError>
    where
        F: FnMut(InstallProgress),
    {
        self.transfer_app_blob(
            app_id,
            PutBytesObjectType::AppExecutable,
            &bundle.executable,
            progress,
            on_progress,
        )
        .await?;
        if let Some(resources) = &bundle.resources {
            self.transfer_app_blob(
                app_id,
                PutBytesObjectType::AppResource,
                resources,
                progress,
                on_progress,
            )
            .await?;
        }
        if let Some(worker) = &bundle.worker {
            self.transfer_app_blob(
                app_id,
                PutBytesObjectType::Worker,
                worker,
                progress,
                on_progress,
            )
            .await?;
        }
        Ok(())
    }

    async fn transfer_app_blob<F>(
        &self,
        app_id: u32,
        object_type: PutBytesObjectType,
        data: &[u8],
        progress: &mut InstallProgress,
        on_progress: &mut F,
    ) -> Result<(), PebbleError>
    where
        F: FnMut(InstallProgress),
    {
        let size = u32::try_from(data.len())
            .map_err(|_| PebbleError::Other("PBW object exceeds PutBytes size limit".into()))?;
        let cookie = self
            .transfer_object(
                &build_app_init(size, object_type, app_id),
                PUT_BYTES_TIMEOUT,
                data,
                progress,
                on_progress,
            )
            .await?;
        self.install_object(cookie).await
    }

    /// Transfer and commit one object, returning the cookie that installs it.
    /// The watch is told to abort if this fails or is cancelled part-way.
    async fn transfer_object<F>(
        &self,
        init: &[u8],
        init_timeout: Duration,
        data: &[u8],
        progress: &mut InstallProgress,
        on_progress: &mut F,
    ) -> Result<u32, PebbleError>
    where
        F: FnMut(InstallProgress),
    {
        let cookie = self
            .send_put_bytes_confirmed(init, None, "init", init_timeout)
            .await?
            .cookie;
        let mut session_guard = PutBytesSessionGuard {
            pebble: self,
            cookie,
            finished: false,
        };
        for chunk in data.chunks(PUT_CHUNK_SIZE) {
            let put = build_put(cookie, chunk).map_err(|error| PebbleError::Other(error.into()))?;
            self.send_put_bytes_confirmed(&put, Some(cookie), "put", PUT_BYTES_TIMEOUT)
                .await?;
            let chunk_size = u32::try_from(chunk.len()).expect("PutBytes chunks fit in u32");
            progress.transferred_bytes = progress
                .transferred_bytes
                .checked_add(chunk_size)
                .expect("payload total was validated before transfer");
            on_progress(*progress);
        }
        self.send_put_bytes_confirmed(
            &build_commit(cookie, calculate_crc32(data)),
            Some(cookie),
            "commit",
            PUT_BYTES_TIMEOUT,
        )
        .await?;
        // A commit ends the watch's transfer session, so there is nothing left to abort.
        session_guard.finished = true;
        Ok(cookie)
    }

    /// Install an object previously committed by [`Self::transfer_object`].
    async fn install_object(&self, cookie: u32) -> Result<(), PebbleError> {
        // libpebble3 waits for an ACK here but deliberately does not rely
        // on the returned cookie, which is inconsistent on some firmware.
        self.send_put_bytes_confirmed(&build_install(cookie), None, "install", PUT_BYTES_TIMEOUT)
            .await?;
        Ok(())
    }

    async fn send_put_bytes_confirmed(
        &self,
        payload: &[u8],
        expected_cookie: Option<u32>,
        phase: &'static str,
        wait: Duration,
    ) -> Result<PutBytesResponse, PebbleError> {
        let (sender, receiver) = oneshot::channel();
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.put_bytes_pending.is_some() {
                return Err(PebbleError::Other(
                    "another PutBytes command is already pending".into(),
                ));
            }
            inner.put_bytes_pending = Some(sender);
        }
        let _pending_guard = PutBytesPendingGuard {
            inner: Arc::clone(&self.inner),
        };
        self.send_pebble(Endpoint::PutBytes, payload)?;
        let mut connected = self.connected_rx.clone();
        let response = match timeout(wait, async {
            tokio::select! {
                response = receiver => response.map_err(|_| PebbleError::NotConnected),
                _ = wait_for_disconnected(&mut connected) => Err(PebbleError::NotConnected),
            }
        })
        .await
        {
            Ok(result) => result?,
            Err(_) => {
                return Err(PebbleError::Timeout(format!("PutBytes {phase}")));
            }
        };
        if !response.acknowledged {
            return Err(PebbleError::PutBytesNack {
                phase,
                cookie: response.cookie,
            });
        }
        if let Some(expected) = expected_cookie
            && response.cookie != expected
        {
            return Err(PebbleError::Other(format!(
                "PutBytes {phase} returned cookie {}, expected {expected}",
                response.cookie
            )));
        }
        Ok(response)
    }

    pub async fn send_app_message(
        &self,
        app_uuid: &str,
        data: HashMap<u32, AppMessageValue>,
        wait_ack: bool,
        ack_timeout_secs: f64,
    ) -> Result<u8, PebbleError> {
        let _operation = self.app_message_operation.lock().await;
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let txn = {
            let mut inner = self.inner.lock().unwrap();
            inner.txn = inner.txn.wrapping_add(1);
            inner.txn
        };
        let body = build_app_message_push(txn, app_uuid, &data)
            .ok_or_else(|| PebbleError::Other(format!("invalid UUID: {app_uuid}")))?;

        let rx = if wait_ack {
            let (tx, rx) = oneshot::channel::<bool>();
            {
                let mut inner = self.inner.lock().unwrap();
                inner.pending.insert(txn, tx);
                inner.pending_order.push_back(txn);
            }
            Some(rx)
        } else {
            None
        };

        self.send_pebble(Endpoint::AppMessage, &body)?;

        if let Some(rx) = rx {
            match timeout(Duration::from_secs_f64(ack_timeout_secs), rx).await {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => return Err(PebbleError::Nack(txn)),
                Ok(Err(_)) | Err(_) => {
                    let mut inner = self.inner.lock().unwrap();
                    inner.pending.remove(&txn);
                    inner.pending_order.retain(|&k| k != txn);
                    warn!(
                        "no ACK for transaction {txn} within {ack_timeout_secs}s \
                         (message may still have arrived)"
                    );
                }
            }
        }
        Ok(txn)
    }

    pub async fn send_notification(
        &self,
        title: &str,
        body: &str,
        subtitle: &str,
        category: NotificationCategory,
    ) -> Result<u16, PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let token = rand_u16();
        let now = Local::now().timestamp() as u32;
        let payload = build_notification(title, body, subtitle, now, token, category)
            .map_err(|e| PebbleError::Other(e.to_string()))?;
        debug!("sending notification token={token} title={title:?} category={category:?}");
        self.send_pebble(Endpoint::BlobDb, &payload)?;
        Ok(token)
    }

    /// Push weather data to the Pebble built-in weather app via BlobDB.
    ///
    /// Uses `InsertWithTimestamp` (cmd=0x0D) when BlobDB2 v1 was negotiated at
    /// connect time, and falls back to plain `Insert` otherwise. Temperatures
    /// are supplied in Celsius and converted to the watch's temperature preference.
    /// The record format is capability-selected, with unknown extended readings.
    ///
    /// `location_key` is a 16-byte UUID that identifies the weather location.
    /// Re-using the same UUID on subsequent calls updates the existing entry.
    #[allow(clippy::too_many_arguments)]
    pub async fn push_weather(
        &self,
        location_key: &[u8; 16],
        location_name: &str,
        forecast_short: &str,
        current_temp: i16,
        current_weather: WeatherType,
        today_high: i16,
        today_low: i16,
        tomorrow_weather: WeatherType,
        tomorrow_high: i16,
        tomorrow_low: i16,
        is_current_location: bool,
    ) -> Result<(), PebbleError> {
        self.push_weather_forecast(
            location_key,
            &crate::WeatherForecast {
                location_name: location_name.into(),
                forecast_short: forecast_short.into(),
                current_temp,
                current_weather: current_weather as u8,
                today_high,
                today_low,
                tomorrow_weather: tomorrow_weather as u8,
                tomorrow_high,
                tomorrow_low,
                is_current_location,
                ..Default::default()
            },
        )
        .await
    }

    /// Write "activityPreferences" (and optionally "hrmPreferences") to the
    /// BlobDB PREFERENCES store, then trigger a DataLog sync from the watch.
    /// Legacy whole-record health writer. Prefer
    /// [`Pebble::write_preference_confirmed`] with a freshly read, patched raw
    /// record so existing insight and firmware-specific fields are preserved.
    #[deprecated(note = "use a refreshed, lossless preference patch")]
    pub async fn activate_health(
        &self,
        height_cm: u16,
        weight_kg: u16,
        age: u8,
        gender: u8,
        hrm_enabled: bool,
    ) -> Result<(), PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let token = rand_u16();
        let blob = build_activate_health_blob(height_cm, weight_kg, age, gender);
        let payload =
            build_preference_insert(BlobDBId::HealthParams, "activityPreferences", &blob, token)
                .map_err(|e| PebbleError::Other(e.to_string()))?;
        self.send_pebble(Endpoint::BlobDb, &payload)?;

        let hrm_token = rand_u16();
        let hrm_blob = build_hrm_blob(hrm_enabled);
        let hrm_payload = build_preference_insert(
            BlobDBId::HealthParams,
            "hrmPreferences",
            &hrm_blob,
            hrm_token,
        )
        .map_err(|e| PebbleError::Other(e.to_string()))?;
        self.send_pebble(Endpoint::BlobDb, &hrm_payload)?;

        debug!("health preferences written; triggering sync");
        self.fetch_health_data()
    }

    /// Write one known device preference using official libpebble database
    /// routing, wait for the watch's BlobDB status, then verify readback when
    /// BlobDB2 synchronization is available.
    pub async fn write_preference_confirmed(
        &self,
        key: &str,
        value: &[u8],
    ) -> Result<PreferenceWriteConfirmation, PebbleError> {
        use crate::endpoints::blob_db::outgoing_preference_database;

        let _operation = self.preference_operation.lock().await;
        let db = outgoing_preference_database(key);
        self.write_blobdb_record(db, key, value).await?;

        if self.inner.lock().unwrap().blob_db_version < 1 {
            return Ok(PreferenceWriteConfirmation::Accepted);
        }

        self.refresh_watch_preferences_unlocked().await?;
        let readback = self
            .inner
            .lock()
            .unwrap()
            .observed_preferences
            .get(&(BlobDBId::WatchPrefs as u8, key.to_owned()))
            .cloned();
        match readback {
            Some(raw) if raw == value => Ok(PreferenceWriteConfirmation::ReadBack),
            Some(raw) => Err(PebbleError::Other(format!(
                "preference {key} readback mismatch: wrote {} bytes, received {} bytes",
                value.len(),
                raw.len()
            ))),
            None => Err(PebbleError::Other(format!(
                "preference {key} was not returned during readback"
            ))),
        }
    }

    async fn write_blobdb_record(
        &self,
        db: BlobDBId,
        key: &str,
        value: &[u8],
    ) -> Result<(), PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let token = rand_u16();
        let payload = build_preference_insert(db, key, value, token)
            .map_err(|error| PebbleError::Other(error.into()))?;
        let status = self.send_blobdb_confirmed(token, key, &payload).await?;
        if status == BlobDBStatus::Success {
            Ok(())
        } else {
            Err(PebbleError::Other(format!(
                "watch rejected preference {key}: {status:?}"
            )))
        }
    }

    async fn send_blobdb_confirmed(
        &self,
        token: u16,
        key: &str,
        payload: &[u8],
    ) -> Result<BlobDBStatus, PebbleError> {
        let (sender, receiver) = oneshot::channel();
        self.inner
            .lock()
            .unwrap()
            .blobdb_pending
            .insert(token, sender);
        let _pending_guard = BlobDbPendingGuard {
            inner: Arc::clone(&self.inner),
            token,
        };
        self.send_pebble(Endpoint::BlobDb, payload)?;
        let mut connected = self.connected_rx.clone();
        let status = match timeout(Duration::from_secs(10), async {
            tokio::select! {
                response = receiver => response.map_err(|_| PebbleError::Other("BlobDB response channel closed".into())),
                _ = wait_for_disconnected(&mut connected) => Err(PebbleError::NotConnected),
            }
        }).await {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                return Err(error);
            }
            Err(_) => {
                return Err(PebbleError::Timeout(format!("BlobDB write for {key}")));
            }
        };
        Ok(status)
    }

    /// Request a full WatchPrefs refresh and wait for both command acceptance
    /// and the matching database's SyncDone notification.
    pub async fn refresh_watch_preferences(&self) -> Result<(), PebbleError> {
        let _operation = self.preference_operation.lock().await;
        self.refresh_watch_preferences_unlocked().await
    }

    async fn refresh_watch_preferences_unlocked(&self) -> Result<(), PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        if self.inner.lock().unwrap().blob_db_version < 1 {
            return Err(PebbleError::Other(
                "watch does not support BlobDB2 WatchPrefs refresh".into(),
            ));
        }

        let token = rand_u16();
        let mut sync_done = self.inner.lock().unwrap().sync_done_tx.subscribe();
        let baseline_generation = sync_done.borrow().0;
        let (sender, receiver) = oneshot::channel();
        self.inner
            .lock()
            .unwrap()
            .blobdb2_pending
            .insert(token, sender);
        if let Err(error) = self.send_pebble(
            Endpoint::BlobDbV2,
            &build_blobdb2_mark_all_dirty(token, BlobDBId::WatchPrefs),
        ) {
            self.inner.lock().unwrap().blobdb2_pending.remove(&token);
            return Err(error);
        }
        let mut connected = self.connected_rx.clone();
        let response = match timeout(Duration::from_secs(10), async {
            tokio::select! {
                response = receiver => response.map_err(|_| PebbleError::Other("BlobDB2 response channel closed".into())),
                _ = wait_for_disconnected(&mut connected) => Err(PebbleError::NotConnected),
            }
        }).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                self.inner.lock().unwrap().blobdb2_pending.remove(&token);
                return Err(error);
            }
            Err(_) => {
                self.inner.lock().unwrap().blobdb2_pending.remove(&token);
                return Err(PebbleError::Timeout("BlobDB2 MarkAllDirty".into()));
            }
        };
        match response {
            BlobDB2Incoming::MarkAllDirtyResponse { status, .. }
                if status == BlobDBStatus::Success as u8 => {}
            BlobDB2Incoming::MarkAllDirtyResponse { status, .. } => {
                let status = BlobDBStatus::from_u8(status).map_or_else(
                    || format!("unknown status {status}"),
                    |status| format!("{status:?}"),
                );
                return Err(PebbleError::Other(format!(
                    "WatchPrefs refresh rejected: {status}"
                )));
            }
            other => {
                return Err(PebbleError::Other(format!(
                    "unexpected BlobDB2 response: {other:?}"
                )));
            }
        }

        let mut connected = self.connected_rx.clone();
        match timeout(Duration::from_secs(30), async {
            loop {
                let (generation, db) = *sync_done.borrow_and_update();
                if generation > baseline_generation && db == BlobDBId::WatchPrefs as u8 {
                    return Ok::<(), PebbleError>(());
                }
                tokio::select! {
                    changed = sync_done.changed() => changed.map_err(|_| PebbleError::Other("WatchPrefs sync channel closed".into()))?,
                    _ = wait_for_disconnected(&mut connected) => return Err(PebbleError::NotConnected),
                }
            }
        }).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(PebbleError::Timeout("WatchPrefs SyncDone".into())),
        }
    }

    /// Ask the watch to flush pending health records via DataLog sessions.
    pub fn fetch_health_data(&self) -> Result<(), PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        debug!("triggering health data sync");
        // REPORTSESSIONS prompts the watch to open DataLog sessions for pending data.
        self.send_pebble(Endpoint::DataLog, &build_report_sessions())?;
        // HealthSync request additionally triggers a full flush.
        self.send_pebble(Endpoint::HealthSync, &build_health_sync_request())
    }

    /// Ask the watch to re-push its watch-side preferences via BlobDB2.
    ///
    /// The health profile ("activityPreferences", "hrmPreferences",
    /// "heartRatePreferences") lives in the WatchPrefs DB (id 12), not the
    /// HealthParams DB (id 7) — the latter returns NotSupported for MarkAllDirty.
    /// Records arrive asynchronously through any handler registered with
    /// [`Pebble::on_watch_pref`].
    ///
    /// Requires BlobDB2 v1+; returns an error on v0 watches.
    pub async fn fetch_health_params(&self) -> Result<(), PebbleError> {
        if !self.is_connected() {
            return Err(PebbleError::NotConnected);
        }
        let version = self.inner.lock().unwrap().blob_db_version;
        if version < 1 {
            return Err(PebbleError::Other(
                "watch does not support BlobDB2 sync (v0); cannot fetch health params".into(),
            ));
        }
        debug!("requesting WatchPrefs BlobDB2 re-sync (MarkAllDirty)");
        self.refresh_watch_preferences().await
    }

    /// Frame and queue an endpoint message, rejecting oversized payloads or closed transports.
    fn send_pebble(&self, endpoint: Endpoint, payload: &[u8]) -> Result<(), PebbleError> {
        let message = pebble_pack(endpoint, payload)
            .ok_or_else(|| PebbleError::Other("payload too large for Pebble Protocol".into()))?;
        let inner = self.inner.lock().unwrap();
        if let Some(srv) = &inner.transport {
            if srv.send(message) {
                Ok(())
            } else {
                Err(PebbleError::NotConnected)
            }
        } else {
            Err(PebbleError::NotConnected)
        }
    }
}
