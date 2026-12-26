pub(crate) use _queue::module_def;

#[pymodule]
mod _queue {
    use alloc::collections::VecDeque;
    use core::time::Duration;
    use std::time::Instant;

    use crate::vm::{
        AsObject, Py, PyObjectRef, PyPayload, PyResult, VirtualMachine,
        builtins::{PyBaseExceptionRef, PyException, PyGenericAlias, PyType, PyTypeRef},
        function::{FuncArgs, OptionalArg},
        stdlib::time::pytime,
        types::Constructor,
    };

    type BufInner = VecDeque<PyObjectRef>;

    cfg_select! {
        feature = "threading" => {
            use parking_lot::{Condvar, Mutex, MutexGuard};

            type Buf = Mutex<BufInner>;
        }
        _ => {
            use crate::common::lock::PyMutex;

            type Buf = PyMutex<BufInner>;
        }
    }

    const INITIAL_RING_BUF_CAPACITY: usize = 8;

    /// `parking_lot`'s `Condvar` doesn't expose a mid-wait signal to us (unlike
    /// CPython's raw `sem_timedwait`, which reports `EINTR`), so we poll instead.
    // FIXME: interim stopgap. The signal already interrupts the wait with EINTR
    // (SA_RESTART cleared via `siginterrupt`), but `parking_lot::Condvar` swallows
    // it and re-parks, forcing this poll. Replace with a shared interruptible
    // timed-wait that surfaces EINTR (`poll`/wakeup-fd, portable incl. macOS; or
    // `sem_timedwait` where available) -- `_thread` lock and `Thread.join` share
    // this defect. Then this constant and the chunking loop go away.
    #[cfg(feature = "threading")]
    const SIGNAL_CHECK_INTERVAL: Duration = Duration::from_millis(50);

    #[pyattr]
    #[pyclass(module = "_queue", name = "Empty", base = PyException)]
    #[repr(transparent)]
    pub(crate) struct PyEmptyError(PyException);

    #[pyclass(flags(HAS_WEAKREF, BASETYPE))]
    impl PyEmptyError {}

    /// ## See Also
    ///
    /// [`empty_error`](https://github.com/python/cpython/blob/v3.14.5/Modules/_queuemodule.c#L347-L355).
    fn empty_error(vm: &VirtualMachine) -> PyBaseExceptionRef {
        vm.new_exception_empty(PyEmptyError::class(&vm.ctx).to_owned())
    }

    #[cfg(feature = "threading")]
    #[derive(Debug)]
    struct Semaphore {
        mutex: Mutex<usize>,
        cond: Condvar,
    }

    #[cfg(feature = "threading")]
    impl Semaphore {
        #[must_use]
        fn new() -> Self {
            Self {
                mutex: Mutex::new(0),
                cond: Condvar::new(),
            }
        }

        /// Take `mutex`, detaching first so that blocking on it cannot stall a
        /// stop-the-world request.
        ///
        /// A waiter holds this mutex across its `allow_threads` wait, so it can
        /// still hold it when it is stopped. An attached thread blocking on it
        /// would then never reach a safepoint, the stop would never complete,
        /// and the holder would never be resumed to release it.
        fn lock_count(&self, vm: &VirtualMachine) -> parking_lot::MutexGuard<'_, usize> {
            vm.allow_threads(|| self.mutex.lock())
        }

