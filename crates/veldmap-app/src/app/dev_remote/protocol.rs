//! Wire protocol types, constant-time bearer token verification, and
//! case-insensitive `egui::Key` parsing for the opt-in Dev Remote Control
//! bridge (`--dev-remote`).

use std::fmt;
use std::path::PathBuf;

use eframe::egui;
use serde::{Deserialize, Serialize};

/// Current Dev Remote Control wire protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum accepted newline-delimited JSON request line (`64 KiB`).
pub const MAX_REQUEST_LINE_BYTES: usize = 64 * 1024;

/// Maximum accepted response line read by `veldmap-ctl` (`1 MiB`).
pub const MAX_RESPONSE_LINE_BYTES: usize = 1024 * 1024;

/// Maximum size of a private `dev-remote.json` discovery file (`16 KiB`).
pub const MAX_DISCOVERY_FILE_BYTES: u64 = 16 * 1024;

/// Maximum UTF-8 byte length accepted by `RemoteCommand::Type`.
pub const MAX_TYPE_TEXT_BYTES: usize = 4096;

/// Maximum frame count accepted by `RemoteCommand::WaitFrames`.
pub const MAX_WAIT_FRAMES: u32 = 600;

/// Minimum logical width accepted by `RemoteCommand::Resize` (matches `main.rs`).
pub const MIN_RESIZE_WIDTH: f32 = 640.0;
/// Minimum logical height accepted by `RemoteCommand::Resize` (matches `main.rs`).
pub const MIN_RESIZE_HEIGHT: f32 = 480.0;
/// Maximum logical width accepted by `RemoteCommand::Resize`.
pub const MAX_RESIZE_WIDTH: f32 = 7680.0;
/// Maximum logical height accepted by `RemoteCommand::Resize`.
pub const MAX_RESIZE_HEIGHT: f32 = 4320.0;

/// Minimum spacing (logical points) for the optional screenshot coordinate grid.
pub const MIN_GRID_STEP: u32 = 50;
/// Maximum spacing (logical points) for the optional screenshot coordinate grid.
pub const MAX_GRID_STEP: u32 = 500;
/// Default spacing (logical points) for the optional screenshot coordinate grid.
pub const DEFAULT_GRID_STEP: u32 = 100;

/// Private session discovery record written atomically (`0600` on Unix) when
/// VeldMap starts with `--dev-remote`.
///
/// Stores only a loopback `port` (never an arbitrary hostname/IP) so clients
/// always connect strictly to `127.0.0.1:<port>`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryRecord {
    pub protocol_version: u32,
    pub pid: u32,
    pub port: u16,
    pub token: String,
}

impl fmt::Debug for DiscoveryRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscoveryRecord")
            .field("protocol_version", &self.protocol_version)
            .field("pid", &self.pid)
            .field("port", &self.port)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Authenticated single-line JSON-RPC request sent by `veldmap-ctl`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteRequest {
    pub token: String,
    pub command: RemoteCommand,
}

impl fmt::Debug for RemoteRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteRequest")
            .field("token", &"[REDACTED]")
            .field("command", &self.command)
            .finish()
    }
}

/// Mouse button selector for synthetic pointer commands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteMouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

impl RemoteMouseButton {
    /// Convert to the corresponding [`egui::PointerButton`].
    pub const fn to_egui(self) -> egui::PointerButton {
        match self {
            Self::Left => egui::PointerButton::Primary,
            Self::Right => egui::PointerButton::Secondary,
            Self::Middle => egui::PointerButton::Middle,
        }
    }
}

/// Scroll delta unit for [`RemoteCommand::Scroll`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteScrollUnit {
    #[default]
    Point,
    Line,
    Page,
}

impl RemoteScrollUnit {
    /// Convert to the corresponding [`egui::MouseWheelUnit`].
    pub const fn to_egui(self) -> egui::MouseWheelUnit {
        match self {
            Self::Point => egui::MouseWheelUnit::Point,
            Self::Line => egui::MouseWheelUnit::Line,
            Self::Page => egui::MouseWheelUnit::Page,
        }
    }
}

/// Keyboard modifier flags for synthetic pointer and key commands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteModifiers {
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub command: bool,
}

impl RemoteModifiers {
    /// Convert to [`egui::Modifiers`], mirroring `ctrl` into `command` on
    /// non-macOS hosts so both VeldMap shortcuts and `egui::TextEdit`
    /// (`Ctrl+A`/`Ctrl+C`/`Ctrl+V`) respond identically.
    pub const fn to_egui(self) -> egui::Modifiers {
        let command = self.command || (!cfg!(target_os = "macos") && self.ctrl);
        egui::Modifiers {
            alt: self.alt,
            ctrl: self.ctrl,
            shift: self.shift,
            mac_cmd: if cfg!(target_os = "macos") {
                self.command
            } else {
                false
            },
            command,
        }
    }

