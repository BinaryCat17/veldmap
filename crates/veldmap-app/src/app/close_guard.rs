//! Pure dirty-state close & destructive-action guard (`CloseGuard`) wired
//! into `eframe::App::logic(ctx, frame)` (handling minimized/occluded close
//! requests where `eframe 0.37` skips `App::ui`) as well as workspace-replacing
//! transitions (`apply_loaded_project`, `VectorEdit::Remove`).

use std::path::PathBuf;

use crate::storage::project::ProjectFile;
use crate::ui::tools::vector_editor::UnsavedChangesPrompt;
use crate::vectors::VectorLayerId;

/// Destructive or workspace-replacing action intercepted by [`CloseGuard`] when
/// one or more edited vector layers have unsaved boundary changes.
#[derive(Clone, Debug)]
pub(super) enum PendingDestructiveAction {
    CloseApp,
    NewWorkspace,
    ApplyProject {
        project: Box<ProjectFile>,
        source_path: PathBuf,
    },
    RemoveVectorLayer {
        id: VectorLayerId,
    },
}

impl PendingDestructiveAction {
    fn prompt_title(&self) -> &'static str {
        match self {
            Self::CloseApp => "Unsaved Boundary Edits — Close VeldMap?",
            Self::NewWorkspace => "Unsaved Boundary Edits — New Workspace?",
            Self::ApplyProject { .. } => "Unsaved Boundary Edits — Load Project?",
            Self::RemoveVectorLayer { .. } => "Unsaved Boundary Edits — Remove Layer?",
        }
    }

    fn discard_button_label(&self) -> &'static str {
        match self {
            Self::CloseApp => "Discard & Close",
            Self::NewWorkspace => "Discard & New Workspace",
            Self::ApplyProject { .. } => "Discard & Load Project",
            Self::RemoveVectorLayer { .. } => "Discard & Remove",
        }
    }

    /// Return the specific vector layer being removed, if this action only
    /// affects a single layer.
    #[cfg(test)]
    pub(super) const fn target_vector_id(&self) -> Option<VectorLayerId> {
        match self {
            Self::RemoveVectorLayer { id } => Some(*id),
            Self::CloseApp | Self::NewWorkspace | Self::ApplyProject { .. } => None,
        }
    }
}

/// Pure decision emitted by [`CloseGuard::on_close_requested`] inside
/// `eframe::App::logic`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CloseDecision {
    /// Proceed with closing the OS window (no unsaved edits, or user already
    /// confirmed discard/save).
    AllowClose,
    /// Intercept the close via `ViewportCommand::CancelClose`, un-minimize /
    /// focus the window, and display the unsaved-changes confirmation modal.
    CancelCloseAndPrompt,
}

/// Pure, unit-tested state machine guarding window close, project loads, and
/// dirty vector layer removal.
#[derive(Default)]
pub(super) struct CloseGuard {
    pending: Option<PendingDestructiveAction>,
    allow_close_now: bool,
    resume_after_save: bool,
}

impl CloseGuard {
    /// Evaluate an OS window close request (`ctx.input(|i| i.viewport().close_requested())`)
    /// inside `eframe::App::logic`.
    pub(super) fn on_close_requested(&mut self, has_unsaved_edits: bool) -> CloseDecision {
        if self.allow_close_now || !has_unsaved_edits {
            return CloseDecision::AllowClose;
        }
        self.pending = Some(PendingDestructiveAction::CloseApp);
        self.resume_after_save = false;
        CloseDecision::CancelCloseAndPrompt
    }

    /// Guard a workspace-replacing or layer-removing action.
    ///
    /// Returns `Some(action)` to execute immediately when `is_dirty == false`;
    /// otherwise parks `action` and returns `None` so the confirmation modal is
    /// shown.
    pub(super) fn request_action(
        &mut self,
        action: PendingDestructiveAction,
        is_dirty: bool,
    ) -> Option<PendingDestructiveAction> {
        if !is_dirty {
            return Some(action);
        }
        self.pending = Some(action);
        self.resume_after_save = false;
        None
    }

    /// Return the presentation-only modal DTO when a destructive action is
    /// awaiting user confirmation.
    pub(super) fn prompt(&self, dirty_layer_names: Vec<String>) -> Option<UnsavedChangesPrompt> {
        let pending = self.pending.as_ref()?;
        Some(UnsavedChangesPrompt {
            title: pending.prompt_title().to_owned(),
            action_label: pending.discard_button_label().to_owned(),
            dirty_layer_names,
        })
    }

    /// Borrow the parked destructive action, if any.
    pub(super) fn pending(&self) -> Option<&PendingDestructiveAction> {
        self.pending.as_ref()
    }

    /// Whether the guard is currently awaiting completion of a modal-triggered
    /// Save before resuming the parked action.
    pub(super) const fn is_resuming_after_save(&self) -> bool {
        self.resume_after_save
    }

    /// Mark that the user chose `"Save"` from the modal and any parked action
    /// should automatically resume once the save completes cleanly.
    pub(super) fn mark_resume_after_save(&mut self) {
        if self.pending.is_some() {
            self.resume_after_save = true;
        }
    }

    /// Called after a save completes cleanly: if the user initiated Save from
    /// the modal and no dirty layers remain for the parked action, release the
    /// parked action for immediate execution.
    pub(super) fn take_resumed_after_save(
        &mut self,
        still_dirty_for_pending: bool,
    ) -> Option<PendingDestructiveAction> {
        if !self.resume_after_save || still_dirty_for_pending {
            return None;
        }
        self.resume_after_save = false;
        let action = self.pending.take()?;
        if matches!(action, PendingDestructiveAction::CloseApp) {
            self.allow_close_now = true;
        }
        Some(action)
    }

