//! Compose bounded observations through the same authenticated daemon connection
//! per request. Never reissue an action, including after an observation error.
use super::*;
use libseatgeist::{AccessibilitySnapshotNode, CaptureSessionRequest, WindowInventory};
use std::time::{Duration, Instant};

thread_local! {
    static REQUESTS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}
pub(super) fn count_request() {
    REQUESTS.set(REQUESTS.get().saturating_add(1));
}

pub(super) fn measured(call: impl FnOnce() -> Result<Value>) -> Result<Value> {
    REQUESTS.set(0);
    let start = Instant::now();
    let mut result = call()?;
    result["structuredContent"]["usage"] = json!({
        "mcp_calls":1, "daemon_requests":REQUESTS.get(), "elapsed_ms":start.elapsed().as_millis()
    });
    Ok(result)
}

fn note(result: &mut Value, key: &str, value: Value) {
    result["content"]
        .as_array_mut()
        .expect("tool result content is an array")
        .push(json!({
            "type":"text", "text":format!("{key}={value}")
        }));
    result["structuredContent"][key] = value;
}

fn read_failure(response: &DaemonResponse) -> Value {
    match response {
        DaemonResponse::Error {
            reason_code, kind, ..
        } => json!({"status":"unavailable","kind":kind,"reason":reason_code}),
        _ => json!({"status":"unavailable","reason":"unexpected_response"}),
    }
}

pub(super) fn opening(
    name: &str,
    args: &Value,
    request: DaemonRequest,
    mut send: impl FnMut(DaemonRequest) -> Result<DaemonResponse>,
) -> Result<Value> {
    let inspect = name == "seatgeist.window_session" && args["operation"] == "inspect";
    let first = optional_bool(args, "first_frame")?.unwrap_or(inspect);
    if inspect && !first {
        bail!("inspect requires a frame");
    }
    let attach = optional_bool(args, "include_image")?.unwrap_or(true);
    let edge = optional_u64(args, "max_edge")?;
    if edge.is_some_and(|n| !(1..=2048).contains(&n)) {
        bail!("max_edge must be 1..2048");
    }
    if !first && (edge.is_some() || args.get("include_image").is_some()) {
        bail!("open image options require first_frame=true");
    }
    let DaemonRequest::WindowCaptureOpen(target) = &request else {
        bail!("exact window open required")
    };
    let expected = target
        .requested_window_id
        .clone()
        .context("missing exact window")?;
    let opened = send(request)?;
    let mut result = tool_result_from_daemon(name, &opened, false);
    let DaemonResponse::CaptureSessionStatus(status) = &opened else {
        return Ok(result);
    };
    if !first || !status.active {
        return Ok(result);
    }
    let id = status
        .session_id
        .as_ref()
        .context("missing opened session id")?;
    // Keep every fallible step inside this block so inspect always attempts release.
    let frame =
        if status.sticky_target_bound && status.target_window_id.as_deref() == Some(&expected) {
            capture::core_snapshot_request(&json!({"session_id":id,"max_edge":edge}))
                .and_then(&mut send)
                .and_then(|r| match &r {
                    DaemonResponse::CaptureFrame(f) if &f.session_id == id => Ok(r),
                    DaemonResponse::Error { .. } => Ok(r),
                    _ => bail!("capture returned an unrelated frame"),
                })
        } else {
            Err(anyhow!("expected exact pinned target"))
        };
    let close = if inspect {
        Some(send(DaemonRequest::CaptureSessionClose(
            CaptureSessionRequest {
                session_id: id.clone(),
            },
        )))
    } else {
        None
    };
    if inspect {
        // Do not present an expired status as an active retained lease.
        result = match &frame {
            Ok(response) => tool_result_from_daemon(name, response, attach),
            Err(_) => {
                json!({"content":[{"type":"text","text":"Inspection frame unavailable"}],"isError":true,
                    "structuredContent":{"type":"error","data":{"reason_code":"inspection_frame_unavailable"}}})
            }
        };
        let closed =
            matches!(close,Some(Ok(DaemonResponse::CaptureSessionStatus(ref s))) if !s.active);
        if closed {
            note(
                &mut result,
                "inspection",
                json!({"released":true,"reusable":false}),
            );
        } else {
            result["isError"] = json!(true);
            note(
                &mut result,
                "inspection",
                json!({"released":false,"session_id":id,"next":"Check status and close this session before opening another."}),
            );
        }
    } else {
        match frame {
            Ok(response @ DaemonResponse::CaptureFrame(_)) => {
                let frame = tool_result_from_daemon(name, &response, attach);
                result["structuredContent"]["data"]["latest_revision"] =
                    frame["structuredContent"]["data"]["revision"].clone();
                result["structuredContent"]["first_frame"] =
                    frame["structuredContent"]["data"].clone();
                result["content"]
                    .as_array_mut()
                    .expect("tool result content is an array")
                    .extend(
                        frame["content"]
                            .as_array()
                            .expect("tool result content is an array")
                            .iter()
                            .cloned(),
                    );
            }
            other => {
                let failure = other
                    .as_ref()
                    .map(read_failure)
                    .unwrap_or(json!({"status":"unavailable"}));
                note(&mut result, "first_frame", failure);
            }
        }
    }
    Ok(result)
}