    /// Return `true` when any modifier bit is set.
    pub const fn any(self) -> bool {
        self.alt || self.ctrl || self.shift || self.command
    }
}

/// Remote command dispatched into a running `VeldmapApp` instance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum RemoteCommand {
    /// Health check returning protocol version and server PID.
    Ping,
    /// Return a structured snapshot of current UI, camera, and layer state.
    State,
    /// Capture the full composited window (`egui` + `wgpu` globe) as PNG.
    Screenshot {
        #[serde(default)]
        path: Option<PathBuf>,
        #[serde(default)]
        grid: Option<bool>,
        #[serde(default)]
        grid_step: Option<u32>,
    },
    /// Move the synthetic pointer to logical coordinates `(x, y)`.
    Move { x: f32, y: f32 },
    /// Synthesize a primary/secondary/middle click (or double click) at `(x, y)`.
    Click {
        x: f32,
        y: f32,
        #[serde(default)]
        button: Option<RemoteMouseButton>,
        #[serde(default)]
        double: Option<bool>,
        #[serde(default)]
        modifiers: Option<RemoteModifiers>,
    },
    /// Synthesize a multi-frame pointer drag from `(from_x, from_y)` to `(to_x, to_y)`.
    Drag {
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
        #[serde(default)]
        button: Option<RemoteMouseButton>,
        #[serde(default)]
        steps: Option<u32>,
        #[serde(default)]
        modifiers: Option<RemoteModifiers>,
    },
    /// Synthesize a deterministic mouse-wheel / trackpad scroll at `(x, y)`.
    Scroll {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
        #[serde(default)]
        unit: Option<RemoteScrollUnit>,
        #[serde(default)]
        modifiers: Option<RemoteModifiers>,
    },
    /// Synthesize a single key press + release (e.g. `"Enter"`, `"Escape"`, `"a"`).
    Key {
        key: String,
        #[serde(default)]
        modifiers: Option<RemoteModifiers>,
    },
    /// Inject UTF-8 text into the currently focused `egui` text widget.
    Type { text: String },
    /// Snap the globe camera to a geodetic pose.
    SetCamera {
        lat: f64,
        lon: f64,
        #[serde(default)]
        height_m: Option<f64>,
        #[serde(default)]
        radius_deg: Option<f64>,
        #[serde(default)]
        heading_deg: Option<f64>,
    },
    /// Queue a local raster, vector, or `.veldmap.json` project file for loading.
    OpenPath { path: PathBuf },
    /// Resize the root viewport to `(width, height)` logical points.
    Resize { width: f32, height: f32 },
    /// Wait `count` rendered frames (`1..=600`) for async UI or tile state to settle.
    WaitFrames { count: u32 },
}

/// Single-line JSON-RPC response returned by the dev-remote server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemoteResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<RemoteResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl RemoteResponse {
    /// Construct a successful response wrapping `result`.
    pub const fn ok(result: RemoteResult) -> Self {
        Self {
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    /// Construct an error response with a human-readable message.
    pub fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(message.into()),
        }
    }
}

/// Typed payload returned inside [`RemoteResponse::result`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteResult {
    Pong {
        protocol_version: u32,
        pid: u32,
    },
    State(Box<AppStateSnapshot>),
    Screenshot {
        path: PathBuf,
        width_px: u32,
        height_px: u32,
        pixels_per_point: f32,
        logical_width: f32,
        logical_height: f32,
    },
    Resized {
        logical_width: f32,
        logical_height: f32,
    },
    Ack,
}

/// Logical bounding rectangle (`min_x`, `min_y`, `width`, `height`) in egui points.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LogicalRectSnapshot {
    pub min_x: f32,
    pub min_y: f32,
    pub width: f32,
    pub height: f32,
}

impl LogicalRectSnapshot {
    /// Convert an [`egui::Rect`] into a serializable snapshot.
    pub fn from_egui(rect: egui::Rect) -> Self {
        Self {
            min_x: rect.min.x,
            min_y: rect.min.y,
            width: rect.width(),
            height: rect.height(),
        }
    }
}

/// Sanitized camera pose snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CameraSnapshot {
    pub lat: f64,
    pub lon: f64,
    pub height_m: f64,
    pub heading_deg: f64,
    pub is_flying: bool,
}

/// Sanitized open-panel and modal flags snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelsSnapshot {
    pub layers_panel_open: bool,
    pub inspector_open: bool,
    pub inspector_tab: String,
    pub stac_dialog_open: bool,
    pub band_math_dialog_open: bool,
    pub settings_open: bool,
    pub quick_help_open: bool,
    pub crs_picker_open: bool,
    pub export_png_open: bool,
    pub export_geotiff_open: bool,
    pub measure_active: bool,
    pub vector_edit_active: bool,
    pub swipe_active: bool,
    pub click_inspect_open: bool,
    pub close_guard_prompt_open: bool,
}