    /// Clear `resume_after_save` if the user cancelled or failed a Save dialog
    /// (keeping the modal open or returning safely to editing).
    pub(super) fn clear_resume_after_save(&mut self) {
        self.resume_after_save = false;
    }

    /// User confirmed discarding unsaved edits: release the parked action and
    /// allow immediate window close if it was [`PendingDestructiveAction::CloseApp`].
    pub(super) fn confirm_discard(&mut self) -> Option<PendingDestructiveAction> {
        self.resume_after_save = false;
        let action = self.pending.take()?;
        if matches!(action, PendingDestructiveAction::CloseApp) {
            self.allow_close_now = true;
        }
        Some(action)
    }

    /// User cancelled the modal: abort the destructive action and return to
    /// editing with all unsaved edits preserved.
    pub(super) fn cancel(&mut self) {
        self.pending = None;
        self.resume_after_save = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_guard_cancels_close_when_dirty_and_allows_after_discard_or_save() {
        let mut guard = CloseGuard::default();

        // Clean workspace closes immediately.
        assert_eq!(guard.on_close_requested(false), CloseDecision::AllowClose);
        assert!(guard.prompt(vec![]).is_none());

        // Dirty workspace cancels close and opens confirmation prompt.
        assert_eq!(
            guard.on_close_requested(true),
            CloseDecision::CancelCloseAndPrompt
        );
        let prompt = guard
            .prompt(vec!["Parcels".to_owned()])
            .expect("prompt active");
        assert!(prompt.title.contains("Close"));
        assert_eq!(prompt.dirty_layer_names, vec!["Parcels".to_owned()]);

        // Cancel returns cleanly and keeps future close requests guarded.
        guard.cancel();
        assert!(guard.prompt(vec![]).is_none());
        assert_eq!(
            guard.on_close_requested(true),
            CloseDecision::CancelCloseAndPrompt
        );

        // Confirm discard releases CloseApp and allows subsequent close.
        let discarded = guard.confirm_discard();
        assert!(matches!(
            discarded,
            Some(PendingDestructiveAction::CloseApp)
        ));
        assert_eq!(guard.on_close_requested(true), CloseDecision::AllowClose);
    }

    #[test]
    fn close_guard_intercepts_remove_vector_layer_and_resumes_after_save() {
        let mut guard = CloseGuard::default();
        let id = VectorLayerId::from_raw_for_test(7);

        // Clean layer removes immediately without prompting.
        let immediate =
            guard.request_action(PendingDestructiveAction::RemoveVectorLayer { id }, false);
        assert!(matches!(
            immediate,
            Some(PendingDestructiveAction::RemoveVectorLayer { id: got }) if got == id
        ));

        // Dirty layer parks action until saved or discarded.
        assert!(
            guard
                .request_action(PendingDestructiveAction::RemoveVectorLayer { id }, true)
                .is_none()
        );
        assert_eq!(guard.pending().and_then(|a| a.target_vector_id()), Some(id));

        // Save flow: if still dirty, do not resume yet; once clean, resume!
        guard.mark_resume_after_save();
        assert!(guard.take_resumed_after_save(true).is_none());
        let resumed = guard.take_resumed_after_save(false);
        assert!(matches!(
            resumed,
            Some(PendingDestructiveAction::RemoveVectorLayer { id: got }) if got == id
        ));
        assert!(guard.pending().is_none());
    }

    #[test]
    fn close_guard_intercepts_new_workspace_when_dirty_and_runs_immediately_when_clean() {
        let mut guard = CloseGuard::default();

        // Clean (or inline-draft-only) workspace executes NewWorkspace immediately.
        let immediate = guard.request_action(PendingDestructiveAction::NewWorkspace, false);
        assert!(matches!(
            immediate,
            Some(PendingDestructiveAction::NewWorkspace)
        ));
        assert!(guard.pending().is_none());

        // Dirty file-backed vector parks NewWorkspace and exposes prompt.
        assert!(
            guard
                .request_action(PendingDestructiveAction::NewWorkspace, true)
                .is_none()
        );
        let prompt = guard
            .prompt(vec!["Parcels.gpkg".to_owned()])
            .expect("new workspace prompt");
        assert!(prompt.title.contains("New Workspace"));
        assert_eq!(prompt.action_label, "Discard & New Workspace");
        assert_eq!(prompt.dirty_layer_names, vec!["Parcels.gpkg".to_owned()]);

        // Confirm discard releases NewWorkspace cleanly.
        assert!(matches!(
            guard.confirm_discard(),
            Some(PendingDestructiveAction::NewWorkspace)
        ));
        assert!(guard.pending().is_none());
    }

    #[test]
    fn close_guard_intercepts_egui_viewport_close_requested_with_cancel_close() {
        use eframe::egui;

        let ctx = egui::Context::default();
        let mut guard = CloseGuard::default();

        let mut raw = egui::RawInput::default();
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);

        let mut out = ctx.run_ui(raw, |ui| {
            let close_req = ui.ctx().input(|i| i.viewport().close_requested());
            assert!(
                close_req,
                "simulated OS close event must set close_requested"
            );
            if guard.on_close_requested(true) == CloseDecision::CancelCloseAndPrompt {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
        });
        out.textures_delta.clear();

        let root_cmds = &out
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .expect("root viewport output")
            .commands;
        assert!(
            root_cmds
                .iter()
                .any(|c| matches!(c, egui::ViewportCommand::CancelClose)),
            "CancelClose command must be emitted when dirty edits exist: {root_cmds:?}"
        );
        assert!(guard.prompt(vec!["Parcels".to_owned()]).is_some());
    }
}
