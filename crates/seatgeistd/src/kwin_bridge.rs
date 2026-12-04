use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use libseatgeist::{
    CoordinateSpace, KwinBridgeStatus, WindowActivationMode, WindowGeometry, WindowInfo,
    WindowPlacementAnchor,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, oneshot};
use tracing::info;
use uuid::Uuid;

use crate::{activity, xdg};

const SERVICE: &str = "org.seatgeist.KWinBridge";
const KWIN_SERVICE: &str = "org.kde.KWin";
const PATH: &str = "/org/seatgeist/KWinBridge1";
const INTERFACE: &str = "org.seatgeist.KWinBridge1";
const WINDOW_ACTION_TIMEOUT: Duration = Duration::from_secs(3);
const CLOSE_STILL_PRESENT: &str =
    "exact target window remained open after compositor close request";
const ACTION_LONG_POLL_TIMEOUT: Duration = Duration::from_secs(2);
const SCRIPT_HEARTBEAT_TTL: Duration = Duration::from_secs(5);
const BRIDGE_OWNERSHIP_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const BRIDGE_OWNERSHIP_RETRY_MAX: Duration = Duration::from_secs(30);
const BRIDGE_OWNERSHIP_ERROR_MAX_CHARS: usize = 240;
const SNAPSHOT_STALE_AFTER: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default)]
pub(super) struct WindowActionQueue {
    registered: Arc<AtomicBool>,
    script_ready: Arc<AtomicBool>,
    move_ready: Arc<AtomicBool>,
    launch_ready: Arc<AtomicBool>,
    launch_arm_ready: Arc<AtomicBool>,
    pub(crate) launch_intents: crate::launch_intent::LaunchIntentStore,
    close_ready: Arc<AtomicBool>,
    inner: Arc<Mutex<WindowActionState>>,
    wake: Arc<Notify>,
}

#[derive(Debug, Default)]
struct WindowActionState {
    pending: VecDeque<PendingWindowAction>,
    waiters: HashMap<String, oneshot::Sender<WindowActionResult>>,
    acknowledgements: HashMap<String, oneshot::Sender<()>>,
    script_last_seen: Option<Instant>,
    ownership_retry_count: u64,
    ownership_retry_at: Option<Instant>,
    ownership_last_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct BridgeOwnershipStatus {
    retry_count: u64,
    retry_in_ms: Option<u64>,
    last_error: Option<String>,
}

#[derive(Debug)]
struct PendingWindowAction {
    id: String,
    payload: String,
}

#[derive(Debug, Serialize)]
struct ResizeWindowAction<'a> {
    id: &'a str,
    action: &'static str,
    window_id: &'a str,
    width: u32,
    height: u32,
}

#[derive(Debug, Serialize)]
struct MoveWindowAction<'a> {
    id: &'a str,
    action: &'static str,
    window_id: &'a str,
    x: i32,
    y: i32,
}

#[derive(Debug, Serialize)]
struct CloseWindowAction<'a> {
    id: &'a str,
    action: &'static str,
    window_id: &'a str,
}

#[derive(Debug, Serialize)]
struct LaunchWindowAction<'a> {
    id: &'a str,
    action: &'static str,
    desktop_entry: &'a str,
    anchor: WindowPlacementAnchor,
    monitor_id: Option<&'a str>,
    width: Option<u32>,
    height: Option<u32>,
    margin: u32,
    activation: WindowActivationMode,
    timeout_ms: u64,
}

#[derive(Debug, Serialize)]
struct CancelLaunchWindowAction<'a> {
    id: &'a str,
    action: &'static str,
    launch_id: &'a str,
}

#[derive(Debug)]
pub(super) struct LaunchWindowTicket {
    id: String,
    receiver: oneshot::Receiver<WindowActionResult>,
}

#[derive(Debug)]
pub(super) struct LaunchWindowOutcome {
    pub window: WindowInfo,
    pub focus_preserved: bool,
}

impl LaunchWindowTicket {
    pub(super) fn id(&self) -> &str {
        &self.id
    }
}

#[derive(Debug, Deserialize)]
struct WindowActionResult {
    id: String,
    ok: bool,
    error: Option<String>,
    geometry: Option<ActiveWindowGeometry>,
    window_id: Option<String>,
    app_id: Option<String>,
    title: Option<String>,
    pid: Option<u32>,
    monitor_id: Option<String>,
    focus_preserved: Option<bool>,
}

impl WindowActionResult {
    fn close_dispatched_but_unsettled(&self) -> bool {
        !self.ok && self.error.as_deref() == Some(CLOSE_STILL_PRESENT)
    }
}

impl WindowActionQueue {
    pub(super) fn set_registered(&self, registered: bool) {
        self.registered.store(registered, Ordering::Release);
    }

    fn record_ownership_failure(&self, error: &anyhow::Error, retry_after: Duration) {
        if let Ok(mut state) = self.inner.lock() {
            state.ownership_retry_count = state.ownership_retry_count.saturating_add(1);
            state.ownership_retry_at = Some(Instant::now() + retry_after);
            state.ownership_last_error = Some(
                error
                    .to_string()
                    .chars()
                    .filter(|character| !character.is_control())
                    .take(BRIDGE_OWNERSHIP_ERROR_MAX_CHARS)
                    .collect(),
            );
        }
    }

    fn record_ownership_recovered(&self) {
        if let Ok(mut state) = self.inner.lock() {
            state.ownership_retry_count = 0;
            state.ownership_retry_at = None;
            state.ownership_last_error = None;
        }
    }

    fn ownership_status(&self) -> BridgeOwnershipStatus {
        self.inner
            .lock()
            .map(|state| BridgeOwnershipStatus {
                retry_count: state.ownership_retry_count,
                retry_in_ms: state.ownership_retry_at.map(|retry_at| {
                    retry_at
                        .saturating_duration_since(Instant::now())
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64
                }),
                last_error: state.ownership_last_error.clone(),
            })
            .unwrap_or_default()
    }

    pub(super) fn register_script_capabilities(&self, capabilities: &str) -> Result<()> {
        let resize = capabilities
            .split(',')
            .map(str::trim)
            .any(|capability| capability == "resize_window");
        self.script_ready.store(resize, Ordering::Release);
        let move_window = capabilities
            .split(',')
            .map(str::trim)
            .any(|capability| capability == "move_window");
        self.move_ready.store(move_window, Ordering::Release);
        let launch_window = capabilities
            .split(',')
            .map(str::trim)
            .any(|capability| capability == "launch_window");
        self.launch_ready.store(launch_window, Ordering::Release);
        self.launch_arm_ready.store(
            capabilities.split(',').any(|c| c == "launch_window_arm_v1"),
            Ordering::Release,
        );
        let close_window = capabilities
            .split(',')
            .map(str::trim)
            .any(|capability| capability == "close_window");
        self.close_ready.store(close_window, Ordering::Release);
        self.inner
            .lock()
            .map_err(|_| anyhow::anyhow!("KWin action queue lock is poisoned"))?
            .script_last_seen = Some(Instant::now());
        Ok(())
    }