/// Sanitized raster layer entry (omits URLs, auth secrets, and credentials).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerStateEntry {
    pub name: String,
    pub visible: bool,
    pub kind: String,
}

/// Sanitized vector layer entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorStateEntry {
    pub name: String,
    pub visible: bool,
    pub feature_count: usize,
    pub dirty: bool,
}

/// Structured live application snapshot returned by [`RemoteCommand::State`].
///
/// Explicitly excludes user settings secrets (`api_key`, `auth_secret`), raw
/// credentialed URLs, and the dev-remote session token.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppStateSnapshot {
    pub logical_width: f32,
    pub logical_height: f32,
    pub pixels_per_point: f32,
    pub globe_rect: Option<LogicalRectSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safe_globe_rect: Option<LogicalRectSnapshot>,
    pub camera: CameraSnapshot,
    pub active_basemap: String,
    pub offline_mode: bool,
    pub offline_locked: bool,
    pub panels: PanelsSnapshot,
    pub raster_layers: Vec<LayerStateEntry>,
    pub vector_layers: Vec<VectorStateEntry>,
    pub status_notice: Option<String>,
    pub gpu_fault: Option<String>,
    pub persistence_fault: Option<String>,
    /// Unified count of all active remote/HTTP operations across basemap,
    /// Sentinel-2/catalog mosaics, DEM mosaics, STAC search, and remote COGs.
    #[serde(default)]
    pub network_active_requests: usize,
    /// Cumulative HTTP response payload bytes received during this session.
    #[serde(default)]
    pub session_received_bytes: u64,
    /// Active UTC date from `SceneClock` (`YYYY-MM-DD`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_date: Option<String>,
    /// Topmost visible live catalog mosaic state (`"ready"`, `"loading"`,
    /// `"too_coarse"`, `"no_clear"`, `"error"`, `"offline"`, `"paused"`), or
    /// `None` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mosaic_state: Option<String>,
    /// Topmost visible live catalog mosaic winning acquisition date (`YYYY-MM-DD`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winning_date: Option<String>,
}

/// Constant-time byte-slice comparison guarded with [`std::hint::black_box`]
/// against compiler short-circuiting.
pub fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Parse a key name case-insensitively into an [`egui::Key`], supporting common
/// shorthand aliases (`"enter"`, `"return"`, `"esc"`, `"del"`, `"up"`, `"space"`,
/// single ASCII letters/digits, `"f1"`..`"f35"`) as well as exact `egui::Key::from_name`.
pub fn parse_egui_key(raw: &str) -> Option<egui::Key> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(key) = egui::Key::from_name(trimmed) {
        return Some(key);
    }

    let lower = trimmed.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "enter" | "return" => Some("Enter"),
        "esc" | "escape" => Some("Escape"),
        "tab" => Some("Tab"),
        "backspace" | "bksp" => Some("Backspace"),
        "del" | "delete" => Some("Delete"),
        "ins" | "insert" => Some("Insert"),
        "space" | "spacebar" | " " => Some("Space"),
        "up" | "arrowup" | "arrow_up" => Some("ArrowUp"),
        "down" | "arrowdown" | "arrow_down" => Some("ArrowDown"),
        "left" | "arrowleft" | "arrow_left" => Some("ArrowLeft"),
        "right" | "arrowright" | "arrow_right" => Some("ArrowRight"),
        "home" => Some("Home"),
        "end" => Some("End"),
        "pageup" | "page_up" | "pgup" => Some("PageUp"),
        "pagedown" | "page_down" | "pgdn" => Some("PageDown"),
        "plus" | "+" => Some("Plus"),
        "minus" | "-" => Some("Minus"),
        "equals" | "=" => Some("Equals"),
        "comma" | "," => Some("Comma"),
        "period" | "." => Some("Period"),
        "slash" | "/" => Some("Slash"),
        "backslash" | "\\" => Some("Backslash"),
        "semicolon" | ";" => Some("Semicolon"),
        "colon" | ":" => Some("Colon"),
        "quote" | "'" => Some("Quote"),
        "backtick" | "`" => Some("Backtick"),
        "openbracket" | "[" => Some("OpenBracket"),
        "closebracket" | "]" => Some("CloseBracket"),
        _ => None,
    };
    if let Some(name) = canonical {
        return egui::Key::from_name(name);
    }

    // Single ASCII letter (`"a"` -> `"A"`) or digit (`"0"` -> `"0"`).
    if lower.len() == 1 {
        let upper = lower.to_ascii_uppercase();
        if let Some(key) = egui::Key::from_name(&upper) {
            return Some(key);
        }
    }

    // Function keys (`"f1"`..`"f35"` -> `"F1"`..`"F35"`).
    if let Some(rest) = lower.strip_prefix('f')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        let upper = format!("F{rest}");
        return egui::Key::from_name(&upper);
    }

    None
}
