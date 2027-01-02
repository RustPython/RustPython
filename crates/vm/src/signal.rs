use alloc::sync::Arc;
use core::{
    cell::Cell,
    fmt,
    ops::{Deref, DerefMut, Index, IndexMut, Range},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::sync::mpsc;

#[cfg(windows)]
use core::sync::atomic::AtomicIsize;

use crate::{PyObjectRef, PyResult, TryFromBorrowedObject, TryFromObject, VirtualMachine};

pub(crate) const NSIG: usize = 64;

#[cfg(not(feature = "threading"))]
bitflagset::bitflag! {
    /// Eval-breaker bits checked once per bytecode instruction.
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    #[repr(u8)]
    enum EvalBreakerFlag {
        Signal = 0,
    }
}

#[cfg(feature = "threading")]
bitflagset::bitflag! {
    /// Eval-breaker bits checked once per bytecode instruction.
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    #[repr(u8)]
    enum EvalBreakerFlag {
        Signal = 0,
        Qsbr = 1,
        Stop = 3,
    }
}

bitflagset::bitflagset! {
    #[derive(Copy, Clone, PartialEq, Eq)]
    struct EvalBreakerBits(usize): EvalBreakerFlag
}

bitflagset::atomic_bitflagset!(struct EvalBreaker(AtomicUsize) on EvalBreakerBits);

/// Signal handlers and QSBR set bits with fetch_or (async-signal-safe,
/// lock-free); consumers clear only their own bit with fetch_and.
static EVAL_BREAKER: EvalBreaker = EvalBreaker::new();

/// The low four bits are ordinary flags; the remaining bits count active
/// shutdown spans. A single RMW updates the count and the pending condition,
/// so simultaneous interpreter shutdowns cannot lose or leave a stale bit.
/// The frame hot path still reads just one word.
#[cfg(feature = "threading")]
const FINALIZE_REQUEST_UNIT: usize = 1 << 4;

#[cfg(feature = "threading")]
impl EvalBreaker {
    #[inline]
    fn begin_finalize(&self) {
        let old = self
            .as_bits()
            .fetch_add(FINALIZE_REQUEST_UNIT, Ordering::AcqRel);
        debug_assert!(old <= usize::MAX - FINALIZE_REQUEST_UNIT);
    }

    #[inline]
    fn end_finalize(&self) {
        let old = self
            .as_bits()
            .fetch_sub(FINALIZE_REQUEST_UNIT, Ordering::AcqRel);
        debug_assert!(old >= FINALIZE_REQUEST_UNIT);
    }
}

#[expect(
    clippy::declare_interior_mutable_const,
    reason = "workaround for const array repeat limitation (rust issue #79270)"
)]
const ATOMIC_FALSE: AtomicBool = AtomicBool::new(false);

pub(crate) static TRIGGERS: [AtomicBool; NSIG] = [ATOMIC_FALSE; NSIG];

// Process-global disposition metadata lets interrupt_main run from any
// interpreter without borrowing Python objects owned by the main interpreter.
#[cfg(feature = "host_env")]
pub(crate) static INTERRUPT_IGNORED: [AtomicBool; NSIG] = [ATOMIC_FALSE; NSIG];

#[cfg(windows)]
static SIGINT_EVENT: AtomicIsize = AtomicIsize::new(0);

/// `_PyRuntime.signals.unhandled_keyboard_interrupt`
static UNHANDLED_KEYBOARD_INTERRUPT: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_unhandled_keyboard_interrupt() {
    UNHANDLED_KEYBOARD_INTERRUPT.store(true, Ordering::Relaxed);
}

pub(crate) fn clear_unhandled_keyboard_interrupt() {
    UNHANDLED_KEYBOARD_INTERRUPT.store(false, Ordering::Relaxed);
}

pub(crate) fn unhandled_keyboard_interrupt() -> bool {
    UNHANDLED_KEYBOARD_INTERRUPT.load(Ordering::Relaxed)
}

