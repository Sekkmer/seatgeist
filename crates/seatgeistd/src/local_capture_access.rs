//! Revocable, local-only capture authority. No portal consent is synthesized.
use std::{fs, os::unix::fs::MetadataExt, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use libseatgeist::{JournalClientContext, MonitorInfo, SeatgeistError, WindowInfo};
use seatgeist_backend::{
    CaptureCapabilities, CaptureSession, CaptureSessionLifecycle, CaptureSessionMetadata,
    CaptureSessionRequest, CapturedFrame, FrameRequest, FrameWaitRequest, FrameWaitResult,
    ScreenBackend, WindowBackend,
};
use serde::{Deserialize, Serialize};

use crate::config::AppPolicy;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
enum SupervisorUnit {
    #[serde(rename = "aof-supervisor.service")]
    Desktop,
    #[serde(rename = "aof-remote.service")]
    EnrolledRemote,
}

impl SupervisorUnit {
    fn name(self) -> &'static str {
        match self {
            Self::Desktop => "aof-supervisor.service",
            Self::EnrolledRemote => "aof-remote.service",
        }
    }
}

// A v1 grant must never become a local grant if the supervisor is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
enum Client {
    #[serde(rename = "local-mcp")]
    LocalMcp,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Permission {
    pub version: u32,
    pub enabled: bool,
    pub generation: String,
    pub mcp_sha256: Vec<String>,
    pub exact_windows: bool,
    pub display_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client: Option<Client>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supervisor_unit: Option<SupervisorUnit>,
}

impl Permission {
    fn required_supervisor(&self) -> Result<Option<SupervisorUnit>> {
        match (self.version, self.client, self.supervisor_unit) {
            (2, Some(Client::LocalMcp), None) => Ok(None),
            (1, None, Some(unit)) => Ok(Some(unit)),
            _ => bail!("invalid local capture client or permission version"),
        }
    }
}

pub(crate) fn permission_path() -> PathBuf {
    crate::xdg::config_home().join("seatgeist/local-capture-access.json")
}

fn load_permission() -> Result<Permission> {
    load_permission_from(&permission_path())
}

fn load_permission_from(path: &std::path::Path) -> Result<Permission> {
    let file = fs::File::open(path).context(
        "local capture permission is missing; operator must configure local-capture-access.json",
    )?;
    let metadata = file.metadata()?;
    let uid = libseatgeist::current_euid()?;
    if !metadata.is_file() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        bail!("local capture permission must be an owner-only regular file");
    }
    if metadata.len() > 65536 {
        bail!("local capture permission is too large");
    }
    let permission: Permission = serde_json::from_reader(std::io::Read::take(file, 65537))?;
    permission.required_supervisor()?;
    if permission.generation.trim().is_empty() || !permission.enabled {
        bail!("local capture permission is disabled or revoked");
    }
    Ok(permission)
}

fn require_target_permission(permission: &Permission, target: &Target) -> Result<()> {
    if !permission.enabled {
        bail!("local capture permission is revoked");
    }
    let supervisor = permission.required_supervisor()?;
    match target {
        Target::Window(_) if permission.exact_windows => Ok(()),
        Target::Display(monitor)
            if supervisor != Some(SupervisorUnit::EnrolledRemote)
                && permission.display_ids.contains(&monitor.id) =>
        {
            Ok(())
        }
        _ => bail!("local capture target is not approved"),
    }
}

pub(crate) fn require_explicit_target(request: &libseatgeist::CaptureOpenRequest) -> Result<()> {
    if request.source == libseatgeist::CaptureSourceKind::VirtualOutput
        || request
            .requested_source_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
    {
        bail!(
            "capture requires an explicit window UUID or approved display ID; use window inventory or list_monitors; no portal chooser was opened"
        );
    }
    Ok(())
}