        /// `Ok(true)` if acquired, `Ok(false)` on timeout, `Err` if a signal
        /// handler raised (e.g. `KeyboardInterrupt`) while we were waiting.
        fn acquire(
            &self,
            block: bool,
            deadline: Option<Instant>,
            vm: &VirtualMachine,
        ) -> PyResult<bool> {
            loop {
                // Guard must be dropped before check_signals() below, since a
                // signal handler may call back into this same queue.
                {
                    let mut count = self.lock_count(vm);

                    if *count > 0 {
                        *count -= 1;
                        return Ok(true);
                    }

                    if !block {
                        return Ok(false);
                    }

                    let now = Instant::now();
                    let chunk_deadline = deadline.map_or_else(
                        || now + SIGNAL_CHECK_INTERVAL,
                        |dl| dl.min(now + SIGNAL_CHECK_INTERVAL),
                    );

                    vm.allow_threads(|| self.cond.wait_until(&mut count, chunk_deadline));

                    if *count > 0 {
                        *count -= 1;
                        return Ok(true);
                    }

                    if let Some(dl) = deadline
                        && Instant::now() >= dl
                    {
                        return Ok(false);
                    }
                }

                vm.check_signals()?;
            }
        }
    }

    #[pyattr]
    #[pyclass(module = "_queue", name = "SimpleQueue")]
    #[derive(Debug, PyPayload)]
    struct PySimpleQueue {
        buf: Buf,
        #[cfg(feature = "threading")]
        sem: Semaphore,
    }

    impl Default for PySimpleQueue {
        fn default() -> Self {
            Self {
                buf: Buf::new(VecDeque::with_capacity(INITIAL_RING_BUF_CAPACITY)),
                #[cfg(feature = "threading")]
                sem: Semaphore::new(),
            }
        }
    }

    impl PySimpleQueue {
        #[cfg_attr(
            not(feature = "threading"),
            expect(unused_variables, reason = "only the semaphore needs the vm")
        )]
        fn push(&self, item: PyObjectRef, vm: &VirtualMachine) {
            #[cfg(feature = "threading")]
            {
                // Publish the permit before unlocking the buffer, so another
                // thread cannot observe an item that no getter can claim.
                let mut count = self.sem.lock_count(vm);
                {
                    let mut buf = self.buf.lock();
                    buf.push_back(item);
                    *count += 1;
                }
                drop(count);
                self.sem.cond.notify_one();
            }
            #[cfg(not(feature = "threading"))]
            self.buf.lock().push_back(item);
        }

        /// Returns a strong reference from the head of the buffer.
        ///
        /// ## See Also
        ///
        /// [`RingBuf_Get`](https://github.com/python/cpython/blob/v3.14.5/Modules/_queuemodule.c#L133-L154).
        fn get_inner(
            #[cfg(feature = "threading")] buf: &mut MutexGuard<'_, BufInner>,
            #[cfg(not(feature = "threading"))] buf: &mut BufInner,
        ) -> Option<PyObjectRef> {
            let cap = buf.capacity();

            if cap > INITIAL_RING_BUF_CAPACITY && buf.len() < (cap / 4) {
                // Items is less than 25% occupied, shrink it by 50%. This allows for
                // growth without immediately needing to resize the underlying items array
                buf.shrink_to((cap / 2).max(INITIAL_RING_BUF_CAPACITY));
            }

            buf.pop_front()
        }
    }

    #[derive(FromArgs)]
    struct ItemArg {
        #[pyarg(any)]
        item: PyObjectRef,
    }

    #[derive(FromArgs)]
    struct PutArgs {
        #[pyarg(any)]
        item: PyObjectRef,
        #[pyarg(any, optional, py_default = "True")]
        block: OptionalArg<PyObjectRef>,
        #[pyarg(any, optional)]
        timeout: Option<PyObjectRef>,
    }

    #[derive(FromArgs)]
    struct GetArgs {
        #[pyarg(any, optional, py_default = "True")]
        block: OptionalArg<PyObjectRef>,
        #[pyarg(any, optional)]
        timeout: Option<PyObjectRef>,
    }

    fn is_blocking(block: &OptionalArg<PyObjectRef>, vm: &VirtualMachine) -> PyResult<bool> {
        match block {
            OptionalArg::Present(value) => value.try_to_bool(vm),
            OptionalArg::Missing => Ok(true),
        }
    }

    #[pyclass(with(Constructor), flags(BASETYPE, HAS_WEAKREF, IMMUTABLETYPE))]
    impl PySimpleQueue {
        #[pymethod]
        fn __sizeof__(zelf: &Py<Self>) -> usize {
            core::mem::size_of::<Self>()
                + zelf.buf.lock().capacity() * core::mem::size_of::<PyObjectRef>()
        }

        #[pymethod]
        fn empty(zelf: &Py<Self>) -> bool {
            zelf.buf.lock().is_empty()
        }

        #[pymethod]
        fn qsize(zelf: &Py<Self>) -> usize {
            zelf.buf.lock().len()
        }

        #[pymethod]
        fn put(zelf: &Py<Self>, args: PutArgs, vm: &VirtualMachine) -> PyResult<()> {
            let PutArgs {
                item,
                block,
                timeout: _timeout,
            } = args;
            is_blocking(&block, vm)?;
            zelf.push(item, vm);
            Ok(())
        }

        #[pymethod]
        fn put_nowait(zelf: &Py<Self>, ItemArg { item }: ItemArg, vm: &VirtualMachine) {
            zelf.push(item, vm);
        }

        #[pymethod]
        fn get(zelf: &Py<Self>, args: GetArgs, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            let GetArgs { block, timeout } = args;
            let blocking = is_blocking(&block, vm)?;

            // Non-blocking: just try once
            if !blocking {
                return Self::get_nowait(zelf, vm);
            }

            #[cfg_attr(
                not(feature = "threading"),
                expect(
                    unused_variables,
                    reason = "We are still validating the 'timeout' arg even if we don't have threading"
                )
            )]
            let deadline = match timeout.as_ref() {
                Some(value) => {
                    let overflow =
                        || vm.new_overflow_error("timestamp out of range for C PyTime_t");
                    // SimpleQueue uses ceiling, unlike the away-from-zero
                    // rounding used by thread locks and select timeouts.
                    let nanos = pytime::from_seconds_object(value, pytime::Round::Ceiling, vm)?;
                    if nanos < 0 {
                        return Err(vm.new_value_error("'timeout' must be a non-negative number"));
                    }
                    Some(
                        Instant::now()
                            .checked_add(Duration::from_nanos(nanos as u64))
                            .ok_or_else(overflow)?,
                    )
                }
                None => None,
            };

            #[cfg(feature = "threading")]
            {
                if !zelf.sem.acquire(blocking, deadline, vm)? {
                    return Err(empty_error(vm));
                }
            }

            let item = {
                let mut buf = zelf.buf.lock();
                Self::get_inner(&mut buf)
            };
            item.ok_or_else(|| empty_error(vm))
        }

        #[pymethod]
        fn get_nowait(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            #[cfg(feature = "threading")]
            {
                if !zelf.sem.acquire(false, None, vm)? {
                    return Err(empty_error(vm));
                }
            }

            let item = {
                let mut buf = zelf.buf.lock();
                Self::get_inner(&mut buf)
            };
            item.ok_or_else(|| empty_error(vm))
        }

        #[pyclassmethod]
        fn __class_getitem__(
            cls: PyTypeRef,
            object: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult<PyGenericAlias> {
            PyGenericAlias::from_args(cls, object, vm)
        }
    }

    impl Constructor for PySimpleQueue {
        type Args = ();

        fn slot_new(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
            let base = Self::class(&vm.ctx);
            if !args.args.is_empty() || !args.kwargs.is_empty() {
                let uses_base_init = match (cls.slots().init.load(), base.slots().init.load()) {
                    (Some(init), Some(base_init)) => core::ptr::fn_addr_eq(init, base_init),
                    (None, None) => true,
                    _ => false,
                };
                if cls.is(base) || uses_base_init {
                    let kind = if args.args.is_empty() {
                        "keyword"
                    } else {
                        "positional"
                    };
                    return Err(
                        vm.new_type_error(format!("SimpleQueue() takes no {kind} arguments"))
                    );
                }
            }
            Self::py_new(&cls, (), vm)?
                .into_ref_with_type(vm, cls)
                .map(Into::into)
        }

        fn py_new(_cls: &Py<PyType>, _args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
            Ok(Self::default())
        }
    }
}