/// exit_sigint: exit through the default SIGINT handler so that the parent
/// process sees that a KeyboardInterrupt went unhandled.
pub(crate) fn exit_sigint() -> u32 {
    cfg_select! {
        unix => {
            if crate::host_env::signal::set_sigint_default_onstack().is_ok() {
                let _ = crate::host_env::signal::send_sigint_to_self();
            }
            libc::SIGINT as u32 + 128
        }
        // STATUS_CONTROL_C_EXIT
        windows => 0xC000013A,
        _ => 2 + 128,
    }
}

thread_local! {
    /// Prevent recursive signal handler invocation. When a Python signal
    /// handler is running, new signals are deferred until it completes.
    static IN_SIGNAL_HANDLER: Cell<bool> = const { Cell::new(false) };
}

struct SignalHandlerGuard;

impl Drop for SignalHandlerGuard {
    fn drop(&mut self) {
        IN_SIGNAL_HANDLER.with(|h| h.set(false));
    }
}

#[cfg_attr(feature = "flame-it", flame)]
#[inline(always)]
pub fn check_signals(vm: &VirtualMachine) -> PyResult<()> {
    // Read-only check first: avoids cache-line invalidation on every
    // instruction when no signal is pending (the common case).
    let user_pending = vm
        .signal_rx
        .as_ref()
        .is_some_and(UserSignalReceiver::is_pending);
    if !EVAL_BREAKER.contains(&EvalBreakerFlag::Signal) && !user_pending {
        return Ok(());
    }

    // A thread with neither OS-signal dispatch permission nor its own user
    // signal receiver must not consume another VM's wakeup.
    if vm.signal_rx.is_none() && !(vm.is_main_thread() && vm.state.is_main_interpreter()) {
        return Ok(());
    }

    // Atomic RMW only when a signal is actually pending.
    if !EVAL_BREAKER.remove(EvalBreakerFlag::Signal) && !user_pending {
        return Ok(());
    }

    trigger_signals(vm)
}

#[inline(never)]
#[cold]
fn trigger_signals(vm: &VirtualMachine) -> PyResult<()> {
    if IN_SIGNAL_HANDLER.with(|h| h.replace(true)) {
        // Already inside a signal handler — defer pending signals
        set_triggered();
        return Ok(());
    }
    let _guard = SignalHandlerGuard;

    let can_handle_signals = vm.is_main_thread() && vm.state.is_main_interpreter();
    if can_handle_signals {
        let signal_handlers = &vm.state.signal_handlers;
        let frame = crate::frame::current_complete_frame_for_trace(vm);

        for (signum, trigger) in TRIGGERS.iter().enumerate().skip(1) {
            let triggered = trigger.swap(false, Ordering::Relaxed);
            if !triggered {
                continue;
            }

            // SAFETY: TRIGGERS has the same length as the signal_handlers
            let signum = unsafe { SignalNum::new_unchecked(signum as i32) };

            // Read the handler out and drop the lock before running it. A
            // handler is free to call signal.signal(), which takes the same lock.
            // Release it before calling Python to avoid deadlock.
            let handler = signal_handlers.lock()[signum].clone();

            let handler = handler.filter(|handler| !vm.is_none(handler));
            #[cfg(feature = "host_env")]
            let handler = handler.filter(|handler| {
                crate::stdlib::_signal::_signal::handler_disposition(handler, vm).is_none()
            });
            let Some(handler) = handler else {
                vm.run_unraisable(
                    vm.new_os_error(format!(
                        "Signal {} ignored due to race condition",
                        signum.as_i32()
                    )),
                    Some("Exception ignored while calling signal handler".to_owned()),
                    vm.ctx.none(),
                );
                continue;
            };

            // A handler can cease to be callable after registration. Invoke it
            // normally so that this raises TypeError instead of losing a signal.
            // Keep the interrupted complete frame alive across every callback,
            // including handlers which re-enter signal dispatch.
            if let Err(exc) = handler.call((signum.as_i32(), frame.clone()), vm) {
                // On error, re-schedule a call to trigger_signals() for the
                // remaining signals and the pending wakeup errors.
                set_triggered();
                return Err(exc);
            }
        }
    } else {
        let os_signals_pending = TRIGGERS
            .iter()
            .skip(1)
            .any(|trigger| trigger.load(Ordering::Relaxed));
        #[cfg(all(feature = "host_env", any(unix, windows)))]
        let os_signals_pending =
            os_signals_pending || crate::stdlib::_signal::_signal::wakeup_errors_pending();
        if os_signals_pending {
            // Leave OS signals for the main interpreter's main thread. Re-arm
            // before running VM-local callbacks, which may raise.
            set_triggered();
        }
    }

    if let Some(signal_rx) = &vm.signal_rx {
        // Clear before draining: a concurrent send after this point sets the
        // owning VM's hint again, independently of other VMs and OS signals.
        signal_rx.pending.store(false, Ordering::Release);
        for f in signal_rx.rx.try_iter() {
            if let Err(exc) = f(vm) {
                signal_rx.pending.store(true, Ordering::Release);
                set_triggered();
                return Err(exc);
            }
        }
    }

    // Wakeup fd errors are pending calls that only the main interpreter's
    // main thread runs.
    #[cfg(all(feature = "host_env", any(unix, windows)))]
    if can_handle_signals {
        crate::stdlib::_signal::_signal::report_wakeup_errors(vm);
    }

    Ok(())
}