fn require_window_identity(
    original: &WindowInfo,
    windows: &[WindowInfo],
    policy: &AppPolicy,
) -> Result<()> {
    let window = windows
        .iter()
        .find(|window| window.id == original.id)
        .context("local capture exact window no longer exists")?;
    if window.pid != original.pid || window.app_id != original.app_id {
        bail!("local capture window identity changed");
    }
    crate::enforce_app_policy_for_app(policy, window.app_id.as_deref(), "local capture target")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcessIdentity {
    pid: u32,
    parent: u32,
    start_ticks: u64,
    cgroup: String,
}

fn process_identity(pid: u32) -> Result<ProcessIdentity> {
    let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
    let uid = libseatgeist::current_euid()?;
    let ids: Vec<u32> = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .context("local capture process uid is unavailable")?
        .split_whitespace()
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()?;
    if ids.len() != 4 || ids.iter().any(|id| *id != uid) {
        bail!("local capture refuses another user or a credential-changing process");
    }
    let parent = status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))
        .context("local capture parent pid is unavailable")?
        .trim()
        .parse()?;
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let start_ticks = stat
        .rsplit_once(')')
        .context("invalid process stat")?
        .1
        .split_whitespace()
        .nth(19)
        .context("process start time unavailable")?
        .parse()?;
    Ok(ProcessIdentity {
        pid,
        parent,
        start_ticks,
        cgroup: fs::read_to_string(format!("/proc/{pid}/cgroup"))?,
    })
}

fn correlate_agent(
    peer: &ProcessIdentity,
    parent: &ProcessIdentity,
    supervisor: &ProcessIdentity,
    parent_name: &str,
    unit: SupervisorUnit,
) -> Result<String> {
    let supervisor_pid = supervisor.pid;
    if supervisor_pid == 0
        || parent.pid != peer.parent
        || parent.parent != supervisor_pid
        || parent_name.trim() != "codex"
    {
        bail!("local capture Codex parent does not belong to the authenticated supervisor");
    }
    // MainPID is authenticated through the user manager, and all the following
    // relationships/paths come from procfs, never tool-provided identifiers.
    // The parent's name alone does not grant authority: it must be the live
    // direct child of that service and share this exact runtime cgroup.
    let uid = libseatgeist::current_euid()?;
    let unit_root = format!(
        "0::/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/{}",
        unit.name()
    );
    if unit == SupervisorUnit::EnrolledRemote
        && supervisor.cgroup != format!("{unit_root}/supervisor\n")
    {
        bail!("local capture remote supervisor is outside its delegated service cgroup");
    }
    let prefix = format!("{unit_root}/agents/");
    let agent = peer
        .cgroup
        .strip_prefix(&prefix)
        .and_then(|path| path.strip_suffix("/runtime\n"))
        .context("local capture peer is outside a managed Codex runtime")?;
    let agent_prefix = format!("agent-{supervisor_pid}-");
    if !agent.starts_with(&agent_prefix)
        || !agent[agent_prefix.len()..]
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        || peer.cgroup != parent.cgroup
    {
        bail!("local capture agent cgroup does not match its supervised process identity");
    }
    Ok(agent.to_string())
}

async fn authenticate(permission: &Permission, pid: u32) -> Result<(ProcessIdentity, String)> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let before = process_identity(pid)?;
        let digest = crate::sha256_file(&PathBuf::from(format!("/proc/{pid}/exe")))?;
        if !permission.mcp_sha256.contains(&digest) {
            bail!("local capture peer executable is not an approved Seatgeist MCP binary");
        }
        let agent = match permission.required_supervisor()? {
            Some(unit) => authenticate_managed(&before, unit).await?,
            None => format!("local-mcp-{}-{}", before.pid, before.start_ticks),
        };
        if process_identity(pid)? != before {
            bail!("local capture process identity changed during authentication");
        }
        Ok((before, agent))
    })
    .await
    .context("local capture caller authentication timed out")?
}

// Compatibility for existing managed grants only. Standalone permission
// never consults a service manager, parent name or agent roster.
async fn authenticate_managed(before: &ProcessIdentity, unit: SupervisorUnit) -> Result<String> {
    let parent = process_identity(before.parent)?;
    // Codex/AOF deliberately disallow reading /proc/PID/exe. Authenticate
    // its direct-parent relationship using systemd's live MainPID. No
    // operator/control API request or caller-supplied agent name is needed.
    let bus = zbus::Connection::session().await?;
    let manager = zbus::Proxy::new(
        &bus,
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
    )
    .await?;
    let path: zbus::zvariant::OwnedObjectPath = manager.call("GetUnit", &(unit.name(),)).await?;
    let service = zbus::Proxy::new(
        &bus,
        "org.freedesktop.systemd1",
        path.as_str(),
        "org.freedesktop.systemd1.Service",
    )
    .await?;
    let main_pid: u32 = service.get_property("MainPID").await?;
    let supervisor = process_identity(main_pid)?;
    let parent_name = fs::read_to_string(format!("/proc/{}/comm", parent.pid))?;
    let agent = correlate_agent(before, &parent, &supervisor, &parent_name, unit)?;
    if process_identity(parent.pid)? != parent || process_identity(main_pid)? != supervisor {
        bail!("local capture process identity changed during authentication");
    }
    Ok(agent)
}