    pub(super) fn dbus_service_registered(&self) -> bool {
        self.registered.load(Ordering::Acquire)
    }

    fn script_heartbeat_fresh(&self) -> bool {
        self.inner
            .lock()
            .ok()
            .and_then(|state| state.script_last_seen)
            .is_some_and(|last_seen| last_seen.elapsed() <= SCRIPT_HEARTBEAT_TTL)
    }

    pub(super) fn resize_ready(&self) -> bool {
        self.registered.load(Ordering::Acquire)
            && self.script_ready.load(Ordering::Acquire)
            && self.script_heartbeat_fresh()
    }

    pub(super) fn move_ready(&self) -> bool {
        self.registered.load(Ordering::Acquire)
            && self.move_ready.load(Ordering::Acquire)
            && self.script_heartbeat_fresh()
    }

    pub(super) fn launch_ready(&self) -> bool {
        self.registered.load(Ordering::Acquire)
            && self.launch_ready.load(Ordering::Acquire)
            && self.script_heartbeat_fresh()
    }

    pub(super) fn close_ready(&self) -> bool {
        self.registered.load(Ordering::Acquire)
            && self.close_ready.load(Ordering::Acquire)
            && self.script_heartbeat_fresh()
    }

    pub(super) async fn close_window(&self, window_id: &str) -> Result<()> {
        if !self.registered.load(Ordering::Acquire) {
            bail!("KWin script bridge DBus receiver is unavailable");
        }
        if !self.script_heartbeat_fresh() {
            bail!("KWin script bridge heartbeat is stale; reload only the seatgeist-bridge script");
        }
        if !self.close_ready.load(Ordering::Acquire) {
            bail!(
                "installed KWin script has not registered close_window support; install/reload the current seatgeist-bridge package"
            );
        }
        let id = Uuid::new_v4().to_string();
        let payload = serde_json::to_string(&CloseWindowAction {
            id: &id,
            action: "close_window",
            window_id,
        })
        .context("encode KWin close action")?;
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self
                .inner
                .lock()
                .map_err(|_| anyhow::anyhow!("KWin action queue lock is poisoned"))?;
            state.pending.push_back(PendingWindowAction {
                id: id.clone(),
                payload,
            });
            state.waiters.insert(id.clone(), sender);
        }
        self.wake.notify_one();
        let result = match tokio::time::timeout(WINDOW_ACTION_TIMEOUT, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("KWin close action channel closed before acknowledgement"),
            Err(_) => {
                self.remove(&id)?;
                bail!(
                    "KWin script bridge did not confirm exact window close within {}ms",
                    WINDOW_ACTION_TIMEOUT.as_millis()
                );
            }
        };
        // The script emits this reply only after dispatching the close. Let
        // the daemon's exact-UUID absence check observe the rest of teardown.
        if !result.ok && !result.close_dispatched_but_unsettled() {
            bail!(
                "KWin close failed: {}",
                result.error.as_deref().unwrap_or("unknown script error")
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn arm_launch_window(
        &self,
        desktop_entry: &str,
        anchor: WindowPlacementAnchor,
        monitor_id: Option<&str>,
        width: Option<u32>,
        height: Option<u32>,
        margin: u32,
        activation: WindowActivationMode,
        timeout_ms: u64,
    ) -> Result<LaunchWindowTicket> {
        if !self.registered.load(Ordering::Acquire) {
            bail!("KWin script bridge DBus receiver is unavailable");
        }
        if !self.script_heartbeat_fresh() {
            bail!("KWin script bridge heartbeat is stale; reload only the seatgeist-bridge script");
        }
        if !self.launch_ready.load(Ordering::Acquire) {
            bail!(
                "installed KWin script has not registered launch_window support; install/reload the current seatgeist-bridge package"
            );
        }
        let id = Uuid::new_v4().to_string();
        let payload = serde_json::to_string(&LaunchWindowAction {
            id: &id,
            action: "launch_window",
            desktop_entry,
            anchor,
            monitor_id,
            width,
            height,
            margin,
            activation,
            timeout_ms,
        })
        .context("encode KWin launch intent")?;
        let (result_sender, result_receiver) = oneshot::channel();
        let (ack_sender, ack_receiver) = oneshot::channel();
        {
            let mut state = self
                .inner
                .lock()
                .map_err(|_| anyhow::anyhow!("KWin action queue lock is poisoned"))?;
            state.pending.push_back(PendingWindowAction {
                id: id.clone(),
                payload,
            });
            state.waiters.insert(id.clone(), result_sender);
            state.acknowledgements.insert(id.clone(), ack_sender);
        }
        self.wake.notify_one();
        match tokio::time::timeout(WINDOW_ACTION_TIMEOUT, ack_receiver).await {
            Ok(Ok(())) => Ok(LaunchWindowTicket {
                id,
                receiver: result_receiver,
            }),
            Ok(Err(_)) => {
                self.remove(&id)?;
                bail!("KWin launch-intent acknowledgement channel closed")
            }
            Err(_) => {
                self.remove(&id)?;
                bail!("KWin script bridge did not arm the launch intent in time")
            }
        }
    }

    pub(super) async fn arm_child_launch(
        &self,
        request: &libseatgeist::LaunchWindowRequest,
        app_id: &str,
        id: &str,
        child_pid: u32,
        previous: &str,
    ) -> Result<LaunchWindowTicket> {
        if !self.registered.load(Ordering::Acquire) || !self.script_heartbeat_fresh() {
            bail!("KWin bridge unavailable or heartbeat stale; no child intent armed");
        }
        if !self.launch_arm_ready.load(Ordering::Acquire) {
            bail!("installed KWin bridge lacks launch_window_arm_v1; no child intent armed");
        }
        let payload = serde_json::json!({
            "id":id, "action":"launch_window", "desktop_entry":request.desktop_entry,
            "expected_app_id":app_id, "expected_pid":child_pid, "expected_active_window_id":previous,
            "anchor":request.anchor, "monitor_id":request.monitor_id, "width":request.width,
            "height":request.height, "margin":request.margin, "activation":"preserve_focus", "timeout_ms":request.timeout_ms
        }).to_string();
        let (result_sender, result_receiver) = oneshot::channel();
        let (ack_sender, ack_receiver) = oneshot::channel();
        {
            let mut state = self
                .inner
                .lock()
                .map_err(|_| anyhow::anyhow!("KWin action queue lock is poisoned"))?;
            state.pending.push_back(PendingWindowAction {
                id: id.into(),
                payload,
            });
            state.waiters.insert(id.into(), result_sender);
            state.acknowledgements.insert(id.into(), ack_sender);
        }
        self.wake.notify_one();
        match tokio::time::timeout(WINDOW_ACTION_TIMEOUT, ack_receiver).await {
            Ok(Ok(())) => Ok(LaunchWindowTicket {
                id: id.into(),
                receiver: result_receiver,
            }),
            _ => {
                self.cancel_launch_window(id)?;
                bail!("KWin did not arm the child launch intent in time");
            }
        }
    }

    pub(super) fn cancel_launch_window(&self, id: &str) -> Result<()> {
        self.remove(id)?;
        let cancel_id = Uuid::new_v4().to_string();
        let payload = serde_json::to_string(&CancelLaunchWindowAction {
            id: &cancel_id,
            action: "cancel_launch_window",
            launch_id: id,
        })
        .context("encode KWin launch-intent cancellation")?;
        self.inner
            .lock()
            .map_err(|_| anyhow::anyhow!("KWin action queue lock is poisoned"))?
            .pending
            .push_back(PendingWindowAction {
                id: cancel_id,
                payload,
            });
        self.wake.notify_one();
        Ok(())
    }

    pub(super) async fn finish_launch_window(
        &self,
        ticket: LaunchWindowTicket,
        timeout: Duration,
    ) -> Result<LaunchWindowOutcome> {
        let result = match tokio::time::timeout(timeout, ticket.receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("KWin launch result channel closed before confirmation"),
            Err(_) => {
                self.cancel_launch_window(&ticket.id)?;
                bail!("timed out waiting for the launched window")
            }
        };
        if !result.ok {
            bail!(
                "KWin launch placement failed: {}",
                result.error.as_deref().unwrap_or("unknown script error")
            );
        }
        let geometry = result
            .geometry
            .map(Into::into)
            .ok_or_else(|| anyhow::anyhow!("launch succeeded without geometry metadata"))?;
        let window_id = result
            .window_id
            .ok_or_else(|| anyhow::anyhow!("launch succeeded without a window id"))?;
        Ok(LaunchWindowOutcome {
            window: WindowInfo {
                id: window_id,
                app_id: result.app_id,
                title: result.title.unwrap_or_default(),
                pid: result.pid,
                monitor_id: result.monitor_id,
                geometry: Some(geometry),
            },
            focus_preserved: result.focus_preserved.unwrap_or(false),
        })
    }

    pub(super) async fn move_window(
        &self,
        window_id: &str,
        x: i32,
        y: i32,
    ) -> Result<WindowGeometry> {
        if !self.registered.load(Ordering::Acquire) {
            bail!("KWin script bridge DBus receiver is unavailable");
        }
        if !self.script_heartbeat_fresh() {
            bail!("KWin script bridge heartbeat is stale; reload only the seatgeist-bridge script");
        }
        if !self.move_ready.load(Ordering::Acquire) {
            bail!(
                "installed KWin script has not registered move_window support; install/reload the current seatgeist-bridge package"
            );
        }
        let id = Uuid::new_v4().to_string();
        let payload = serde_json::to_string(&MoveWindowAction {
            id: &id,
            action: "move_window",
            window_id,
            x,
            y,
        })
        .context("encode KWin move action")?;
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self
                .inner
                .lock()
                .map_err(|_| anyhow::anyhow!("KWin action queue lock is poisoned"))?;
            state.pending.push_back(PendingWindowAction {
                id: id.clone(),
                payload,
            });
            state.waiters.insert(id.clone(), sender);
        }
        self.wake.notify_one();
        let result = match tokio::time::timeout(WINDOW_ACTION_TIMEOUT, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("KWin move action channel closed before acknowledgement"),
            Err(_) => {
                self.remove(&id)?;
                bail!(
                    "KWin script bridge did not acknowledge move within {}ms",
                    WINDOW_ACTION_TIMEOUT.as_millis()
                );
            }
        };
        if !result.ok {
            bail!(
                "KWin move failed: {}",
                result.error.as_deref().unwrap_or("unknown script error")
            );
        }
        result
            .geometry
            .map(Into::into)
            .ok_or_else(|| anyhow::anyhow!("KWin move succeeded without geometry metadata"))
    }

    pub(super) async fn resize_window(
        &self,
        window_id: &str,
        width: u32,
        height: u32,
    ) -> Result<WindowGeometry> {
        if !self.registered.load(Ordering::Acquire) {
            bail!("KWin script bridge DBus receiver is unavailable");
        }
        if !self.script_heartbeat_fresh() {
            bail!("KWin script bridge heartbeat is stale; reload only the seatgeist-bridge script");
        }
        if !self.script_ready.load(Ordering::Acquire) {
            bail!(
                "installed KWin script has not registered resize_window support; install/reload the current seatgeist-bridge package"
            );
        }
        let id = Uuid::new_v4().to_string();
        let payload = serde_json::to_string(&ResizeWindowAction {
            id: &id,
            action: "resize_window",
            window_id,
            width,
            height,
        })
        .context("encode KWin resize action")?;
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self
                .inner
                .lock()
                .map_err(|_| anyhow::anyhow!("KWin action queue lock is poisoned"))?;
            state.pending.push_back(PendingWindowAction {
                id: id.clone(),
                payload,
            });
            state.waiters.insert(id.clone(), sender);
        }
        self.wake.notify_one();

        let result = match tokio::time::timeout(WINDOW_ACTION_TIMEOUT, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("KWin resize action channel closed before acknowledgement"),
            Err(_) => {
                self.remove(&id)?;
                bail!(
                    "KWin script bridge did not acknowledge resize within {}ms; verify the packaged script is installed and enabled",
                    WINDOW_ACTION_TIMEOUT.as_millis()
                );
            }
        };
        if !result.ok {
            bail!(
                "KWin resize failed: {}",
                result.error.as_deref().unwrap_or("unknown script error")
            );
        }
        result
            .geometry
            .map(Into::into)
            .ok_or_else(|| anyhow::anyhow!("KWin resize succeeded without geometry metadata"))
    }