pub(crate) fn set_triggered() {
    // fetch_or (not store) so a signal handler never clobbers the QSBR bit;
    // this compiles to a lock-free RMW, safe to call from a signal handler.
    EVAL_BREAKER.insert(EvalBreakerFlag::Signal);
}

/// Any eval-breaker bit pending? One relaxed load; checked per instruction.
#[cfg(not(target_arch = "wasm32"))]
#[inline(always)]
pub(crate) fn eval_breaker_pending() -> bool {
    !EVAL_BREAKER.is_empty()
}

/// Extra eval-breaker bits used only when more than one thread can run.
#[cfg(feature = "threading")]
mod mt {
    use super::{EVAL_BREAKER, EvalBreakerFlag};

    /// QSBR has retired allocations pending reclamation.
    pub(crate) fn set_qsbr_bit() {
        EVAL_BREAKER.insert(EvalBreakerFlag::Qsbr);
    }

    pub(crate) fn clear_qsbr_bit() {
        EVAL_BREAKER.remove(EvalBreakerFlag::Qsbr);
    }

    pub(crate) fn qsbr_bit_set() -> bool {
        EVAL_BREAKER.contains(&EvalBreakerFlag::Qsbr)
    }

    /// Record that some thread's `stop_requested` flag may be set. Shared by
    /// every thread rather than being per-thread: the fast path checked once
    /// per bytecode instruction becomes a single relaxed load of this word.
    /// Sticky until `start_the_world`/`reset_after_fork` clears it.
    pub(crate) fn set_stop_bit() {
        EVAL_BREAKER.insert(EvalBreakerFlag::Stop);
    }

    /// Clear the shared stop-the-world bit. Only safe to call from
    /// `start_the_world`/`reset_after_fork`.
    pub(crate) fn clear_stop_bit() {
        EVAL_BREAKER.remove(EvalBreakerFlag::Stop);
    }

    /// Drop the ordinary process-wide eval-breaker flags without disturbing
    /// an active shutdown span. Tests that assert a single
    /// thread's `stop_requested` must not trip `eval_breaker_pending` have to
    /// start from a clean word: cargo's Windows runner shares the process
    /// across `#[test]` functions, so a sibling can leave SIGNAL/QSBR/STOP.
    #[cfg(test)]
    pub(crate) fn clear_eval_breaker_for_test() {
        EVAL_BREAKER.as_bits().fetch_and(
            !(super::FINALIZE_REQUEST_UNIT - 1),
            core::sync::atomic::Ordering::AcqRel,
        );
    }
}