fn launch_delta(before: &WindowInventory, after: &WindowInventory, entry: &str) -> Value {
    let active = |i: &WindowInventory| i.active_window.as_ref().map(|w| w.id.clone());
    let known = |id: &str| before.windows.iter().any(|w| w.id == id);
    let matches = |app: &Option<String>| {
        app.as_deref().is_some_and(|a| {
            a.trim_end_matches(".desktop")
                .eq_ignore_ascii_case(entry.trim_end_matches(".desktop"))
        })
    };
    let new: Vec<_> = after.windows.iter().filter(|w| !known(&w.id)).collect();
    let possible_reuse: Vec<_> = after
        .windows
        .iter()
        .filter(|w| known(&w.id) && matches(&w.app_id))
        .take(5)
        .map(|w| &w.id)
        .collect();
    json!({"revision":after.revision, "active_window":active(after),
        "focus_changed":active(before)!=active(after), "possible_reuse":possible_reuse,
        "new_count":new.len(),"new_windows":new.iter().take(5).map(|w|json!({
            "id":w.id,"app_id":w.app_id,"pid":w.pid,"entry_matches":matches(&w.app_id)
        })).collect::<Vec<_>>(),
        "next":"Observation only. Verify identity before use. Do not relaunch, claim or close candidates."})
}

impl McpServer {
    pub(super) fn inventory(&self) -> Option<WindowInventory> {
        match self
            .send_daemon_request(DaemonRequest::WindowInventory, None)
            .ok()?
        {
            DaemonResponse::WindowInventory(i) => Some(i),
            _ => None,
        }
    }
    pub(super) fn launch_report(
        &self,
        result: &mut Value,
        entry: &str,
        before: Option<WindowInventory>,
    ) {
        if result["structuredContent"]["data"]["reason_code"] == "launch_no_new_window" {
            let delta = before
                .zip(self.inventory())
                .map(|(old, new)| launch_delta(&old, &new, entry))
                .unwrap_or(
                    json!({"status":"unavailable","next":"Check inventory without relaunching."}),
                );
            note(result, "launch_observation", delta);
        }
    }
}

pub(super) fn image_default(request: &DaemonRequest, args: &Value) -> bool {
    if args["observe_after"] == false {
        return false;
    }
    args["visual_wait"].is_string()
        || match request {
            DaemonRequest::ClickPointer(r) => {
                r.session_id.is_some() && r.capture_revision.is_some()
            }
            DaemonRequest::DragPointer(r) => r.session_id.is_some() && r.capture_revision.is_some(),
            _ => false,
        }
}