    fn take(&self) -> Result<String> {
        let mut state = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("KWin action queue lock is poisoned"))?;
        state.script_last_seen = Some(Instant::now());
        Ok(state
            .pending
            .pop_front()
            .map(|action| action.payload)
            .unwrap_or_default())
    }

    async fn take_wait(&self) -> Result<String> {
        let notified = self.wake.notified();
        let payload = self.take()?;
        if !payload.is_empty() {
            return Ok(payload);
        }
        let _ = tokio::time::timeout(ACTION_LONG_POLL_TIMEOUT, notified).await;
        self.take()
    }

    fn complete(&self, result: WindowActionResult) -> Result<()> {
        let sender = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("KWin action queue lock is poisoned"))?
            .waiters
            .remove(&result.id);
        if let Some(sender) = sender {
            let _ = sender.send(result);
        }
        Ok(())
    }

    fn remove(&self, id: &str) -> Result<()> {
        let mut state = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("KWin action queue lock is poisoned"))?;
        state.pending.retain(|action| action.id != id);
        state.waiters.remove(id);
        state.acknowledgements.remove(id);
        Ok(())
    }

    fn acknowledge(&self, id: &str) -> Result<()> {
        let sender = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("KWin action queue lock is poisoned"))?
            .acknowledgements
            .remove(id);
        if let Some(sender) = sender {
            let _ = sender.send(());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct ActiveWindowState {
    inner: Arc<Mutex<ActiveWindowSnapshot>>,
}

impl ActiveWindowState {
    pub(super) fn update_from_payload(&self, payload: &str) -> Result<()> {
        let payload = serde_json::from_str::<ActiveWindowPayload>(payload)
            .context("parse KWin active-window payload")?;
        let window = payload.into_window()?;
        let mut snapshot = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("active-window state lock is poisoned"))?;
        snapshot.updated = true;
        snapshot.updated_at = Some(Instant::now());
        snapshot.window = window;
        Ok(())
    }

    pub(super) fn snapshot(&self) -> Result<Option<Option<WindowInfo>>> {
        let snapshot = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("active-window state lock is poisoned"))?;
        if snapshot.updated {
            Ok(Some(snapshot.window.clone()))
        } else {
            Ok(None)
        }
    }

    fn update_age_ms(&self) -> Result<Option<u64>> {
        let snapshot = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("active-window state lock is poisoned"))?;
        Ok(snapshot.updated_at.map(elapsed_ms))
    }
}

