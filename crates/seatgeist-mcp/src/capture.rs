use anyhow::{Result, bail};
use libseatgeist::{
    CaptureOpenRequest, CaptureSessionRequest, CaptureSnapshotRequest, CaptureSourceKind,
    CaptureWaitRequest, DEFAULT_REMOTE_DESKTOP_SESSION_TIMEOUT_MS,
    DEFAULT_WAIT_FOR_CHANGE_TIMEOUT_MS, DaemonRequest, WindowCaptureOpenRequest,
    WindowInventoryWaitRequest,
};
use serde_json::{Value, json};

use super::{
    object_schema, optional_output_path, optional_string, optional_u64, required_string, tool,
    u64_to_u32,
};

pub(crate) fn core_snapshot_request(arguments: &Value) -> Result<DaemonRequest> {
    snapshot_request(
        arguments,
        required_string(arguments, "session_id")?,
        "window-snapshot",
    )
}

pub(crate) fn core_wait_request(arguments: &Value) -> Result<DaemonRequest> {
    wait_request(
        arguments,
        required_string(arguments, "session_id")?,
        "window-wait",
    )
}

pub(crate) fn window_session_request(arguments: &Value) -> Result<DaemonRequest> {
    match optional_string(arguments, "operation")?
        .unwrap_or_else(|| "status".to_string())
        .as_str()
    {
        "open" | "inspect" => core_open_request(arguments),
        "status" => Ok(DaemonRequest::CaptureSessionStatus),
        "inventory" => Ok(DaemonRequest::WindowInventory),
        "wait_inventory" => Ok(DaemonRequest::WindowInventoryWait(
            WindowInventoryWaitRequest {
                after_revision: required_string(arguments, "after_revision")?,
                timeout_ms: optional_u64(arguments, "timeout_ms")?
                    .unwrap_or(DEFAULT_WAIT_FOR_CHANGE_TIMEOUT_MS),
            },
        )),
        "renew" => renew_request(arguments),
        "close" => Ok(DaemonRequest::CaptureSessionClose(CaptureSessionRequest {
            session_id: required_string(arguments, "session_id")?,
        })),
        operation => bail!("unsupported window_session operation: {operation}"),
    }
}

fn core_open_request(arguments: &Value) -> Result<DaemonRequest> {
    Ok(DaemonRequest::WindowCaptureOpen(WindowCaptureOpenRequest {
        requested_window_id: Some(required_string(arguments, "requested_window_id")?),
        parent_window: String::new(),
        timeout_ms: optional_u64(arguments, "timeout_ms")?
            .unwrap_or(DEFAULT_REMOTE_DESKTOP_SESSION_TIMEOUT_MS),
    }))
}

pub(crate) fn open_request(arguments: &Value) -> Result<DaemonRequest> {
    Ok(DaemonRequest::WindowCaptureOpen(WindowCaptureOpenRequest {
        requested_window_id: Some(required_string(arguments, "requested_window_id")?),
        parent_window: optional_string(arguments, "parent_window")?.unwrap_or_default(),
        timeout_ms: optional_u64(arguments, "timeout_ms")?
            .unwrap_or(DEFAULT_REMOTE_DESKTOP_SESSION_TIMEOUT_MS),
    }))
}

pub(crate) fn generic_open_request(arguments: &Value) -> Result<DaemonRequest> {
    let source = match required_string(arguments, "source")?.as_str() {
        "window" => CaptureSourceKind::Window,
        "monitor" => CaptureSourceKind::Monitor,
        "virtual_output" => bail!(
            "noninteractive virtual-output capture is unavailable; no portal chooser was opened"
        ),
        source => bail!("unsupported retained capture source: {source}"),
    };
    Ok(DaemonRequest::CaptureOpen(CaptureOpenRequest {
        source,
        requested_source_id: Some(required_string(arguments, "requested_source_id")?),
        parent_window: optional_string(arguments, "parent_window")?.unwrap_or_default(),
        timeout_ms: optional_u64(arguments, "timeout_ms")?
            .unwrap_or(DEFAULT_REMOTE_DESKTOP_SESSION_TIMEOUT_MS),
    }))
}

pub(crate) fn expert_snapshot_request(arguments: &Value) -> Result<DaemonRequest> {
    snapshot_request(
        arguments,
        required_string(arguments, "session_id")?,
        "window-snapshot",
    )
}

pub(crate) fn expert_wait_request(arguments: &Value) -> Result<DaemonRequest> {
    wait_request(
        arguments,
        required_string(arguments, "session_id")?,
        "window-wait",
    )
}

pub(crate) fn close_request(arguments: &Value) -> Result<DaemonRequest> {
    Ok(DaemonRequest::CaptureSessionClose(CaptureSessionRequest {
        session_id: required_string(arguments, "session_id")?,
    }))
}

pub(crate) fn renew_request(arguments: &Value) -> Result<DaemonRequest> {
    Ok(DaemonRequest::CaptureSessionRenew(CaptureSessionRequest {
        session_id: required_string(arguments, "session_id")?,
    }))
}