#[derive(Debug, Clone)]
pub(crate) enum Target {
    Window(WindowInfo),
    Display(MonitorInfo),
}

#[derive(Debug, Clone)]
pub(crate) struct AuthorizedBackend {
    backend: Arc<dyn ScreenBackend>,
    windows: Arc<dyn WindowBackend>,
    app_policy: AppPolicy,
    permission: Permission,
    peer: ProcessIdentity,
    target: Target,
    target_process: Option<ProcessIdentity>,
}

impl AuthorizedBackend {
    pub(crate) async fn new(
        backend: Arc<dyn ScreenBackend>,
        windows: Arc<dyn WindowBackend>,
        app_policy: AppPolicy,
        client: Option<&JournalClientContext>,
        target: Target,
    ) -> Result<Self> {
        let permission = load_permission()?;
        let pid = client
            .and_then(|client| client.pid)
            .context("local capture requires kernel peer credentials")?;
        let (peer, agent) = authenticate(&permission, pid).await?;
        require_target_permission(&permission, &target)?;
        let target_process = match &target {
            Target::Window(window) => Some(process_identity(
                window.pid.context("local capture window pid unavailable")?,
            )?),
            Target::Display(_) => None,
        };
        let result = Self {
            backend,
            windows,
            app_policy,
            permission,
            peer,
            target,
            target_process,
        };
        result.check().await?;
        tracing::info!(
            owner_pid = pid,
            owner_agent = agent,
            "authorized local exact capture"
        );
        Ok(result)
    }