#[derive(Debug, Clone, Default)]
struct ActiveWindowSnapshot {
    updated: bool,
    updated_at: Option<Instant>,
    window: Option<WindowInfo>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct WindowListState {
    inner: Arc<Mutex<WindowListSnapshot>>,
}

impl WindowListState {
    pub(super) fn update_from_payload(&self, payload: &str) -> Result<()> {
        let payload = serde_json::from_str::<WindowListPayload>(payload)
            .context("parse KWin window-list payload")?;
        let mut windows = Vec::with_capacity(payload.windows.len());
        for window in payload.windows {
            if let Some(window) = window.into_window()? {
                windows.push(window);
            }
        }
        let mut snapshot = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("window-list state lock is poisoned"))?;
        snapshot.updated = true;
        snapshot.updated_at = Some(Instant::now());
        snapshot.windows = windows;
        Ok(())
    }

    pub(super) fn snapshot(&self) -> Result<Option<Vec<WindowInfo>>> {
        let snapshot = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("window-list state lock is poisoned"))?;
        if snapshot.updated {
            Ok(Some(snapshot.windows.clone()))
        } else {
            Ok(None)
        }
    }

    pub(super) fn update_age_ms(&self) -> Result<Option<u64>> {
        let snapshot = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("window-list state lock is poisoned"))?;
        Ok(snapshot.updated_at.map(elapsed_ms))
    }
}