fn snapshot_request(arguments: &Value, session_id: String, kind: &str) -> Result<DaemonRequest> {
    Ok(DaemonRequest::CaptureSnapshot(CaptureSnapshotRequest {
        session_id,
        output: optional_output_path(arguments, "output", kind)?,
        max_edge: optional_u64(arguments, "max_edge")?
            .map(u64_to_u32)
            .transpose()?,
        timeout_ms: optional_u64(arguments, "timeout_ms")?.unwrap_or(1_500),
    }))
}

fn wait_request(arguments: &Value, session_id: String, kind: &str) -> Result<DaemonRequest> {
    Ok(DaemonRequest::CaptureWait(CaptureWaitRequest {
        session_id,
        after_revision: optional_string(arguments, "after_revision")?,
        output: optional_output_path(arguments, "output", kind)?,
        max_edge: optional_u64(arguments, "max_edge")?
            .map(u64_to_u32)
            .transpose()?,
        timeout_ms: optional_u64(arguments, "timeout_ms")?
            .unwrap_or(DEFAULT_WAIT_FOR_CHANGE_TIMEOUT_MS),
    }))
}

pub(crate) fn window_session_tool() -> Value {
    tool(
        "seatgeist.window_session",
        "Window Session",
        "Use inspect for one image with automatic session release. Use open with first_frame=true for an actionable preview. Also supports inventory, wait_inventory, renew and close. Successful snapshots and session-bound actions keep live exact leases renewed; idle sessions expire after 30 minutes. Status reports preview_max_edge and is the default operation.",
        object_schema(
            vec![
                (
                    "operation",
                    json!({"type": "string", "enum": ["inventory", "wait_inventory", "open", "inspect", "status", "renew", "close"], "description": "Inventory returns windows plus an opaque revision; wait_inventory blocks until that revision changes or times out. Session status is the default."}),
                ),
                (
                    "session_id",
                    json!({"type": "string", "description": "Required for renew or close; use the id returned by open or status."}),
                ),
                (
                    "first_frame",
                    json!({"type":"boolean","description":"Return the first actionable preview and revision with open. Implicit for inspect."}),
                ),
                (
                    "include_image",
                    json!({"type":"boolean","description":"Attach PNG with first_frame. Defaults to true."}),
                ),
                (
                    "max_edge",
                    json!({"type":"integer","minimum":1,"maximum":2048}),
                ),
                (
                    "requested_window_id",
                    json!({"type": "string", "description": "Exact KWin UUID required for open and inspect. The daemon policy-checks and pins it, then uses authorized KWin exact-window screenshots without a chooser."}),
                ),
                (
                    "parent_window",
                    json!({"type": "string", "description": "Compatibility-only portal parent identifier; ignored by core exact-window opens."}),
                ),
                (
                    "timeout_ms",
                    json!({"type": "integer", "minimum": 1, "maximum": 300000, "description": "Bounded open or inventory-wait timeout."}),
                ),
                (
                    "after_revision",
                    json!({"type": "string", "description": "Required for wait_inventory; use the revision returned by inventory or the previous wait."}),
                ),
            ],
            vec![],
        ),
    )
}

pub(crate) fn core_snapshot_schema() -> Value {
    object_schema(
        vec![
            (
                "session_id",
                json!({"type": "string", "description": "Required retained window-session id returned by window_session open or status."}),
            ),
            (
                "output",
                json!({"type": "string", "description": "Optional PNG output path; a private runtime path is generated when omitted."}),
            ),
            (
                "max_edge",
                json!({"type": "integer", "minimum": 1, "maximum": 2048, "description": "Maximum output edge, capped by the daemon's preview_max_edge reported in window_session status. Omit to use that limit."}),
            ),
            (
                "include_image",
                json!({"type": "boolean", "description": "Attach the bounded PNG to this MCP result. Defaults to true."}),
            ),
            (
                "timeout_ms",
                json!({"type": "integer", "minimum": 1, "maximum": 30000, "description": "Frame acquisition timeout."}),
            ),
        ],
        vec!["session_id"],
    )
}

pub(crate) fn core_wait_schema() -> Value {
    object_schema(
        vec![
            (
                "session_id",
                json!({"type": "string", "description": "Required retained window-session id returned by window_session open or status."}),
            ),
            (
                "after_revision",
                json!({"type": "string", "description": "Return changed=true only for content newer than this revision."}),
            ),
            (
                "output",
                json!({"type": "string", "description": "Optional PNG output path."}),
            ),
            (
                "max_edge",
                json!({"type": "integer", "minimum": 1, "maximum": 2048}),
            ),
            (
                "timeout_ms",
                json!({"type": "integer", "minimum": 1, "maximum": 30000}),
            ),
            (
                "include_image",
                json!({"type": "boolean", "description": "Attach the latest bounded PNG. Defaults to true."}),
            ),
        ],
        vec!["session_id"],
    )
}