    async fn check(&self) -> Result<()> {
        let current = load_permission()?;
        if current.generation != self.permission.generation
            || current.required_supervisor()? != self.permission.required_supervisor()?
        {
            bail!("local capture permission changed; reopen the explicitly authorized target");
        }
        require_target_permission(&current, &self.target)?;
        let (peer, _) = authenticate(&current, self.peer.pid).await?;
        if peer != self.peer {
            bail!("local capture peer process generation changed");
        }
        let windows = self
            .windows
            .list_windows()
            .await
            .map_err(anyhow::Error::msg)?;
        match &self.target {
            Target::Window(original) => {
                if !current.exact_windows {
                    bail!("local capture exact-window permission is revoked");
                }
                require_window_identity(original, &windows, &self.app_policy)?;
                let process = process_identity(
                    original
                        .pid
                        .context("local capture window pid unavailable")?,
                )?;
                if self.target_process.as_ref() != Some(&process) {
                    bail!("local capture target process generation changed");
                }
            }
            Target::Display(original) => {
                if !current.display_ids.contains(&original.id) {
                    bail!("local capture display permission is revoked or target is not approved");
                }
                let monitors = self
                    .backend
                    .list_monitors()
                    .await
                    .map_err(anyhow::Error::msg)?;
                if !monitors.iter().any(|monitor| monitor == original) {
                    bail!("local capture display identity or layout changed");
                }
                // Fail closed instead of sampling a protected/foreign window,
                // including ones whose precise overlap cannot be established.
                for window in &windows {
                    crate::enforce_app_policy_for_app(
                        &self.app_policy,
                        window.app_id.as_deref(),
                        "local display capture",
                    )?;
                    process_identity(
                        window
                            .pid
                            .context("local display capture window pid unavailable")?,
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn access_error(error: anyhow::Error) -> SeatgeistError {
    SeatgeistError::InvalidRequest(format!("local capture access denied: {error:#}"))
}

#[async_trait]
impl ScreenBackend for AuthorizedBackend {
    async fn capabilities(&self) -> seatgeist_backend::Result<CaptureCapabilities> {
        self.backend.capabilities().await
    }
    async fn list_monitors(&self) -> seatgeist_backend::Result<Vec<MonitorInfo>> {
        self.backend.list_monitors().await
    }
    async fn open_capture(
        &self,
        request: CaptureSessionRequest,
    ) -> seatgeist_backend::Result<Box<dyn CaptureSession>> {
        let matches = match (&self.target, &request.source) {
            (
                Target::Window(window),
                seatgeist_backend::CaptureSource::Window {
                    requested_window_id: Some(id),
                },
            ) => window.id == *id,
            (
                Target::Display(monitor),
                seatgeist_backend::CaptureSource::Monitor {
                    requested_monitor_id: Some(id),
                },
            ) => monitor.id == *id,
            _ => false,
        };
        if !matches {
            return Err(access_error(anyhow::anyhow!(
                "capture request does not match its approved exact target"
            )));
        }
        self.check().await.map_err(access_error)?;
        let session = self.backend.open_capture(request).await?;
        Ok(Box::new(AuthorizedSession {
            session,
            authority: Arc::new(self.clone()),
        }))
    }
}

struct AuthorizedSession {
    session: Box<dyn CaptureSession>,
    authority: Arc<dyn CaptureAuthority>,
}

#[async_trait]
trait CaptureAuthority: Send + Sync {
    async fn check(&self) -> Result<()>;
}

#[async_trait]
impl CaptureAuthority for AuthorizedBackend {
    async fn check(&self) -> Result<()> {
        AuthorizedBackend::check(self).await
    }
}

#[async_trait]
impl CaptureSession for AuthorizedSession {
    fn metadata(&self) -> CaptureSessionMetadata {
        self.session.metadata()
    }
    async fn lifecycle(&self) -> CaptureSessionLifecycle {
        self.session.lifecycle().await
    }
    async fn close(&self) -> seatgeist_backend::Result<()> {
        self.session.close().await
    }
    async fn snapshot(&self, request: FrameRequest) -> seatgeist_backend::Result<CapturedFrame> {
        self.authority.check().await.map_err(access_error)?;
        let frame = self.session.snapshot(request).await?;
        if let Err(error) = self.authority.check().await {
            let _ = fs::remove_file(&frame.screenshot.path);
            return Err(access_error(error));
        }
        Ok(frame)
    }
    async fn wait_for_frame(
        &self,
        request: FrameWaitRequest,
    ) -> seatgeist_backend::Result<FrameWaitResult> {
        let started = std::time::Instant::now();
        loop {
            let frame = self.snapshot(request.frame.clone()).await?;
            let changed = request
                .after_revision
                .as_ref()
                .is_none_or(|revision| revision != &frame.revision);
            if changed || started.elapsed() >= Duration::from_millis(request.timeout_ms) {
                return Ok(FrameWaitResult {
                    frame,
                    changed,
                    timed_out: !changed,
                    elapsed_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn permission() -> Permission {
        Permission {
            version: 1,
            enabled: true,
            generation: "grant-1".into(),
            mcp_sha256: vec![],
            exact_windows: true,
            display_ids: vec!["DP-1".into()],
            client: None,
            supervisor_unit: Some(SupervisorUnit::Desktop),
        }
    }

    fn window() -> WindowInfo {
        WindowInfo {
            id: "window-1".into(),
            title: String::new(),
            app_id: Some("editor".into()),
            pid: Some(42),
            monitor_id: None,
            geometry: None,
        }
    }

    fn monitor(id: &str) -> MonitorInfo {
        MonitorInfo {
            id: id.into(),
            name: Some(id.into()),
            physical_width: 1920,
            physical_height: 1080,
            logical_width: 1920,
            logical_height: 1080,
            scale_factor: 1.0,
            logical_origin_x: 0,
            logical_origin_y: 0,
            transform: None,
        }
    }

    #[test]
    fn permission_requires_an_explicit_unambiguous_client() {
        let mut grant = permission();
        grant.supervisor_unit = None;
        assert!(grant.required_supervisor().is_err());
        grant.client = Some(Client::LocalMcp);
        assert!(grant.required_supervisor().is_err());
        grant.version = 2;
        assert!(require_target_permission(&grant, &Target::Window(window())).is_ok());
        assert!(require_target_permission(&grant, &Target::Display(monitor("DP-1"))).is_ok());
        assert!(require_target_permission(&grant, &Target::Display(monitor("DP-2"))).is_err());
        grant.supervisor_unit = Some(SupervisorUnit::EnrolledRemote);
        assert!(grant.required_supervisor().is_err());
        grant.supervisor_unit = None;
        grant.client = None;
        assert!(grant.required_supervisor().is_err());
    }

    #[tokio::test]
    async fn local_client_authenticates_the_pinned_executable_without_a_supervisor() -> Result<()> {
        use std::process::{Command, Stdio};
        // A small live process with an ordinary parent. Keep this synthetic
        // grant in memory only, and never connect to the desktop.
        let mut child = Command::new("/usr/bin/cat").stdin(Stdio::piped()).spawn()?;
        let mut grant = permission();
        grant.version = 2;
        grant.client = Some(Client::LocalMcp);
        grant.supervisor_unit = None;
        grant.mcp_sha256.push("0".repeat(64));
        let denied = authenticate(&grant, child.id()).await;
        grant.mcp_sha256 = vec![crate::sha256_file(std::path::Path::new("/usr/bin/cat"))?];
        let allowed = authenticate(&grant, child.id()).await;
        // wait() also closes the child's stdin, allowing cat to exit.
        assert!(child.wait()?.success());
        assert!(
            denied
                .expect_err("an unapproved peer must be denied")
                .to_string()
                .contains("not an approved")
        );
        let (peer, _) = allowed?;
        assert_eq!(peer.pid, child.id());
        assert_eq!(peer.parent, std::process::id());
        assert!(authenticate(&grant, peer.pid).await.is_err());
        Ok(())
    }

    #[test]
    fn revoked_and_unapproved_sources_and_implicit_targets_fail_closed() {
        let mut grant = permission();
        assert!(require_target_permission(&grant, &Target::Window(window())).is_ok());
        assert!(require_target_permission(&grant, &Target::Display(monitor("DP-1"))).is_ok());
        assert!(require_target_permission(&grant, &Target::Display(monitor("DP-2"))).is_err());
        grant.enabled = false;
        assert!(require_target_permission(&grant, &Target::Window(window())).is_err());
        for source in [
            libseatgeist::CaptureSourceKind::Window,
            libseatgeist::CaptureSourceKind::Monitor,
            libseatgeist::CaptureSourceKind::VirtualOutput,
        ] {
            assert!(
                require_explicit_target(&libseatgeist::CaptureOpenRequest {
                    source,
                    requested_source_id: None,
                    parent_window: String::new(),
                    timeout_ms: 1000
                })
                .is_err()
            );
        }
    }

    #[test]
    fn protected_and_replaced_windows_are_not_capturable() {
        let original = window();
        let policy = AppPolicy {
            allow: vec![],
            deny: vec!["editor".into()],
        };
        assert!(
            require_window_identity(&original, std::slice::from_ref(&original), &policy).is_err()
        );
        let mut changed = original.clone();
        changed.pid = Some(43);
        assert!(require_window_identity(&original, &[changed], &AppPolicy::default()).is_err());
        assert!(require_window_identity(&original, &[], &AppPolicy::default()).is_err());
    }

    #[test]
    fn permission_document_must_be_owner_only_and_revocation_is_reread() {
        use std::os::unix::fs::PermissionsExt;
        let directory =
            std::env::temp_dir().join(format!("seatgeist-permission-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).expect("valid test grant and process fixture");
        let path = directory.join("permission.json");
        let mut grant = permission();
        fs::write(
            &path,
            serde_json::to_vec(&grant).expect("valid test grant and process fixture"),
        )
        .expect("valid test grant and process fixture");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .expect("valid test grant and process fixture");
        assert!(load_permission_from(&path).is_ok());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))
            .expect("valid test grant and process fixture");
        assert!(load_permission_from(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .expect("valid test grant and process fixture");
        grant.enabled = false;
        fs::write(
            &path,
            serde_json::to_vec(&grant).expect("valid test grant and process fixture"),
        )
        .expect("valid test grant and process fixture");
        assert!(load_permission_from(&path).is_err());
        fs::remove_file(path).expect("valid test grant and process fixture");
        fs::remove_dir(directory).expect("valid test grant and process fixture");
    }

    struct TestAuthority(std::sync::atomic::AtomicU32);
    #[async_trait]
    impl CaptureAuthority for TestAuthority {
        async fn check(&self) -> Result<()> {
            let value = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if value > 0 {
                bail!("revoked");
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn revocation_during_a_frame_prevents_delivery_and_waits_check_again() {
        let output =
            std::env::temp_dir().join(format!("seatgeist-revoked-{}.png", uuid::Uuid::new_v4()));
        fs::write(&output, b"private mock frame").expect("valid test grant and process fixture");
        let backend = seatgeist_testkit::MockScreenBackend::new(
            vec![],
            seatgeist_backend::Screenshot {
                path: output.display().to_string(),
                source_width: 1,
                source_height: 1,
                width: 1,
                height: 1,
            },
        );
        let inner = backend
            .open_capture(CaptureSessionRequest {
                source: seatgeist_backend::CaptureSource::Window {
                    requested_window_id: Some("window-1".into()),
                },
                restore_token_reference: None,
                persist: false,
                consent_parent_window: String::new(),
                open_timeout_ms: 1000,
                default_max_edge: 1600,
            })
            .await
            .expect("valid test grant and process fixture");
        let session = AuthorizedSession {
            session: inner,
            authority: Arc::new(TestAuthority(std::sync::atomic::AtomicU32::new(0))),
        };
        let frame = FrameRequest {
            output: "/unused/mock-permission-frame.png".into(),
            max_edge: Some(100),
            timeout_ms: 1000,
        };
        assert!(session.snapshot(frame.clone()).await.is_err());
        assert!(!output.exists());
        assert_eq!(
            backend
                .snapshot_requests()
                .expect("valid test grant and process fixture")
                .len(),
            1
        );
        assert!(
            session
                .wait_for_frame(FrameWaitRequest {
                    after_revision: None,
                    timeout_ms: 1000,
                    frame
                })
                .await
                .is_err()
        );
        assert_eq!(
            backend
                .snapshot_requests()
                .expect("valid test grant and process fixture")
                .len(),
            1
        );
        assert!(session.close().await.is_ok());
    }

    #[test]
    fn agent_proof_rejects_unknown_supervisor_parent_and_wrong_cgroup() {
        let uid = libseatgeist::current_euid().expect("valid test grant and process fixture");
        for (unit, name, wrong_unit) in [
            (
                SupervisorUnit::Desktop,
                "aof-supervisor.service",
                SupervisorUnit::EnrolledRemote,
            ),
            (
                SupervisorUnit::EnrolledRemote,
                "aof-remote.service",
                SupervisorUnit::Desktop,
            ),
        ] {
            let root =
                format!("0::/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/{name}");
            let cgroup = format!("{root}/agents/agent-10-100-1/runtime\n");
            let supervisor = ProcessIdentity {
                pid: 10,
                parent: 1,
                start_ticks: 1,
                cgroup: format!("{root}/supervisor\n"),
            };
            let parent = ProcessIdentity {
                pid: 20,
                parent: 10,
                start_ticks: 2,
                cgroup: cgroup.clone(),
            };
            let peer = ProcessIdentity {
                pid: 30,
                parent: 20,
                start_ticks: 3,
                cgroup,
            };
            assert_eq!(
                correlate_agent(&peer, &parent, &supervisor, "codex", unit)
                    .expect("valid test grant and process fixture"),
                "agent-10-100-1"
            );
            assert!(correlate_agent(&peer, &parent, &supervisor, "codex", wrong_unit).is_err());
            assert!(correlate_agent(&peer, &parent, &supervisor, "bash", unit).is_err());
            for pid in [0, 11] {
                let mut changed = supervisor.clone();
                changed.pid = pid;
                assert!(correlate_agent(&peer, &parent, &changed, "codex", unit).is_err());
            }
            let mut changed = parent.clone();
            changed.pid = 21;
            assert!(correlate_agent(&peer, &changed, &supervisor, "codex", unit).is_err());
            changed.pid = 20;
            changed.cgroup = format!("{root}/agents/agent-10-101-1/runtime\n");
            assert!(correlate_agent(&peer, &changed, &supervisor, "codex", unit).is_err());
            let mut wrong_leaf = peer.clone();
            wrong_leaf.cgroup = format!("{root}/agents/agent-10-100-1/commands\n");
            changed.cgroup.clone_from(&wrong_leaf.cgroup);
            assert!(correlate_agent(&wrong_leaf, &changed, &supervisor, "codex", unit).is_err());
            if unit == SupervisorUnit::EnrolledRemote {
                let mut wrong_supervisor = supervisor.clone();
                wrong_supervisor.cgroup = "0::/user.slice/session-1.scope\n".into();
                assert!(correlate_agent(&peer, &parent, &wrong_supervisor, "codex", unit).is_err());
            }
        }
    }

    #[test]
    fn grant_selects_only_supported_supervisor_units_and_remote_exact_windows() {
        let mut json =
            serde_json::to_value(permission()).expect("valid test grant and process fixture");
        json["supervisor_unit"] = "aof-remote.service".into();
        let mut remote: Permission =
            serde_json::from_value(json.clone()).expect("valid test grant and process fixture");
        assert_eq!(remote.supervisor_unit, Some(SupervisorUnit::EnrolledRemote));
        assert!(require_target_permission(&remote, &Target::Window(window())).is_ok());
        assert!(require_target_permission(&remote, &Target::Display(monitor("DP-1"))).is_err());
        remote.exact_windows = false;
        assert!(require_target_permission(&remote, &Target::Window(window())).is_err());
        json["supervisor_unit"] = "aof-remote.service-copy".into();
        assert!(serde_json::from_value::<Permission>(json).is_err());
    }
}