pub(super) fn visual_wait(args: &Value) -> Result<Option<libseatgeist::VisualWait>> {
    use libseatgeist::VisualWait;
    let baseline = || -> Result<String> {
        optional_string(args, "visual_after_revision")?
            .or(optional_string(args, "capture_revision")?)
            .context("change requires visual_after_revision or capture_revision")
    };
    Ok(match optional_string(args, "visual_wait")?.as_deref() {
        Some("change") => Some(VisualWait::Change {
            after_revision: baseline()?,
        }),
        Some("changed_stable") => Some(VisualWait::ChangedStable {
            after_revision: baseline()?,
        }),
        Some("stable") => Some(VisualWait::Stable),
        Some(_) => bail!("invalid visual_wait"),
        None => None,
    })
}

pub(super) struct ElementWait {
    name: String,
    session: Option<String>,
    timeout: Duration,
}

fn visible<'a>(node: &'a AccessibilitySnapshotNode, name: &str, found: &mut Vec<&'a str>) {
    if node.sensitive {
        return;
    }
    if node.name.as_deref() == Some(name)
        && node.states.iter().any(|s| s == "showing")
        && node.states.iter().any(|s| s == "visible")
    {
        found.push(&node.ref_id);
    }
    for child in &node.children {
        visible(child, name, found);
    }
}

impl ElementWait {
    pub(super) fn parse(args: &Value, request: &DaemonRequest) -> Result<Option<Self>> {
        let Some(name) = optional_string(args, "wait_for_element")? else {
            if args.get("element_timeout_ms").is_some() {
                bail!("element_timeout_ms requires wait_for_element");
            }
            return Ok(None);
        };
        if !request.returns_action()
            || args["observe_after"] == false
            || name.len() > 256
            || name.chars().any(char::is_control)
        {
            bail!("wait_for_element requires an observed action and a short accessible name");
        }
        let session = match request {
            DaemonRequest::ClickPointer(r) => r.session_id.clone(),
            DaemonRequest::DragPointer(r) => r.session_id.clone(),
            DaemonRequest::ScrollPointer(r) => r.session_id.clone(),
            DaemonRequest::MovePointer(r) => r.session_id.clone(),
            DaemonRequest::TypeText(r) => r.session_id.clone(),
            DaemonRequest::KeyCombo(r) => r.session_id.clone(),
            _ => None,
        };
        if session.is_none()
            && !matches!(request, DaemonRequest::AccessibilityRefAction(_))
            && target_window_guard(args)?.is_none()
        {
            bail!("wait_for_element needs a session-bound raw action or exact semantic target");
        }
        let ms = optional_u64(args, "element_timeout_ms")?.unwrap_or(5000);
        if !(1..=10000).contains(&ms) {
            bail!("element_timeout_ms must be 1..10000");
        }
        Ok(Some(Self {
            name,
            session,
            timeout: Duration::from_millis(ms),
        }))
    }