pub(crate) fn open_tool() -> Value {
    tool(
        "seatgeist.window_capture_open",
        "Window Capture Open",
        "Open an exact KWin window UUID from inventory without a chooser, under revocable local-capture permission. Missing IDs are rejected, never replaced by a portal picker. Exact sessions are owner-scoped and parallel.",
        object_schema(
            vec![
                (
                    "first_frame",
                    json!({"type":"boolean","description":"Return the first actionable preview and revision with open. Implicit for inspect."}),
                ),
                (
                    "include_image",
                    json!({"type":"boolean","description":"Attach PNG with first_frame. Defaults to true."}),
                ),
                (
                    "max_edge",
                    json!({"type":"integer","minimum":1,"maximum":2048}),
                ),
                (
                    "requested_window_id",
                    json!({"type": "string", "description": "Required exact KWin window UUID from inventory. No active-window guessing or chooser fallback."}),
                ),
                (
                    "parent_window",
                    json!({"type": "string", "description": "Legacy compatibility field; exact local capture never opens a chooser."}),
                ),
                (
                    "timeout_ms",
                    json!({"type": "integer", "minimum": 1, "maximum": 300000}),
                ),
            ],
            vec!["requested_window_id"],
        ),
    )
}

pub(crate) fn generic_open_tool() -> Value {
    tool(
        "seatgeist.capture_open",
        "Retained Capture Open",
        "Open one exact window UUID or operator-approved display ID without a picker, under revocable local-capture permission. Missing or unapproved targets fail closed. Monitor sessions are observation-only; virtual outputs are unavailable.",
        object_schema(
            vec![
                (
                    "source",
                    json!({"type": "string", "enum": ["window", "monitor"], "description": "Explicit local capture source, never a chooser request."}),
                ),
                (
                    "requested_source_id",
                    json!({"type": "string", "description": "Required exact KWin window UUID or approved display ID from list_monitors. Missing IDs are rejected without a popup."}),
                ),
                (
                    "parent_window",
                    json!({"type": "string", "description": "Legacy compatibility field; no portal consent is requested."}),
                ),
                (
                    "timeout_ms",
                    json!({"type": "integer", "minimum": 1, "maximum": 300000}),
                ),
            ],
            vec!["source", "requested_source_id"],
        ),
    )
}

pub(crate) fn status_tool() -> Value {
    tool(
        "seatgeist.capture_session_status",
        "Capture Session Status",
        "Inspect the daemon-retained capture session without opening a portal dialog or acquiring a new frame.",
        object_schema(vec![], vec![]),
    )
}

pub(crate) fn renew_tool() -> Value {
    tool(
        "seatgeist.capture_session_renew",
        "Capture Session Renew",
        "Extend the bounded lifetime of a still-live, identity-validated pinned interaction target without opening a portal dialog or sending input.",
        object_schema(
            vec![("session_id", json!({"type": "string"}))],
            vec!["session_id"],
        ),
    )
}

pub(crate) fn snapshot_tool() -> Value {
    tool(
        "seatgeist.capture_snapshot",
        "Capture Snapshot",
        "Read one bounded PNG from an existing retained window stream and return its content revision.",
        frame_schema(false),
    )
}

pub(crate) fn wait_tool() -> Value {
    tool(
        "seatgeist.capture_wait",
        "Capture Wait",
        "Wait for a retained window stream to produce content newer than an optional revision and return explicit changed/timeout metadata.",
        frame_schema(true),
    )
}

pub(crate) fn close_tool() -> Value {
    tool(
        "seatgeist.capture_session_close",
        "Capture Session Close",
        "Close the named daemon-retained capture session and release its PipeWire and portal resources.",
        object_schema(
            vec![("session_id", json!({"type": "string"}))],
            vec!["session_id"],
        ),
    )
}

fn frame_schema(include_revision: bool) -> Value {
    let mut properties = vec![
        (
            "session_id",
            json!({"type": "string", "description": "Id returned by window_capture_open or capture_session_status."}),
        ),
        (
            "output",
            json!({"type": "string", "description": "Optional PNG output path; a private runtime path is generated when omitted."}),
        ),
        (
            "max_edge",
            json!({"type": "integer", "minimum": 1, "maximum": 2048, "description": "Maximum output edge, additionally capped by daemon safety configuration."}),
        ),
        (
            "timeout_ms",
            json!({"type": "integer", "minimum": 1, "maximum": 30000}),
        ),
        (
            "include_image",
            json!({"type": "boolean", "description": "Attach the bounded PNG to this MCP result. Defaults to true."}),
        ),
    ];
    if include_revision {
        properties.push((
            "after_revision",
            json!({"type": "string", "description": "Optional last-seen content revision."}),
        ));
    }
    object_schema(properties, vec!["session_id"])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn omitted_targets_never_turn_into_portal_requests() {
        assert!(open_request(&json!({})).is_err());
        assert!(generic_open_request(&json!({"source":"window"})).is_err());
        assert!(generic_open_request(&json!({"source":"monitor"})).is_err());
        assert!(generic_open_request(&json!({"source":"virtual_output"})).is_err());
        assert!(open_request(&json!({"requested_window_id":"exact-uuid"})).is_ok());
        assert!(
            generic_open_request(&json!({"source":"monitor", "requested_source_id":"DP-1"}))
                .is_ok()
        );
    }
}