fn elapsed_ms(updated_at: Instant) -> u64 {
    updated_at.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

#[derive(Debug, Clone, Default)]
struct WindowListSnapshot {
    updated: bool,
    updated_at: Option<Instant>,
    windows: Vec<WindowInfo>,
}

#[derive(Debug, Clone)]
struct Bridge {
    active_window_state: ActiveWindowState,
    window_list_state: WindowListState,
    activity_tracker: activity::ActivityTracker,
    capture_session_store: crate::capture::CaptureSessionStore,
    window_action_queue: WindowActionQueue,
    agent_seat_backend: crate::agent_seat::KwinAgentSeatBackend,
}

#[zbus::interface(name = "org.seatgeist.KWinBridge1")]
impl Bridge {
    async fn update_active_window(&self, payload: &str) -> zbus::fdo::Result<()> {
        self.active_window_state
            .update_from_payload(payload)
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
        Ok(())
    }

    async fn update_windows(&self, payload: &str) -> zbus::fdo::Result<()> {
        self.window_list_state
            .update_from_payload(payload)
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
        Ok(())
    }

    async fn register_input_activity_backend(
        &self,
        backend: &str,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        verified_kwin_caller(connection, &header).await?;
        self.activity_tracker
            .register_backend(backend)
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn update_input_activity(
        &self,
        payload: &str,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        verified_kwin_caller(connection, &header).await?;
        let activity = self
            .activity_tracker
            .record_payload(payload)
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
        if activity.interference
            && let Some(window_id) = activity.window_id.as_deref()
        {
            self.agent_seat_backend.cancel_pending_for_target(window_id);
            self.capture_session_store
                .invalidate_latest_frames_for_window(window_id)
                .await;
        }
        Ok(())
    }

    async fn take_pending_action(&self) -> zbus::fdo::Result<String> {
        self.window_action_queue
            .take_wait()
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn complete_action(
        &self,
        payload: &str,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let result: WindowActionResult = serde_json::from_str(payload)
            .context("parse KWin action result")
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
        if result.close_dispatched_but_unsettled() {
            verified_kwin_caller(connection, &header).await?;
        }
        self.window_action_queue
            .complete(result)
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn acknowledge_action(&self, id: &str) -> zbus::fdo::Result<()> {
        self.window_action_queue
            .acknowledge(id)
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn register_action_capabilities(
        &self,
        capabilities: &str,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        if capabilities
            .split(',')
            .any(|cap| cap.trim() == "launch_window_arm_v1")
        {
            verified_kwin_caller(connection, &header).await?;
        }
        self.window_action_queue
            .register_script_capabilities(capabilities)
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn register_agent_seat_backend(
        &self,
        backend: &str,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let caller = verified_kwin_caller(connection, &header).await?;
        self.agent_seat_backend
            .register(backend, &caller)
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn register_agent_seat_backend_v2(
        &self,
        backend: &str,
        build_id: &str,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let caller = verified_kwin_caller(connection, &header).await?;
        self.agent_seat_backend
            .register_with_build_id(backend, build_id, &caller)
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn register_agent_seat_backend_v3(
        &self,
        backend: &str,
        build_id: &str,
        capabilities: &str,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let caller = verified_kwin_caller(connection, &header).await?;
        self.agent_seat_backend
            .register_with_capabilities(backend, build_id, capabilities, &caller)
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn check_alt_point_click_action(
        &self,
        id: &str,
        session_id: &str,
        lane_id: &str,
        window_id: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        let caller = message_sender(&header)?;
        let id = Uuid::parse_str(id).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if self
            .window_list_state
            .update_age_ms()
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .is_none_or(|age| age > SNAPSHOT_STALE_AFTER.as_millis() as u64)
        {
            return Ok(false);
        }
        let windows = self
            .window_list_state
            .snapshot()
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .unwrap_or_default();
        self.agent_seat_backend
            .check_alt_point_click(&caller, id, session_id, lane_id, window_id, &windows)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    async fn check_native_gesture_action(
        &self,
        id: &str,
        session_id: &str,
        lane_id: &str,
        window_id: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        let caller = message_sender(&header)?;
        if !self
            .capture_session_store
            .status_for_session(session_id)
            .await
            .active
        {
            return Ok(false);
        }
        let id = Uuid::parse_str(id).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        if self
            .window_list_state
            .update_age_ms()
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .is_none_or(|age| age > SNAPSHOT_STALE_AFTER.as_millis() as u64)
        {
            return Ok(false);
        }
        let windows = self
            .window_list_state
            .snapshot()
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?
            .unwrap_or_default();
        self.agent_seat_backend
            .check_alt_point_click(&caller, id, session_id, lane_id, window_id, &windows)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    async fn supports_idle_agent_seat_roster(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        let caller = message_sender(&header)?;
        self.agent_seat_backend
            .supports_idle_roster(&caller)
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn check_launch_window_intent(
        &self,
        id: &str,
        // KWin's JavaScript callDBus marshals integer-valued Numbers as D-Bus
        // int32 (i), not uint32 (u). Keep the wire signature compatible while
        // retaining the positive kernel PID in the authorization store.
        pid: i32,
        app_id: &str,
        window_id: &str,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        verified_kwin_caller(connection, &header).await?;
        let Ok(pid) = u32::try_from(pid) else {
            return Ok(false);
        };
        if pid == 0 {
            return Ok(false);
        }
        Ok(self
            .window_action_queue
            .launch_intents
            .validate(id, pid, app_id, window_id))
    }

    async fn take_pending_agent_seat_action(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        let caller = message_sender(&header)?;
        self.agent_seat_backend
            .take_wait(&caller)
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn complete_agent_seat_action(
        &self,
        payload: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let caller = message_sender(&header)?;
        self.agent_seat_backend
            .complete(&caller, payload)
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }
}

fn message_sender(header: &zbus::message::Header<'_>) -> zbus::fdo::Result<String> {
    header.sender().map(ToString::to_string).ok_or_else(|| {
        zbus::fdo::Error::AccessDenied("D-Bus caller has no unique name".to_string())
    })
}

async fn verified_kwin_caller(
    connection: &zbus::Connection,
    header: &zbus::message::Header<'_>,
) -> zbus::fdo::Result<String> {
    let caller = message_sender(header)?;
    let proxy = zbus::fdo::DBusProxy::new(connection)
        .await
        .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
    let service = zbus::names::BusName::try_from(KWIN_SERVICE)
        .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
    let owner = proxy
        .get_name_owner(service)
        .await
        .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
    if owner.as_str() != caller {
        return Err(zbus::fdo::Error::AccessDenied(
            "agent-seat backend registration requires the active KWin D-Bus owner".to_string(),
        ));
    }
    Ok(caller)
}

#[derive(Debug, Deserialize)]
struct ActiveWindowPayload {
    active: bool,
    id: Option<String>,
    title: Option<String>,
    app_id: Option<String>,
    pid: Option<u32>,
    geometry: Option<ActiveWindowGeometry>,
}

impl ActiveWindowPayload {
    fn into_window(self) -> Result<Option<WindowInfo>> {
        if !self.active {
            return Ok(None);
        }
        BridgeWindowPayload {
            id: self.id,
            title: self.title,
            app_id: self.app_id,
            pid: self.pid,
            geometry: self.geometry,
        }
        .into_window()
    }
}

#[derive(Debug, Deserialize)]
struct WindowListPayload {
    windows: Vec<BridgeWindowPayload>,
}

#[derive(Debug, Deserialize)]
struct BridgeWindowPayload {
    id: Option<String>,
    title: Option<String>,
    app_id: Option<String>,
    pid: Option<u32>,
    geometry: Option<ActiveWindowGeometry>,
}

impl BridgeWindowPayload {
    fn into_window(self) -> Result<Option<WindowInfo>> {
        let id = self
            .id
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("KWin window payload missing id"))?;
        Ok(Some(WindowInfo {
            id,
            app_id: self.app_id.filter(|app_id| !app_id.trim().is_empty()),
            title: self.title.unwrap_or_default(),
            pid: self.pid,
            monitor_id: None,
            geometry: self.geometry.map(Into::into),
        }))
    }
}

#[derive(Debug, Deserialize)]
struct ActiveWindowGeometry {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl From<ActiveWindowGeometry> for WindowGeometry {
    fn from(geometry: ActiveWindowGeometry) -> Self {
        Self {
            x: geometry.x,
            y: geometry.y,
            width: geometry.width.max(1),
            height: geometry.height.max(1),
            space: CoordinateSpace::LogicalPixel,
        }
    }
}

pub(super) fn status(
    active_window_state: &ActiveWindowState,
    window_list_state: &WindowListState,
    window_action_queue: &WindowActionQueue,
) -> Result<KwinBridgeStatus> {
    let package_dir = xdg::data_home().join("kwin/scripts/seatgeist-bridge");
    let config_path = xdg::config_home().join("kwinrc");
    let script_enabled = read_enabled(&config_path)?;
    status_with_installation(
        active_window_state,
        window_list_state,
        window_action_queue.dbus_service_registered(),
        window_action_queue.resize_ready(),
        window_action_queue.move_ready(),
        window_action_queue.launch_ready(),
        window_action_queue.close_ready(),
        window_action_queue.ownership_status(),
        BridgeInstallation {
            package_dir,
            config_path,
            script_enabled,
        },
    )
}

struct BridgeInstallation {
    package_dir: PathBuf,
    config_path: PathBuf,
    script_enabled: Option<bool>,
}

#[allow(clippy::too_many_arguments)]
fn status_with_installation(
    active_window_state: &ActiveWindowState,
    window_list_state: &WindowListState,
    dbus_service_registered: bool,
    window_resize_supported: bool,
    window_move_supported: bool,
    window_launch_supported: bool,
    window_close_supported: bool,
    ownership: BridgeOwnershipStatus,
    installation: BridgeInstallation,
) -> Result<KwinBridgeStatus> {
    let active_window_snapshot = active_window_state.snapshot()?;
    let active_window_update_seen = active_window_snapshot.is_some();
    let active_window = active_window_snapshot.flatten();
    let active_window_update_age_ms = active_window_state.update_age_ms()?;
    let window_list_snapshot = window_list_state.snapshot()?;
    let window_list_update_seen = window_list_snapshot.is_some();
    let window_count = window_list_snapshot.map_or(0, |windows| windows.len());
    let window_list_update_age_ms = window_list_state.update_age_ms()?;
    let snapshot_stale = active_window_update_age_ms
        .is_none_or(|age| age > SNAPSHOT_STALE_AFTER.as_millis() as u64)
        || window_list_update_age_ms
            .is_none_or(|age| age > SNAPSHOT_STALE_AFTER.as_millis() as u64);

    Ok(KwinBridgeStatus {
        dbus_service_registered,
        ownership_retry_count: ownership.retry_count,
        ownership_retry_in_ms: ownership.retry_in_ms,
        ownership_last_error: ownership.last_error,
        window_resize_supported,
        window_move_supported,
        window_launch_supported,
        window_close_supported,
        active_window_update_seen,
        window_list_update_seen,
        active_window_update_age_ms,
        window_list_update_age_ms,
        snapshot_stale,
        window_count,
        active_window,
        package_installed: installation.package_dir.join("metadata.json").is_file(),
        package_dir: installation.package_dir,
        config_path: installation.config_path,
        script_enabled: installation.script_enabled,
    })
}

fn read_enabled(config_path: &Path) -> Result<Option<bool>> {
    let content = match fs::read_to_string(config_path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("read {}", config_path.display())),
    };
    Ok(parse_enabled(&content))
}

fn parse_enabled(content: &str) -> Option<bool> {
    let mut in_plugins = false;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_plugins = line == "[Plugins]";
            continue;
        }
        if !in_plugins {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "seatgeist-bridgeEnabled" {
            return parse_bool(value.trim());
        }
    }
    None
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub(super) async fn start_kwin_bridge(
    active_window_state: ActiveWindowState,
    window_list_state: WindowListState,
    activity_tracker: activity::ActivityTracker,
    capture_session_store: crate::capture::CaptureSessionStore,
    window_action_queue: WindowActionQueue,
    agent_seat_backend: crate::agent_seat::KwinAgentSeatBackend,
) -> Result<zbus::Connection> {
    let connection = zbus::connection::Builder::session()
        .context("connect to session bus for KWin bridge")?
        // The production daemon must remain the owner until it exits. zbus
        // enables replacement flags by default, which allowed short-lived
        // test daemons to steal the live bridge name without returning it.
        .allow_name_replacements(false)
        .replace_existing_names(false)
        .name(SERVICE)
        .context("request KWin bridge DBus service name")?
        .serve_at(
            PATH,
            Bridge {
                active_window_state,
                window_list_state,
                activity_tracker,
                capture_session_store,
                window_action_queue,
                agent_seat_backend,
            },
        )
        .context("serve KWin bridge DBus object")?
        .build()
        .await
        .context("build KWin bridge DBus connection")?;
    info!(
        service = SERVICE,
        path = PATH,
        interface = INTERFACE,
        "KWin bridge DBus service registered"
    );
    Ok(connection)
}

pub(super) fn supervise_kwin_bridge_ownership(
    initial_connection: Option<zbus::Connection>,
    active_window_state: ActiveWindowState,
    window_list_state: WindowListState,
    activity_tracker: activity::ActivityTracker,
    capture_session_store: crate::capture::CaptureSessionStore,
    window_action_queue: WindowActionQueue,
    agent_seat_backend: crate::agent_seat::KwinAgentSeatBackend,
) {
    tokio::spawn(async move {
        let mut connection = initial_connection;
        let mut previously_owned = connection.is_some();
        loop {
            let mut owned = false;
            let mut retry_delay = BRIDGE_OWNERSHIP_CHECK_INTERVAL;
            if let Some(current) = connection.as_ref() {
                match service_owned_by_connection(current).await {
                    Ok(true) => owned = true,
                    Ok(false) => match request_bridge_name(current).await {
                        Ok(()) => match service_owned_by_connection(current).await {
                            Ok(true) => owned = true,
                            Ok(false) => {
                                let err = anyhow::anyhow!(
                                    "KWin bridge D-Bus name request returned without ownership"
                                );
                                retry_delay = bridge_ownership_retry_delay(
                                    window_action_queue.ownership_status().retry_count + 1,
                                );
                                window_action_queue.record_ownership_failure(&err, retry_delay);
                            }
                            Err(err) => {
                                retry_delay = bridge_ownership_retry_delay(
                                    window_action_queue.ownership_status().retry_count + 1,
                                );
                                window_action_queue.record_ownership_failure(&err, retry_delay);
                                connection = None;
                            }
                        },
                        Err(err) => {
                            retry_delay = bridge_ownership_retry_delay(
                                window_action_queue.ownership_status().retry_count + 1,
                            );
                            window_action_queue.record_ownership_failure(&err, retry_delay);
                        }
                    },
                    Err(err) => {
                        retry_delay = bridge_ownership_retry_delay(
                            window_action_queue.ownership_status().retry_count + 1,
                        );
                        window_action_queue.record_ownership_failure(&err, retry_delay);
                        connection = None;
                    }
                }
            }
            if connection.is_none() {
                match start_kwin_bridge(
                    active_window_state.clone(),
                    window_list_state.clone(),
                    activity_tracker.clone(),
                    capture_session_store.clone(),
                    window_action_queue.clone(),
                    agent_seat_backend.clone(),
                )
                .await
                {
                    Ok(reconnected) => {
                        owned = true;
                        connection = Some(reconnected);
                    }
                    Err(err) => {
                        retry_delay = bridge_ownership_retry_delay(
                            window_action_queue.ownership_status().retry_count + 1,
                        );
                        window_action_queue.record_ownership_failure(&err, retry_delay);
                    }
                }
            }
            window_action_queue.set_registered(owned);
            if owned {
                window_action_queue.record_ownership_recovered();
            }
            if owned != previously_owned {
                if owned {
                    info!(service = SERVICE, "KWin bridge D-Bus ownership recovered");
                } else {
                    tracing::warn!(
                        service = SERVICE,
                        "KWin bridge D-Bus ownership lost; window actions disabled"
                    );
                }
                previously_owned = owned;
            }
            tokio::time::sleep(retry_delay).await;
        }
    });
}

async fn request_bridge_name(connection: &zbus::Connection) -> Result<()> {
    connection
        .request_name_with_flags(SERVICE, zbus::fdo::RequestNameFlags::DoNotQueue.into())
        .await
        .map(|_| ())
        .context("request non-replacing KWin bridge D-Bus service name")
}

fn bridge_ownership_retry_delay(retry_count: u64) -> Duration {
    let exponent = retry_count.saturating_sub(1).min(5) as u32;
    let base = Duration::from_secs(1u64 << exponent).min(BRIDGE_OWNERSHIP_RETRY_MAX);
    let jitter_seed = retry_count
        .wrapping_mul(137)
        .wrapping_add(u64::from(std::process::id()));
    base.saturating_add(Duration::from_millis(jitter_seed % 251))
        .min(BRIDGE_OWNERSHIP_RETRY_MAX)
}

async fn service_owned_by_connection(connection: &zbus::Connection) -> Result<bool> {
    let Some(unique_name) = connection.unique_name() else {
        return Ok(false);
    };
    let proxy = zbus::fdo::DBusProxy::new(connection)
        .await
        .context("create session D-Bus ownership proxy")?;
    let service =
        zbus::names::BusName::try_from(SERVICE).context("parse KWin bridge D-Bus service name")?;
    let owner = match proxy.get_name_owner(service).await {
        Ok(owner) => owner,
        Err(zbus::fdo::Error::NameHasNoOwner(_)) => return Ok(false),
        Err(error) => {
            return Err(error).context("query KWin bridge D-Bus owner");
        }
    };
    Ok(owner.as_str() == unique_name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_authorization_accepts_kwin_javascript_signed_pid_wire_type() {
        let bridge = Bridge {
            active_window_state: Default::default(),
            window_list_state: Default::default(),
            activity_tracker: Default::default(),
            capture_session_store: Default::default(),
            window_action_queue: Default::default(),
            agent_seat_backend: Default::default(),
        };
        let mut xml = String::new();
        zbus::object_server::Interface::introspect_to_writer(&bridge, &mut xml, 0);
        let method = xml
            .split("<method name=\"CheckLaunchWindowIntent\">")
            .nth(1)
            .unwrap()
            .split("</method>")
            .next()
            .unwrap();
        let pid_arg = method
            .lines()
            .find(|line| line.contains("name=\"pid\""))
            .unwrap();
        assert!(pid_arg.contains("type=\"i\""), "{method}");

        // Retain the actual run94 boundary: Qt callDBus sent (siss). A plain
        // queue/JavaScript mock does not exercise D-Bus numeric marshalling.
        let message = zbus::Message::method_call(PATH, "CheckLaunchWindowIntent")
            .unwrap()
            .interface(INTERFACE)
            .unwrap()
            .build(&("intent", 84_i32, "eyrivo-viewer", "exact-window"))
            .unwrap();
        let (_, pid, _, _) = message
            .body()
            .deserialize::<(&str, i32, &str, &str)>()
            .unwrap();
        assert_eq!(pid, 84);
        assert!(
            message
                .body()
                .deserialize::<(&str, u32, &str, &str)>()
                .is_err()
        );
    }

    #[test]
    fn parses_enabled_state_only_from_plugins_group() {
        let config = r#"
            [Other]
            seatgeist-bridgeEnabled=false

            [Plugins]
            unrelated=true
            seatgeist-bridgeEnabled=true
        "#;
        assert_eq!(parse_enabled(config), Some(true));
        assert_eq!(
            parse_enabled("[Plugins]\nseatgeist-bridgeEnabled=OFF\n"),
            Some(false)
        );
        assert_eq!(parse_enabled("[Plugins]\nunrelated=true\n"), None);
    }

    #[test]
    fn status_reports_window_list_snapshot() {
        let active_window_state = ActiveWindowState::default();
        let window_list_state = WindowListState::default();
        window_list_state
            .update_from_payload(
                r#"{
                    "windows": [
                        {"id": "window-1", "title": "One", "app_id": "org.example.One"},
                        {"id": "window-2", "title": "Two", "app_id": "org.example.Two"}
                    ]
                }"#,
            )
            .expect("window list payload updates state");

        let status = status_with_installation(
            &active_window_state,
            &window_list_state,
            true,
            false,
            false,
            false,
            false,
            BridgeOwnershipStatus::default(),
            BridgeInstallation {
                package_dir: PathBuf::from("/missing/seatgeist-bridge"),
                config_path: PathBuf::from("/missing/kwinrc"),
                script_enabled: Some(true),
            },
        )
        .expect("bridge status succeeds");

        assert!(status.dbus_service_registered);
        assert_eq!(status.ownership_retry_count, 0);
        assert!(status.ownership_retry_in_ms.is_none());
        assert!(status.ownership_last_error.is_none());
        assert!(!status.window_resize_supported);
        assert!(!status.window_move_supported);
        assert!(!status.window_launch_supported);
        assert!(!status.active_window_update_seen);
        assert!(status.window_list_update_seen);
        assert!(status.active_window_update_age_ms.is_none());
        assert!(status.window_list_update_age_ms.is_some());
        assert!(status.snapshot_stale);
        assert_eq!(status.window_count, 2);
        assert!(status.active_window.is_none());
        assert!(!status.package_installed);
        assert_eq!(status.script_enabled, Some(true));
    }

    #[tokio::test]
    async fn resize_actions_round_trip_through_the_bridge_queue() {
        let queue = WindowActionQueue::default();
        queue.set_registered(true);
        queue
            .register_script_capabilities("resize_window")
            .expect("capability registration succeeds");
        let resize_queue = queue.clone();
        let resize =
            tokio::spawn(async move { resize_queue.resize_window("window-1", 1280, 720).await });

        tokio::task::yield_now().await;
        let payload = queue
            .take_wait()
            .await
            .expect("long-poll queue wakes for the action");
        let action: serde_json::Value =
            serde_json::from_str(&payload).expect("queued action is valid JSON");
        assert_eq!(action["action"], "resize_window");
        assert_eq!(action["window_id"], "window-1");
        assert_eq!(action["width"], 1280);
        assert_eq!(action["height"], 720);

        queue
            .complete(
                serde_json::from_value(serde_json::json!({
                    "id": action["id"],
                    "ok": true,
                    "geometry": {"x": 10, "y": 20, "width": 1280, "height": 720}
                }))
                .expect("valid resize reply"),
            )
            .expect("completion is accepted");
        let geometry = resize
            .await
            .expect("resize task joins")
            .expect("resize succeeds");
        assert_eq!(geometry.x, 10);
        assert_eq!(geometry.y, 20);
        assert_eq!(geometry.width, 1280);
        assert_eq!(geometry.height, 720);
    }

    #[test]
    fn ownership_retry_uses_bounded_exponential_backoff_with_jitter() {
        let first = bridge_ownership_retry_delay(1);
        let second = bridge_ownership_retry_delay(2);
        let sixth = bridge_ownership_retry_delay(6);
        let later = bridge_ownership_retry_delay(100);
        assert!(first >= Duration::from_secs(1));
        assert!(first < Duration::from_millis(1_251));
        assert!(second >= Duration::from_secs(2));
        assert!(second < Duration::from_millis(2_251));
        assert!(sixth >= Duration::from_secs(30));
        assert!(sixth <= BRIDGE_OWNERSHIP_RETRY_MAX);
        assert_eq!(later, BRIDGE_OWNERSHIP_RETRY_MAX);
    }

    #[test]
    fn ownership_failures_are_compact_and_clear_after_recovery() {
        let queue = WindowActionQueue::default();
        queue.record_ownership_failure(
            &anyhow::anyhow!("name already owned"),
            Duration::from_secs(2),
        );
        let failed = queue.ownership_status();
        assert_eq!(failed.retry_count, 1);
        assert!(failed.retry_in_ms.is_some_and(|delay| delay <= 2_000));
        assert_eq!(failed.last_error.as_deref(), Some("name already owned"));

        queue.record_ownership_recovered();
        assert_eq!(queue.ownership_status().retry_count, 0);
        assert!(queue.ownership_status().last_error.is_none());
    }

    #[tokio::test]
    async fn stale_script_fails_before_a_resize_is_queued() {
        let queue = WindowActionQueue::default();
        queue.set_registered(true);
        let error = queue
            .resize_window("window-1", 1280, 720)
            .await
            .expect_err("missing capability handshake fails closed");
        assert!(error.to_string().contains("heartbeat is stale"));
        assert!(queue.take().expect("queue remains readable").is_empty());
    }

    #[tokio::test]
    async fn exact_close_waits_only_after_dispatch_and_confirms_only_absence() {
        use seatgeist_backend::WindowBackend;
        use seatgeist_testkit::{MockWindowBackend, sample_window};

        let target = WindowInfo {
            id: "{d9ba63dd-1081-42c7-90cf-6f7c1c26e009}".into(),
            ..sample_window()
        };
        let other = WindowInfo {
            id: "{2592c932-d96b-4a80-aa97-f2874fcb0457}".into(),
            ..target.clone()
        };
        for (bridge_error, retire_after_ms, expected_error) in [
            (None, Some(0), None),
            (Some(CLOSE_STILL_PRESENT), Some(75), None),
            (
                Some(CLOSE_STILL_PRESENT),
                None,
                Some("exact close was not confirmed"),
            ),
            (
                Some("window not found"),
                Some(0),
                Some("KWin close failed: window not found"),
            ),
            (
                Some("window does not support exact compositor close"),
                Some(0),
                Some("KWin close failed: window does not support exact compositor close"),
            ),
            (
                Some("QTimer is unavailable for close verification"),
                Some(0),
                Some("KWin close failed: QTimer is unavailable"),
            ),
        ] {
            let queue = WindowActionQueue::default();
            queue.set_registered(true);
            queue
                .register_script_capabilities("close_window")
                .expect("capability registration succeeds");
            let backend =
                MockWindowBackend::new(vec![target.clone(), other.clone()], Some(other.clone()));
            let close = async {
                queue.close_window(&target.id).await?;
                crate::wait_for_closed_window(&backend, &target.id).await
            };
            let bridge = async {
                let payload = queue.take_wait().await.expect("close action is queued");
                let action: serde_json::Value = serde_json::from_str(&payload).expect("valid JSON");
                assert_eq!(action["action"], "close_window");
                assert_eq!(action["window_id"], target.id);
                // Absence alone cannot turn a pre-dispatch refusal into success.
                if retire_after_ms == Some(0) {
                    backend.close_window(target.id.clone()).await.unwrap();
                }
                let result = serde_json::from_value(serde_json::json!({
                    "id": action["id"],
                    "ok": bridge_error.is_none(),
                    "error": bridge_error,
                    "window_id": bridge_error.is_none().then_some(&target.id),
                }))
                .expect("valid close reply");
                queue
                    .complete(result)
                    .expect("close completion is accepted");
                if let Some(delay) = retire_after_ms.filter(|delay| *delay > 0) {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    backend.close_window(target.id.clone()).await.unwrap();
                }
            };
            let (outcome, ()) = tokio::join!(close, bridge);
            if let Some(expected) = expected_error {
                assert!(outcome.unwrap_err().to_string().contains(expected));
            } else {
                assert_eq!(outcome.unwrap(), vec![other.clone()]);
            }
            assert!(queue.take().expect("queue remains readable").is_empty());
            assert_eq!(backend.active_window().await.unwrap(), Some(other.clone()));
        }
    }

    #[tokio::test]
    async fn launch_intent_is_acknowledged_before_completion() {
        let queue = WindowActionQueue::default();
        queue.set_registered(true);
        queue
            .register_script_capabilities("resize_window,move_window,launch_window")
            .expect("capability registration succeeds");
        let arm_queue = queue.clone();
        let arm = tokio::spawn(async move {
            arm_queue
                .arm_launch_window(
                    "org.kde.kcalc",
                    WindowPlacementAnchor::TopRight,
                    Some("DP-1"),
                    Some(400),
                    Some(300),
                    20,
                    WindowActivationMode::PreserveFocus,
                    10_000,
                )
                .await
        });

        tokio::task::yield_now().await;
        let payload = queue.take().expect("launch intent is queued");
        let action: serde_json::Value = serde_json::from_str(&payload).expect("valid JSON");
        assert_eq!(action["action"], "launch_window");
        assert_eq!(action["desktop_entry"], "org.kde.kcalc");
        assert_eq!(action["anchor"], "top_right");
        assert_eq!(action["activation"], "preserve_focus");
        let id = action["id"].as_str().expect("action id");
        queue
            .acknowledge(id)
            .expect("intent acknowledgement succeeds");
        let ticket = arm.await.expect("arm task joins").expect("intent arms");

        let finish_queue = queue.clone();
        let finish = tokio::spawn(async move {
            finish_queue
                .finish_launch_window(ticket, Duration::from_secs(1))
                .await
        });
        queue
            .complete(
                serde_json::from_value(serde_json::json!({
                    "id": id,
                    "ok": true,
                    "geometry": {"x": 1500, "y": 20, "width": 400, "height": 300},
                    "window_id": "window-2",
                    "app_id": "org.kde.kcalc",
                    "title": "KCalc",
                    "pid": 84,
                    "focus_preserved": true
                }))
                .expect("valid launch reply"),
            )
            .expect("launch completion is accepted");
        let outcome = finish
            .await
            .expect("finish task joins")
            .expect("launch confirms");
        assert_eq!(outcome.window.id, "window-2");
        assert_eq!(outcome.window.geometry.expect("geometry").x, 1500);
        assert!(outcome.focus_preserved);
    }
    #[tokio::test]
    async fn child_launch_requires_feature_and_round_trips_exact_bound_payload() {
        let queue = WindowActionQueue::default();
        queue.set_registered(true);
        queue.register_script_capabilities("launch_window").unwrap();
        let request = libseatgeist::LaunchWindowRequest {
            desktop_entry: "owned-wrapper".into(),
            anchor: WindowPlacementAnchor::TopRight,
            monitor_id: None,
            width: Some(800),
            height: Some(600),
            margin: 4,
            activation: WindowActivationMode::PreserveFocus,
            timeout_ms: 30000,
            guard: None,
        };
        assert!(
            queue
                .arm_child_launch(&request, "eyrivo-viewer", "bound", 84, "previous")
                .await
                .is_err()
        );
        assert!(queue.take().unwrap().is_empty());
        queue
            .register_script_capabilities("launch_window,launch_window_arm_v1")
            .unwrap();
        let sender = queue.clone();
        let task = tokio::spawn(async move {
            sender
                .arm_child_launch(&request, "eyrivo-viewer", "bound", 84, "previous")
                .await
        });
        tokio::task::yield_now().await;
        let payload: serde_json::Value = serde_json::from_str(&queue.take().unwrap()).unwrap();
        assert_eq!(payload["expected_pid"], 84);
        assert_eq!(payload["expected_app_id"], "eyrivo-viewer");
        assert_eq!(payload["expected_active_window_id"], "previous");
        assert_eq!(payload["activation"], "preserve_focus");
        assert_eq!(payload["timeout_ms"], 30000);
        queue.acknowledge("bound").unwrap();
        let ticket = task.await.unwrap().unwrap();
        queue.cancel_launch_window("bound").unwrap();
        assert!(
            queue
                .finish_launch_window(ticket, Duration::from_millis(1))
                .await
                .is_err()
        );
    }
}
