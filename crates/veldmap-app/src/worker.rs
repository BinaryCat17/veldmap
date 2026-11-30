//! Small generic single-thread background worker primitives
//! ([`CommandWorker`] and [`SingleThreadWorker`]) shared by off-UI-thread
//! workers (`DiskCacheWorker`, overlay I/O, and vector I/O) while preserving
//! distinct named OS threads and deterministic Phase 1 `close_channel` /
//! Phase 3 `join` shutdown ordering.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use veldmap_core::sync::{CancelToken, Wakeup};

/// Typed failure returned by [`CommandWorker::send`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandSendError {
    /// Command channel was already closed (e.g. during shutdown or because the
    /// worker thread failed to spawn).
    Closed,
    /// Worker thread exited and dropped its receiving end before this command
    /// could be delivered.
    Disconnected,
}

/// Single-thread command-only background worker with explicit two-phase
/// shutdown (`close_channel` then `join`).
pub(crate) struct CommandWorker<Cmd> {
    tx: Option<Sender<Cmd>>,
    handle: Option<JoinHandle<()>>,
}

impl<Cmd> CommandWorker<Cmd>
where
    Cmd: Send + 'static,
{
    /// Attempt to spawn a named background thread running
    /// `worker_loop(cmd_rx)`. Returns `None` if OS thread creation fails.
    pub(crate) fn try_spawn(
        thread_name: &str,
        worker_loop: impl FnOnce(Receiver<Cmd>) + Send + 'static,
    ) -> Option<Self> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
        match thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(move || worker_loop(cmd_rx))
        {
            Ok(handle) => Some(Self {
                tx: Some(cmd_tx),
                handle: Some(handle),
            }),
            Err(err) => {
                tracing::error!(
                    thread = thread_name,
                    error = %err,
                    "Failed to spawn background worker"
                );
                None
            }
        }
    }

    fn closed() -> Self {
        Self {
            tx: None,
            handle: None,
        }
    }
}

impl<Cmd> CommandWorker<Cmd> {
    /// Enqueue `cmd` onto the background worker, distinguishing an explicitly
    /// closed channel ([`CommandSendError::Closed`]) from a vanished receiver
    /// ([`CommandSendError::Disconnected`]).
    pub(crate) fn send(&self, cmd: Cmd) -> Result<(), CommandSendError> {
        let Some(tx) = &self.tx else {
            return Err(CommandSendError::Closed);
        };
        tx.send(cmd).map_err(|_| CommandSendError::Disconnected)
    }

    /// Phase 1 shutdown: close the command channel so the worker loop exits
    /// after completing or cancelling any active item.
    pub(crate) fn close_channel(&mut self) {
        self.tx = None;
    }