#[cfg(feature = "threading")]
pub(crate) use mt::{clear_qsbr_bit, clear_stop_bit, qsbr_bit_set, set_qsbr_bit, set_stop_bit};

#[cfg(all(test, feature = "threading"))]
pub(crate) use mt::clear_eval_breaker_for_test;

/// Open a shutdown span, so the word says a thread may have to stop.
#[cfg(feature = "threading")]
pub(crate) fn begin_finalize_request() {
    EVAL_BREAKER.begin_finalize();
}

/// Close one; the shutdown count becomes zero once the last one closes. The threads the
/// span was opened for belong to an interpreter that no longer exists by the
/// time this runs.
#[cfg(feature = "threading")]
pub(crate) fn end_finalize_request() {
    EVAL_BREAKER.end_finalize();
}

/// Reset all signal trigger state after fork in child process.
/// Stale triggers from the parent must not fire in the child.
#[cfg(all(unix, feature = "host_env", feature = "fork"))]
pub(crate) fn clear_after_fork() {
    EVAL_BREAKER.remove(EvalBreakerFlag::Signal);
    for trigger in &TRIGGERS {
        trigger.store(false, Ordering::Relaxed);
    }
}

/// A valid signal number.
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct SignalNum(i32);

impl SignalNum {
    pub(crate) const VALID_RANGE: Range<i32> = 1..NSIG as i32;

    /// Alias for:
    /// ```rust
    /// # use rustpython_vm::signal::SignalNum;
    ///
    /// unsafe { SignalNum::new_unchecked(libc::SIGINT) };
    /// ```
    #[cfg(any(unix, windows))]
    #[allow(dead_code, reason = "Not used on all platforms")]
    pub(crate) const SIGINT: Self = Self(libc::SIGINT);

    #[cfg(all(target_os = "wasi", feature = "host_env"))]
    #[allow(dead_code, reason = "Not used on all platforms")]
    pub(crate) const SIGINT: Self = Self(rustpython_host_env::signal::SIGINT);

    /// Construct [`Self`] without any validation on the signalnum value.
    ///
    /// # Safety
    ///
    /// Caller's responsibility to ensure the signal num is valid.
    #[must_use]
    pub const unsafe fn new_unchecked(value: i32) -> Self {
        Self(value)
    }

    /// Get the self as an [`i32`].
    #[must_use]
    pub const fn as_i32(&self) -> i32 {
        self.0
    }

    /// Get the self as an [`usize`].
    #[must_use]
    pub const fn as_usize(&self) -> usize {
        self.0 as usize
    }
}

impl fmt::Display for SignalNum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl From<SignalNum> for i32 {
    fn from(signalnum: SignalNum) -> Self {
        signalnum.as_i32()
    }
}

impl TryFrom<i32> for SignalNum {
    type Error = String;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        let bounds = cfg_select! {
            all(windows, feature = "host_env") => rustpython_host_env::signal::VALID_SIGNALS,
            _ => Self::VALID_RANGE,
        };

        if bounds.contains(&value) {
            Ok(Self(value))
        } else {
            Err("signal number out of range".into())
        }
    }
}

impl TryFromObject for SignalNum {
    fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
        Self::try_from(i32::try_from_borrowed_object(vm, &obj)?)
            .map_err(|msg| vm.new_value_error(msg))
    }
}

/// Similar to `PyErr_SetInterruptEx` in CPython
///
/// Missing signal handler for the given signal number is silently ignored.
#[cfg(all(not(target_arch = "wasm32"), feature = "host_env"))]
pub fn set_interrupt_ex(signum: SignalNum) -> PyResult<()> {
    if !INTERRUPT_IGNORED[signum.as_usize()].load(Ordering::Relaxed) {
        crate::stdlib::_signal::_signal::run_signal(signum.into());
    }
    Ok(())
}

