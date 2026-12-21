//! Native zero-root Wayland/Hyprland computer use for Omakai (`computer__*` deferred tools).
//!
//! - Screen capture: `grim` + `hyprctl -j` + pure-Rust JPEG resize and magnified `512×512` crops
//! - Accessibility grounding: bounded read-only AT-SPI2 snapshots (`computer__snapshot`)
//! - Pointer input: pure-Rust `zwlr_virtual_pointer_v1` Wayland wire client + Unix-socket interference guard
//! - Keyboard input: `wtype` with strict key/modifier allowlist (never through a shell)

pub mod a11y;
pub mod capture;
pub mod keyboard;
pub mod preflight;
pub mod tools;
pub mod wayland;

pub use a11y::{
    A11yBackend, A11yElement, A11ySnapshot, AtSpi2Backend, MAX_A11Y_DEPTH, MAX_A11Y_NODES,
    MAX_COLLECTED_A11Y_NODES, SnapshotViewOptions, element_within_window, normalize_a11y_coords,
    sanitize_snapshot_for_window,
};
pub use capture::{
    CROP_OUTPUT_SIZE, CaptureRect, CapturedFrame, CapturedScreen, DEFAULT_CROP_QUALITY,
    DEFAULT_SCREENSHOT_QUALITY, DesktopState, HYPR_SOCKET_TIMEOUT, MonitorInfo, OverlayRect,
    WindowInfo, clamp_window_capture_rect, crop_region_bounds, desktop_bounds, downscale_to_jpeg,
    is_protected_layer_namespace, parse_own_overlay_rects_json, query_own_overlay_rects,
    query_own_overlay_rects_from_socket, query_own_overlay_rects_in, render_crop_512,
    resolve_hyprland_socket_candidates_in, resolve_hyprland_socket_in, window_monitor_bounds,
};
pub use keyboard::{KeyCombo, parse_key_combo, validate_type_text};
pub use omakai_core::config::PointerSpeed;
pub use preflight::{
    MAX_OBSERVED_SESSIONS, MAX_WINDOW_DRIFT_PX, is_terminal_class, is_terminal_window,
    terminal_text_deny_reason,
};
pub use tools::{
    APPROVAL_PENDING_ERROR_MSG, CAPTURE_HIDE_SETTLE_DELAY, ComputerBackend, ComputerHost,
    MAX_RETAINED_FRAMES, OWN_OVERLAY_ERROR_MSG, OWN_WINDOW_ERROR_MSG, OverlayMarkerSpec,
    OverlaySignal, OverlaySink, RETAINED_FRAME_TTL, WaylandBackend, contains_tui_control_command,
    is_omakai_window,
};
pub use wayland::{
    AbsPoint, CursorSampler, INTERFERENCE_ERROR_MSG, INTERFERENCE_THRESHOLD_PX, InterferenceGuard,
    MouseButton, StopToken,
};