    // Only the daemon's confirmed target or revalidated lease can supply identity.
    fn observe(&self, server: &McpServer, action: &libseatgeist::ActionResult) -> Result<Value> {
        let start = Instant::now();
        let send = |req| -> Result<DaemonResponse> {
            let remaining = self
                .timeout
                .checked_sub(start.elapsed())
                .context("element deadline")?;
            count_request();
            Ok(libseatgeist::transport::send_with_timeout(
                &server.socket,
                &request_envelope(req, None),
                remaining.max(Duration::from_millis(1)),
            )?)
        };
        let (id, pid, app) = if let Some(session_id) = &self.session {
            match send(DaemonRequest::CaptureSessionRenew(CaptureSessionRequest {
                session_id: session_id.clone(),
            }))? {
                DaemonResponse::CaptureSessionStatus(s)
                    if s.active
                        && s.sticky_target_bound
                        && s.session_id.as_ref() == Some(session_id) =>
                {
                    (
                        s.target_window_id.context("missing target")?,
                        s.target_pid,
                        s.target_app_id,
                    )
                }
                r => return Ok(read_failure(&r)),
            }
        } else {
            let w = action
                .observation
                .as_ref()
                .and_then(|o| o.target_window.as_ref())
                .context("no observed target")?;
            (w.id.clone(), w.pid, w.app_id.clone())
        };
        for attempt in 0..6 {
            if start.elapsed() >= self.timeout {
                break;
            }
            let r = send(accessibility_snapshot::snapshot(
                &json!({"window_id":id,"depth":8,"max_nodes":128,"compact":true}),
            )?)?;
            if start.elapsed() >= self.timeout {
                break;
            }
            match r {
                DaemonResponse::AccessibilitySnapshot(s)
                    if s.window.id == id && s.window.pid == pid && s.window.app_id == app =>
                {
                    let mut found = vec![];
                    visible(&s.root, &self.name, &mut found);
                    match found.as_slice() {
                        [reference] => {
                            return Ok(
                                json!({"status":"visible","ref_id":reference,"complete":s.complete}),
                            );
                        }
                        [] => {}
                        _ => return Ok(json!({"status":"ambiguous"})),
                    }
                }
                r => return Ok(read_failure(&r)),
            }
            // Poll promptly for quick updates, then spread reads over the
            // remaining budget. Leave time for the final reply.
            if attempt < 5 {
                let remaining = self.timeout.saturating_sub(start.elapsed());
                let delay = remaining / (6 - attempt);
                std::thread::sleep(if attempt == 0 {
                    delay.min(Duration::from_millis(150))
                } else {
                    delay
                });
            }
        }
        Ok(json!({"status":"unconfirmed","retry":"observe"}))
    }
    pub(super) fn finish(self, server: &McpServer, response: &DaemonResponse, result: &mut Value) {
        if let DaemonResponse::Action(action) = response
            && action.ok
        {
            let state = self
                .observe(server, action)
                .unwrap_or_else(|_| json!({"status":"unavailable","retry":"observe"}));
            note(result, "element_wait", state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn status(active: bool) -> DaemonResponse {
        serde_json::from_value(json!({"type":"capture_session_status","data":{
            "active":active,"opening":false,"session_id":"owned","sticky_target_bound":active,
            "target_window_id":"exact","consent_required":false,"occlusion_possible":false
        }}))
        .expect("valid workflow fixture")
    }
    fn open_request() -> DaemonRequest {
        capture::window_session_request(
            &json!({"operation":"inspect","requested_window_id":"exact"}),
        )
        .expect("valid workflow fixture")
    }
    #[test]
    fn inspect_releases_exact_session_even_on_observation_error() {
        for closed in [true, false] {
            let mut seen = vec![];
            let result = opening(
                "seatgeist.window_session",
                &json!({"operation":"inspect"}),
                open_request(),
                |r| {
                    seen.push(r.method_name());
                    match r {
                        DaemonRequest::WindowCaptureOpen(_) => Ok(status(true)),
                        DaemonRequest::CaptureSnapshot(s) => {
                            assert_eq!(s.session_id, "owned");
                            bail!("read failed")
                        }
                        DaemonRequest::CaptureSessionClose(s) => {
                            assert_eq!(s.session_id, "owned");
                            if !closed {
                                bail!("lost reply")
                            }
                            Ok(status(false))
                        }
                        _ => bail!("unexpected request"),
                    }
                },
            )
            .expect("valid workflow fixture");
            assert_eq!(
                seen,
                [
                    "window_capture_open",
                    "capture_snapshot",
                    "capture_session_close"
                ]
            );
            assert_eq!(result["isError"], true);
            assert_eq!(
                result["structuredContent"]["inspection"]["released"],
                closed
            );
        }
    }

    #[test]
    fn rejected_open_never_reads_or_closes() {
        let mut calls = 0;
        let result = opening(
            "seatgeist.window_session",
            &json!({"operation":"inspect"}),
            open_request(),
            |_| {
                calls += 1;
                Ok(DaemonResponse::Error {
                    disposition: None,
                    kind: libseatgeist::ErrorKind::PolicyDenied,
                    reason_code: None,
                    message: "denied".into(),
                })
            },
        )
        .expect("valid workflow fixture");
        assert_eq!(calls, 1);
        assert_eq!(result["isError"], true);
    }
    #[test]
    fn first_frame_keeps_lease_and_reports_revision() {
        let args =
            json!({"operation":"open","first_frame":true,"include_image":false,"max_edge":400});
        let result = opening(
            "seatgeist.window_session",
            &args,
            open_request(),
            |r| match r {
                DaemonRequest::WindowCaptureOpen(_) => Ok(status(true)),
                DaemonRequest::CaptureSnapshot(s) => {
                    assert_eq!(s.max_edge, Some(400));
                    Ok(DaemonResponse::CaptureFrame(
                        libseatgeist::CaptureFrameResult {
                            session_id: s.session_id,
                            revision: "abc".into(),
                            sequence: 1,
                            complete: true,
                            damage_present: false,
                            screenshot: crate::tests::sample_screenshot_info(
                                "kwin_screenshot2_window",
                            ),
                        },
                    ))
                }
                _ => bail!("session must remain open"),
            },
        )
        .expect("valid workflow fixture");
        let data = &result["structuredContent"];
        assert_eq!(data["data"]["latest_revision"], "abc");
        assert_eq!(data["first_frame"]["session_id"], "owned");
    }

    #[test]
    fn preview_actions_default_to_a_frame_and_validate_wait_before_dispatch() {
        let mut args = json!({"button":"left","x":12,"y":12,"coordinate_space":"capture_output","session_id":"owned","capture_revision":"r"});
        let req = daemon_request_for_tool("seatgeist.click_pointer", &args)
            .expect("valid workflow fixture");
        assert!(image_attachment_requested(&req, &args).expect("valid workflow fixture"));
        let options = response_options_for_request(&req, &args)
            .expect("valid workflow fixture")
            .expect("valid workflow fixture")
            .post_action
            .expect("valid workflow fixture");
        assert_eq!(
            options.image.expect("valid workflow fixture").visual_wait,
            Some(libseatgeist::VisualWait::Stable)
        );
        args["visual_wait"] = json!("changed_stable");
        assert!(
            matches!(visual_wait(&args).expect("valid workflow fixture"),Some(libseatgeist::VisualWait::ChangedStable{after_revision}) if after_revision=="r")
        );
        args["include_image"] = json!(false);
        assert!(response_options_for_request(&req, &args).is_err());
        assert!(!image_attachment_requested(&req, &args).expect("valid workflow fixture"));
        assert!(visual_wait(&json!({"visual_wait":"change"})).is_err());
        assert!(visual_wait(&json!({"visual_wait":"unknown"})).is_err());
    }
    #[test]
    fn launch_delta_distinguishes_new_from_existing_without_titles() {
        let window = |id: &str, app: &str| libseatgeist::WindowInfo {
            id: id.into(),
            app_id: Some(app.into()),
            title: "PRIVATE".into(),
            pid: Some(1),
            monitor_id: None,
            geometry: None,
        };
        let old = window("1", "app");
        let before = WindowInventory {
            revision: "a".into(),
            active_window: Some(old.clone()),
            windows: vec![old],
            semantic_handles: vec![],
        };
        let mut after = before.clone();
        after.windows.push(window("2", "other"));
        after.active_window = None;
        after.revision = "b".into();
        let d = launch_delta(&before, &after, "app.desktop");
        assert_eq!(d["new_count"], 1);
        assert_eq!(d["focus_changed"], true);
        assert_eq!(d["possible_reuse"], json!(["1"]));
        assert_eq!(d["new_windows"][0]["entry_matches"], false);
        assert!(!d.to_string().contains("PRIVATE"));
    }

    #[test]
    fn element_requires_showing_visible_and_non_sensitive() {
        let mut node:AccessibilitySnapshotNode=serde_json::from_value(json!({
            "ref_id":"qualified","role":"button","name":"Done","value_truncated":false,
            "sensitive":false,"states":["visible"],"actions":[],"children_count":0,"subtree_truncated":false
        })).expect("valid workflow fixture");
        let count = |n: &AccessibilitySnapshotNode| {
            let mut refs = vec![];
            visible(n, "Done", &mut refs);
            refs.len()
        };
        assert_eq!(count(&node), 0);
        node.states.push("showing".into());
        assert_eq!(count(&node), 1);
        node.sensitive = true;
        assert_eq!(count(&node), 0);
    }
}
