use crate::common::rc::PyRc;
use crate::vm::{PyGlobalState, StopTheWorldPermit, runtime, thread};

/// RAII barrier that parks the other threads of one interpreter, or of all of
/// them, and lets them run again on an explicit [`restart`](Self::restart).
/// `Drop` is a backstop that also restarts on the early-return paths.
///
/// A collection stops its own interpreter only (`_PyEval_StopTheWorld`), for its
/// pointer-reading phases. Reference subtraction, the reachability walk and the
/// strong-reference snapshot dereference the interpreter state of every tracked
/// object, including the `localsplus` of frames that other threads are actively
/// executing. Those writes carry no synchronization, so the reads are only
/// well-defined while those threads are parked at a safepoint. Threads of other
/// interpreters keep running: they never change an object this interpreter
/// tracks, apart from its reference count. It restarts once the snapshot has
/// pinned every object, before finalizers execute.
///
/// Fork and finalization stop every interpreter (`_PyEval_StopTheWorldAll`),
/// in `runtime` id order.
///
/// The lock order is on `STW_LOCK`.
pub(crate) struct StopTheWorldGroup {
    /// The interpreters to stop, retained through restart even on unwind.
    /// Dropping the last state can release Python objects and run finalizers,
    /// so both stopped and not-yet-stopped states must outlive the permit and
    /// the collection's generation locks.
    states: Vec<PyRc<PyGlobalState>>,
    stopped_count: usize,
    /// For a stop of every interpreter, keeps others from registering between
    /// the snapshot in `states` and the restart. One registered in that window
    /// would be missing from the snapshot and keep running.
    admission: Option<parking_lot::MutexGuard<'static, ()>>,
    /// The permit of a stop of every interpreter, acquired before admission and
    /// retained until every state is restarted. The one of a single interpreter
    /// is in its [`StopTheWorldState`](crate::vm::StopTheWorldState).
    permit: Option<StopTheWorldPermit>,
    restarted: bool,
}

impl StopTheWorldGroup {
    /// Stop every live interpreter when the current thread has an attached VM.
    /// Falls back to no barrier when no VM is attached (the tracked-object reads
    /// then run without other threads only if the caller guarantees it).
    pub(crate) fn new() -> Self {
        // No attached VM means no interpreter is running Python on this thread;
        // keep the historical no-barrier fallback.
        if !thread::current_vm_is_set() {
            return Self::unstopped(None, None);
        }

        // Accumulate into a live `Self` rather than a bare Vec: if a later
        // `stop_threads` unwinds, dropping this guard restarts the
        // interpreters already stopped, instead of leaving their threads parked
        // and the permit held forever.
        let permit = StopTheWorldPermit::acquire_all();
        let mut guard = Self::unstopped(Some(permit), Some(runtime::lock_admission_for_stop()));
        guard.states = runtime::live_interpreter_states();
        for state in &guard.states {
            state.stop_the_world.stop_threads(state);
            guard.stopped_count += 1;
        }
        guard
    }

    /// Stop one interpreter. Creating interpreters and stopping others go on.
    pub(crate) fn one(state: PyRc<PyGlobalState>) -> Self {
        let mut guard = Self::unstopped(None, None);
        state.stop_the_world.stop_the_world(&state);
        guard.states.push(state);
        guard.stopped_count = 1;
        guard
    }

    const fn unstopped(
        permit: Option<StopTheWorldPermit>,
        admission: Option<parking_lot::MutexGuard<'static, ()>>,
    ) -> Self {
        Self {
            states: Vec::new(),
            stopped_count: 0,
            admission,
            permit,
            restarted: false,
        }
    }

    /// Restart the world. Idempotent.
    pub(crate) fn restart(&mut self) {
        if self.restarted {
            return;
        }
        self.restarted = true;
        // Reverse of the stop order. The references stay until this guard is
        // dropped; see the field comment.
        for state in self.states[..self.stopped_count].iter().rev() {
            state.stop_the_world.start_the_world(state);
        }
        // Nothing is parked any more, so registration may resume.
        self.admission = None;
        self.permit = None;
    }

    /// Whether this guard actually stopped the world.
    #[cfg(all(unix, debug_assertions))]
    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped_count != 0
    }
}

impl Drop for StopTheWorldGroup {
    fn drop(&mut self) {
        self.restart();
    }
}

/// The barrier of a fork, with child-only repair and deferred drops.
#[cfg(all(unix, feature = "host_env", feature = "fork"))]
pub struct ForkStopTheWorld {
    // ThreadSlot owns Python exception/trace/profile references. Keep removed
    // slots alive until repair has finished and the permit is released.
    retained_slots: Vec<crate::vm::thread::CurrentFrameSlot>,
    // Field order keeps interpreter states alive while deferred Python roots
    // above are destroyed, after Drop has released the permit.
    group: StopTheWorldGroup,
    child_repair_incomplete: bool,
}

#[cfg(all(unix, feature = "host_env", feature = "fork"))]
impl ForkStopTheWorld {
    pub(crate) fn new() -> Self {
        let group = StopTheWorldGroup::new();
        Self {
            retained_slots: Vec::new(),
            group,
            child_repair_incomplete: false,
        }
    }

    pub(crate) fn restart(&mut self) {
        self.group.restart();
    }

    /// # Safety
    /// Call only in the single surviving child immediately after fork.
    pub(crate) unsafe fn begin_child_repair(&mut self) {
        self.child_repair_incomplete = true;
        // Never restart inherited thread registries on child unwind.
        self.group.restarted = true;
        // The dependency's automatic atfork registration can race its first
        // parker. Explicitly reset queues before even unlocking admission.
        parking_lot_core::reinit_after_fork();
        // runtime::reinit_after_fork must not zero a mutex with a live guard.
        self.group.admission = None;
        crate::vm::thread::retain_cached_slots_after_fork(&mut self.retained_slots);
    }

    /// Preserve registry-owned Python references before child cleanup clears it.
    /// The registry's lock must already have been reset in the child.
    pub(crate) fn retain_thread_slots(&mut self, state: &crate::vm::PyGlobalState) {
        self.retained_slots
            .extend(state.thread_frames.lock().values().cloned());
    }

    /// Repair must be complete before Python callbacks or deferred slot drops.
    pub(crate) fn finish_child_repair(&mut self) {
        self.group.permit = None;
        self.child_repair_incomplete = false;
    }
}

#[cfg(all(unix, feature = "host_env", feature = "fork"))]
impl Drop for ForkStopTheWorld {
    fn drop(&mut self) {
        if self.child_repair_incomplete {
            // Partial child repair cannot support Rust unwind recovery or
            // Python destruction. Like a fatal child-setup failure, abort
            // before destroying the retained interpreter/thread roots.
            rustpython_host_env::os::abort();
        }
        self.group.restart();
    }
}