    /// Phase 3 shutdown: close the command channel (if still open) and join
    /// the background thread deterministically.
    pub(crate) fn join(&mut self) {
        self.tx = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl<Cmd> Drop for CommandWorker<Cmd> {
    fn drop(&mut self) {
        self.join();
    }
}

/// Single-thread command/result background worker built over [`CommandWorker`]
/// with explicit two-phase shutdown (`close_channel` then `join`).
pub(crate) struct SingleThreadWorker<Cmd, Res> {
    worker: CommandWorker<Cmd>,
    rx: Receiver<Res>,
}

impl<Cmd, Res> SingleThreadWorker<Cmd, Res>
where
    Cmd: Send + 'static,
    Res: Send + 'static,
{
    /// Spawn a named background thread running `worker_loop(cmd_rx, res_tx)`.
    ///
    /// If OS thread creation fails, logs an error and leaves the command
    /// channel closed so callers receive `false` from [`Self::send`].
    pub(crate) fn spawn(
        thread_name: &str,
        worker_loop: impl FnOnce(Receiver<Cmd>, Sender<Res>) + Send + 'static,
    ) -> Self {
        let (res_tx, res_rx) = mpsc::channel::<Res>();
        let worker = CommandWorker::try_spawn(thread_name, move |cmd_rx| {
            worker_loop(cmd_rx, res_tx);
        })
        .unwrap_or_else(CommandWorker::closed);
        Self { worker, rx: res_rx }
    }
}

impl<Cmd, Res> SingleThreadWorker<Cmd, Res> {
    pub(crate) fn send(&self, cmd: Cmd) -> bool {
        self.worker.send(cmd).is_ok()
    }

    pub(crate) fn try_recv(&self) -> Option<Res> {
        self.rx.try_recv().ok()
    }

    /// Phase 1 shutdown: close the command channel so the worker loop exits
    /// after completing or cancelling any active item.
    pub(crate) fn close_channel(&mut self) {
        self.worker.close_channel();
    }

    /// Phase 3 shutdown: close the command channel (if still open) and join
    /// the background thread deterministically.
    pub(crate) fn join(&mut self) {
        self.worker.join();
    }
}

/// Command envelope dispatched to a [`JobController`] worker thread.
pub(crate) struct JobCmd<Cmd> {
    pub(crate) job_id: u64,
    pub(crate) cancel: CancelToken,
    pub(crate) payload: Cmd,
}

/// Event emitted by a [`JobController`] worker thread back to the caller.
pub(crate) enum JobEvent<Prog, Out> {
    Progress {
        job_id: u64,
        progress: Prog,
    },
    Finished {
        job_id: u64,
        outcome: Result<Out, String>,
    },
}

/// Result of draining a [`JobController`] via [`JobController::poll`].
pub(crate) struct JobPoll<Out> {
    pub(crate) changed: bool,
    pub(crate) finished: Option<(u64, Result<Out, String>)>,
}

/// Reusable single-active-job background worker controller built on
/// [`SingleThreadWorker`] with child [`CancelToken`] replacement, monotonic
/// job IDs, live [`Wakeup`]-driven progress, and two-phase shutdown.
pub(crate) struct JobController<Cmd, Prog, Out> {
    worker: SingleThreadWorker<JobCmd<Cmd>, JobEvent<Prog, Out>>,
    shutdown: CancelToken,
    active_cancel: CancelToken,
    next_job_id: u64,
    active_job_id: Option<u64>,
    progress: Option<Prog>,
}

impl<Cmd, Prog, Out> JobController<Cmd, Prog, Out>
where
    Cmd: Send + 'static,
    Prog: Send + 'static,
    Out: Send + 'static,
{
    /// Spawn a dedicated worker thread running `run(payload, cancel, on_progress)`.
    pub(crate) fn spawn(
        thread_name: &str,
        wakeup: Wakeup,
        shutdown: CancelToken,
        mut run: impl FnMut(Cmd, &CancelToken, &mut dyn FnMut(Prog)) -> Result<Out, String>
        + Send
        + 'static,
    ) -> Self {
        let active_cancel = shutdown.child_token();
        let worker = SingleThreadWorker::spawn(thread_name, move |rx, tx| {
            while let Ok(cmd) = rx.recv() {
                let JobCmd {
                    job_id,
                    cancel,
                    payload,
                } = cmd;
                if cancel.is_cancelled() {
                    continue;
                }
                let wake_prog = Arc::clone(&wakeup);
                let mut on_progress = |progress: Prog| {
                    let _ = tx.send(JobEvent::Progress { job_id, progress });
                    (wake_prog)();
                };
                let outcome = run(payload, &cancel, &mut on_progress);
                let _ = tx.send(JobEvent::Finished { job_id, outcome });
                (wakeup)();
            }
        });
        Self {
            worker,
            shutdown,
            active_cancel,
            next_job_id: 1,
            active_job_id: None,
            progress: None,
        }
    }
}

impl<Cmd, Prog, Out> JobController<Cmd, Prog, Out> {
    /// Cancel any active job immediately and mint a fresh child cancel token.
    pub(crate) fn cancel(&mut self) {
        self.active_cancel.cancel();
        self.active_cancel = self.shutdown.child_token();
        self.active_job_id = None;
        self.progress = None;
    }

    /// Cancel any active job and enqueue `payload` with `initial_progress`.
    /// Returns the assigned monotonic job ID, or `Err(())` if the worker is
    /// shut down or disconnected.
    pub(crate) fn start(&mut self, payload: Cmd, initial_progress: Prog) -> Result<u64, ()> {
        self.cancel();
        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        let cancel = self.active_cancel.clone();
        if !self.worker.send(JobCmd {
            job_id,
            cancel,
            payload,
        }) {
            return Err(());
        }
        self.active_job_id = Some(job_id);
        self.progress = Some(initial_progress);
        Ok(job_id)
    }

    pub(crate) fn is_running(&self) -> bool {
        self.active_job_id.is_some()
    }

    pub(crate) fn progress(&self) -> Option<&Prog> {
        self.progress.as_ref()
    }

    /// Drain worker progress and completion events without blocking.
    pub(crate) fn poll(&mut self) -> JobPoll<Out> {
        let mut changed = false;
        let mut finished = None;
        while let Some(ev) = self.worker.try_recv() {
            match ev {
                JobEvent::Progress { job_id, progress } => {
                    if self.active_job_id == Some(job_id) {
                        self.progress = Some(progress);
                        changed = true;
                    }
                }
                JobEvent::Finished { job_id, outcome } => {
                    if self.active_job_id == Some(job_id) {
                        self.active_job_id = None;
                        self.progress = None;
                        finished = Some((job_id, outcome));
                        changed = true;
                    }
                }
            }
        }
        JobPoll { changed, finished }
    }

    /// Phase 1 shutdown: cancel any active job and close the command channel.
    pub(crate) fn begin_shutdown(&mut self) {
        self.active_cancel.cancel();
        self.active_job_id = None;
        self.progress = None;
        self.worker.close_channel();
    }

    /// Phase 3 shutdown: close the command channel (if still open) and join
    /// the background thread deterministically.
    pub(crate) fn join(&mut self) {
        self.worker.join();
    }
}

impl<Cmd, Prog, Out> Drop for JobController<Cmd, Prog, Out> {
    fn drop(&mut self) {
        self.begin_shutdown();
        self.join();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn job_controller_rapid_restart_cancels_prior_and_filters_stale_events() {
        let shutdown = CancelToken::new();
        let wakeups = Arc::new(AtomicUsize::new(0));
        let wake_clone = Arc::clone(&wakeups);
        let wakeup: Wakeup = Arc::new(move || {
            wake_clone.fetch_add(1, Ordering::Relaxed);
        });

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_j1_tx, release_j1_rx) = mpsc::channel::<()>();
        let j1_was_cancelled = Arc::new(AtomicBool::new(false));
        let j1_cancel_flag = Arc::clone(&j1_was_cancelled);

        let mut ctrl: JobController<u8, &'static str, u8> = JobController::spawn(
            "test-job-ctrl",
            wakeup,
            shutdown.clone(),
            move |cmd, cancel, on_progress| {
                if cmd == 1 {
                    let _ = entered_tx.send(());
                    let _ = release_j1_rx.recv();
                    j1_cancel_flag.store(cancel.is_cancelled(), Ordering::SeqCst);
                    // Emit late progress and finished outcome for job 1 even after cancellation.
                    on_progress("stale-j1-prog");
                    Ok(11)
                } else {
                    on_progress("j2-running");
                    Ok(22)
                }
            },
        );

        let id1 = ctrl.start(1, "j1-init").expect("start job 1");
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("job 1 entered");
        assert!(ctrl.is_running());
        assert_eq!(ctrl.progress(), Some(&"j1-init"));

        // Rapidly start job 2 while job 1 is still active.
        let id2 = ctrl.start(2, "j2-init").expect("start job 2");
        assert!(id2 > id1);
        assert!(ctrl.is_running());
        assert_eq!(ctrl.progress(), Some(&"j2-init"));

        // Release job 1 now that `start(2, ...)` cancelled job 1's token; wait until job 2 finishes.
        release_j1_tx.send(()).expect("release job 1");

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut seen_j2_progress = false;
        let mut finished = None;
        while Instant::now() < deadline {
            let poll = ctrl.poll();
            if ctrl.progress() == Some(&"j2-running") {
                seen_j2_progress = true;
            }
            assert_ne!(
                ctrl.progress(),
                Some(&"stale-j1-prog"),
                "stale job 1 progress must be filtered"
            );
            if let Some(done) = poll.finished {
                finished = Some(done);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        assert!(j1_was_cancelled.load(Ordering::SeqCst));
        assert!(seen_j2_progress || finished.is_some());
        assert_eq!(finished, Some((id2, Ok(22))));
        assert!(!ctrl.is_running());
        assert!(ctrl.progress().is_none());
        assert!(wakeups.load(Ordering::Relaxed) >= 2);
    }

    #[test]
    fn job_controller_send_failure_and_command_worker_disconnect_errors() {
        let shutdown = CancelToken::new();
        let wakeup: Wakeup = Arc::new(|| {});
        let mut ctrl: JobController<u8, u8, u8> =
            JobController::spawn("test-job-shutdown", wakeup, shutdown, |cmd, _, _| Ok(cmd));

        ctrl.begin_shutdown();
        assert_eq!(ctrl.start(1, 0), Err(()));
        assert!(!ctrl.is_running());
        assert!(ctrl.progress().is_none());
        ctrl.join();

        let (done_tx, done_rx) = mpsc::channel::<()>();
        let mut worker = CommandWorker::try_spawn("test-cmd-disc", move |rx| {
            drop(rx);
            let _ = done_tx.send(());
        })
        .expect("spawn");
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker exited");
        assert_eq!(worker.send(1_u8), Err(CommandSendError::Disconnected));
        worker.close_channel();
        assert_eq!(worker.send(2_u8), Err(CommandSendError::Closed));
    }

    #[test]
    fn job_controller_drop_cancels_and_joins_synchronously() {
        let shutdown = CancelToken::new();
        let wakeup: Wakeup = Arc::new(|| {});
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let finished_worker = Arc::clone(&finished);

        let mut ctrl: JobController<(), (), ()> =
            JobController::spawn("test-job-drop", wakeup, shutdown, move |(), cancel, _| {
                let _ = started_tx.send(());
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                finished_worker.store(true, Ordering::SeqCst);
                Err("cancelled".to_owned())
            });

        ctrl.start((), ()).expect("start");
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("job started");

        drop(ctrl);
        assert!(
            finished.load(Ordering::SeqCst),
            "Drop must cancel active job and join worker thread before returning"
        );
    }
}
