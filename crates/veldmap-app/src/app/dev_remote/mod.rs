//! Opt-in Dev Remote Control bridge (`--dev-remote` / `VELDMAP_DEV_REMOTE=1`,
//! gated behind Cargo feature `dev-remote`).
//!
//! Coordinates the loopback NDJSON TCP listener ([`server`]), multi-frame
//! UI-thread command/input executor ([`executor`]), optional screenshot
//! coordinate grid ([`grid_overlay`]), shared wire types ([`protocol`]), and
//! companion `veldmap-ctl` client ([`client`]).

pub mod client;
mod executor;
mod grid_overlay;
pub mod protocol;
mod server;

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;
use veldmap_core::sync::Wakeup;
use veldmap_storage::StoragePaths;

use self::executor::DevRemoteExecutor;
pub(in crate::app) use self::executor::RemoteRepaintNeed;
use self::server::DevRemoteServer;
use crate::app::VeldmapApp;

/// Runtime activation options parsed from `--dev-remote[=<path>]` and
/// `VELDMAP_DEV_REMOTE` / `VELDMAP_DEV_REMOTE_FILE`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DevRemoteStartup {
    /// Explicit path override for the private discovery JSON file; when `None`,
    /// uses `StoragePaths::dev_remote_discovery_path()`.
    pub discovery_path: Option<PathBuf>,
}

/// Active Dev Remote Control session owned by [`VeldmapApp`].
pub(in crate::app) struct DevRemoteController {
    server: DevRemoteServer,
    executor: DevRemoteExecutor,
}

impl DevRemoteController {
    /// Bind the loopback TCP listener, write the private discovery JSON file,
    /// and construct the UI-thread executor.
    ///
    /// Fails closed (never falling back to a shared world-writable temp dir)
    /// when `storage_paths` is unavailable and no explicit `--dev-remote=<path>`
    /// override was provided.
    pub(in crate::app) fn start(
        startup: &DevRemoteStartup,
        storage_paths: Option<&StoragePaths>,
        egui_ctx: egui::Context,
    ) -> Result<Self, String> {
        let discovery_path = match (&startup.discovery_path, storage_paths) {
            (Some(explicit), _) => explicit.clone(),
            (None, Some(paths)) => paths.dev_remote_discovery_path(),
            (None, None) => {
                return Err(
                    "cannot start dev-remote: platform storage directories unavailable; pass --dev-remote=<path>"
                        .to_owned(),
                );
            }
        };

        // Wake strictly the root viewport (never reading `viewport_stack.last()`
        // from a background thread).
        let wakeup_root: Wakeup = Arc::new(move || {
            egui_ctx.request_repaint_of(egui::ViewportId::ROOT);
        });

        let (server, cmd_rx) = DevRemoteServer::start(discovery_path, Arc::clone(&wakeup_root))?;
        let has_queued = server.has_queued_flag();
        let executor = DevRemoteExecutor::new(cmd_rx, has_queued, wakeup_root);

        Ok(Self { server, executor })
    }

    /// Loopback `127.0.0.1:<port>` label shown in the status bar `[REMOTE]`
    /// tooltip.
    pub(in crate::app) fn endpoint_label(&self) -> &str {
        self.server.endpoint_label()
    }

    /// Repaint need for [`VeldmapApp::schedule_next_repaint`].
    pub(in crate::app) fn repaint_need(&self) -> RemoteRepaintNeed {
        self.executor.repaint_need()
    }

    /// Inject pending synthetic `egui::Event`s inside `App::raw_input_hook`.
    pub(in crate::app) fn on_raw_input(&mut self, raw_input: &mut egui::RawInput) {
        self.executor.on_raw_input(raw_input);
    }

    /// Keep hidden/minimized windows painting while remote commands are pending.
    pub(in crate::app) fn on_logic(&mut self, ctx: &egui::Context, allow_close_in_progress: bool) {
        self.executor.on_logic(ctx, allow_close_in_progress);
    }

    /// Execute mutating semantic commands before frame layout/rendering.
    pub(in crate::app) fn on_ui_pre_layout(
        &mut self,
        app: &mut VeldmapApp,
        ctx: &egui::Context,
    ) -> bool {
        self.executor.on_ui_pre_layout(app, ctx)
    }

    /// Paint optional screenshot grid overlay and advance/complete post-layout
    /// commands.
    pub(in crate::app) fn on_ui_post_layout(
        &mut self,
        app: &mut VeldmapApp,
        ctx: &egui::Context,
    ) -> bool {
        self.executor.on_ui_post_layout(app, ctx)
    }

    /// Deterministic shutdown sequence (never stalls waiting for `App::ui`):
    /// 1. Signal TCP accept/wait loops to stop.
    /// 2. Fail & drop in-flight/queued commands and join PNG encode thread.
    /// 3. Join TCP thread and remove owned discovery file.
    pub(in crate::app) fn shutdown(&mut self) {
        self.server.signal_shutdown();
        self.executor.fail_all_pending_and_join();
        self.server.join_and_cleanup();
    }
}

impl Drop for DevRemoteController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
#[path = "dev_remote_tests.rs"]
mod tests;