pub type UserSignal = Box<dyn FnOnce(&VirtualMachine) -> PyResult<()> + Send>;

#[derive(Clone, Debug)]
pub struct UserSignalSender {
    tx: mpsc::Sender<UserSignal>,
    pending: Arc<AtomicBool>,
}

#[derive(Debug)]
pub struct UserSignalReceiver {
    rx: mpsc::Receiver<UserSignal>,
    pending: Arc<AtomicBool>,
}

impl UserSignalReceiver {
    pub(crate) fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }
}

impl UserSignalSender {
    pub fn send(&self, sig: UserSignal) -> Result<(), UserSignalSendError> {
        self.tx
            .send(sig)
            .map_err(|mpsc::SendError(sig)| UserSignalSendError(sig))?;
        self.pending.store(true, Ordering::Release);
        Ok(())
    }
}

pub struct UserSignalSendError(pub UserSignal);

impl fmt::Debug for UserSignalSendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserSignalSendError")
            .finish_non_exhaustive()
    }
}

impl fmt::Display for UserSignalSendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("sending a signal to a exited vm")
    }
}

#[must_use]
pub fn user_signal_channel() -> (UserSignalSender, UserSignalReceiver) {
    let (tx, rx) = mpsc::channel();
    let pending = Arc::new(AtomicBool::new(false));
    (
        UserSignalSender {
            tx,
            pending: pending.clone(),
        },
        UserSignalReceiver { rx, pending },
    )
}

#[cfg(windows)]
pub fn set_sigint_event(handle: isize) {
    SIGINT_EVENT.store(handle, Ordering::Release);
}

#[cfg(windows)]
pub fn get_sigint_event() -> Option<isize> {
    let handle = SIGINT_EVENT.load(Ordering::Acquire);
    if handle == 0 { None } else { Some(handle) }
}

pub struct SignalHandlersInner([Option<PyObjectRef>; NSIG]);

impl Default for SignalHandlersInner {
    fn default() -> Self {
        Self([const { None }; NSIG])
    }
}

impl Index<SignalNum> for SignalHandlersInner {
    type Output = Option<PyObjectRef>;

    fn index(&self, index: SignalNum) -> &Self::Output {
        &self.0[index.as_usize()]
    }
}

impl IndexMut<SignalNum> for SignalHandlersInner {
    fn index_mut(&mut self, index: SignalNum) -> &mut Self::Output {
        &mut self.0[index.as_usize()]
    }
}

pub struct SignalHandlers(Box<crate::common::lock::PyMutex<SignalHandlersInner>>);

impl Default for SignalHandlers {
    fn default() -> Self {
        Self(Box::new(crate::common::lock::PyMutex::new(
            SignalHandlersInner::default(),
        )))
    }
}

impl Deref for SignalHandlers {
    type Target = Box<crate::common::lock::PyMutex<SignalHandlersInner>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for SignalHandlers {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[cfg(test)]
#[cfg(feature = "threading")]
mod tests {
    use super::*;

    #[test]
    fn overlapping_finalize_spans_preserve_other_eval_breaker_flags() {
        let breaker = EvalBreaker::new();
        breaker.begin_finalize();
        breaker.begin_finalize();
        breaker.insert(EvalBreakerFlag::Signal);
        breaker.end_finalize();
        assert!(!breaker.is_empty());
        assert!(breaker.remove(EvalBreakerFlag::Signal));
        assert!(!breaker.is_empty());
        breaker.end_finalize();
        assert!(breaker.is_empty());

        breaker.insert(EvalBreakerFlag::Qsbr);
        breaker.begin_finalize();
        breaker.end_finalize();
        assert!(breaker.contains(&EvalBreakerFlag::Qsbr));
        assert!(breaker.remove(EvalBreakerFlag::Qsbr));
        assert!(breaker.is_empty());
    }
}
