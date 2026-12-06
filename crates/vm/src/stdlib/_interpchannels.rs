//! Low-level cross-interpreter channels (`_interpchannels`).
//!
//! Mirrors CPython `Modules/_interpchannelsmodule.c`.

#[cfg_attr(not(feature = "threading"), allow(unused_imports))]
pub(crate) use _interpchannels::clear_interpreter;
pub(crate) use _interpchannels::module_def;
pub(crate) use _interpchannels::{
    channel_from_xid, channel_xid_decref, channel_xid_incref, channel_xid_parts,
    is_shareable_channel,
};

#[pymodule]
pub(crate) mod _interpchannels {
    use crate::{
        AsObject, Py, PyObject, PyObjectRef, PyPayload, PyResult, VirtualMachine,
        builtins::{PyBaseExceptionRef, PyInt, PyMemoryView, PyModule, PyTuple, PyType, PyTypeRef},
        convert::ToPyObject,
        function::{ArgSpec, Either, FuncArgs, PyComparisonValue},
        protocol::{PyNumber, PyNumberMethods},
        stdlib::time::pytime,
        types::{AsNumber, Constructor, PyComparisonOp, PyStructSequence},
        vm::crossinterp::{Fallback, SharedValue, UnboundOp},
    };
    use alloc::collections::BTreeMap;
    use alloc::{collections::VecDeque, sync::Arc};
    use core::time::Duration;
    use num_traits::ToPrimitive;
    use parking_lot::{Condvar, Mutex};
    use std::{sync::OnceLock, time::Instant};

    #[repr(i32)]
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    enum ChannelEnd {
        Recv = -1,
        Both = 0,
        Send = 1,
    }

    impl ChannelEnd {
        const fn from_i32(v: i32) -> Option<Self> {
            match v {
                -1 => Some(Self::Recv),
                0 => Some(Self::Both),
                1 => Some(Self::Send),
                _ => None,
            }
        }

        const fn as_i32(self) -> i32 {
            self as i32
        }
    }

    #[pyattr]
    #[pyexception(name = "ChannelError", base = crate::exceptions::types::PyRuntimeError)]
    #[derive(Debug)]
    #[repr(transparent)]
    pub(crate) struct PyChannelError(crate::exceptions::types::PyRuntimeError);

    #[pyexception]
    impl PyChannelError {}

    #[pyattr]
    #[pyexception(name = "ChannelNotFoundError", base = PyChannelError)]
    #[derive(Debug)]
    #[repr(transparent)]
    pub(crate) struct PyChannelNotFoundError(PyChannelError);

    #[pyexception]
    impl PyChannelNotFoundError {}

    #[pyattr]
    #[pyexception(name = "ChannelClosedError", base = PyChannelError)]
    #[derive(Debug)]
    #[repr(transparent)]
    pub(crate) struct PyChannelClosedError(PyChannelError);

    #[pyexception]
    impl PyChannelClosedError {}

    #[pyattr]
    #[pyexception(name = "ChannelEmptyError", base = PyChannelError)]
    #[derive(Debug)]
    #[repr(transparent)]
    pub(crate) struct PyChannelEmptyError(PyChannelError);

    #[pyexception]
    impl PyChannelEmptyError {}

    #[pyattr]
    #[pyexception(name = "ChannelNotEmptyError", base = PyChannelError)]
    #[derive(Debug)]
    #[repr(transparent)]
    pub(crate) struct PyChannelNotEmptyError(PyChannelError);

    #[pyexception]
    impl PyChannelNotEmptyError {}

    /// The `ERR_CHANNEL_*` codes `handle_channel_error` maps to exceptions.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum ChanErr {
        NotFound,
        Closed,
        ClosedWaiting,
        InterpClosed,
        Empty,
        NotEmpty,
    }

    impl ChanErr {
        fn into_py(self, cid: i64, vm: &VirtualMachine) -> PyBaseExceptionRef {
            let (class, msg) = match self {
                Self::NotFound => (
                    PyChannelNotFoundError::class(&vm.ctx),
                    format!("channel {cid} not found"),
                ),
                Self::Closed => (
                    PyChannelClosedError::class(&vm.ctx),
                    format!("channel {cid} is closed"),
                ),
                Self::ClosedWaiting => (
                    PyChannelClosedError::class(&vm.ctx),
                    format!("channel {cid} has closed"),
                ),
                Self::InterpClosed => (
                    PyChannelClosedError::class(&vm.ctx),
                    format!("channel {cid} is already closed"),
                ),
                Self::Empty => (
                    PyChannelEmptyError::class(&vm.ctx),
                    format!("channel {cid} is empty"),
                ),
                Self::NotEmpty => (
                    PyChannelNotEmptyError::class(&vm.ctx),
                    format!("channel {cid} may not be closed if not empty (try force=True)"),
                ),
            };
            vm.new_exception_msg(class.to_owned(), msg.into())
        }
    }

    type ChanResult<T> = Result<T, ChanErr>;

    /// A blocked `send()`; the receiver hands back whether the item was taken.
    struct Waiting {
        state: Mutex<WaitState>,
        cond: Condvar,
    }

    #[derive(Default)]
    struct WaitState {
        released: bool,
        received: bool,
    }

    impl Waiting {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(WaitState::default()),
                cond: Condvar::new(),
            })
        }

        fn release(&self, received: bool) {
            let mut state = self.state.lock();
            if !state.released {
                state.released = true;
                state.received = received;
            }
            self.cond.notify_all();
        }
    }

    /// Release waiters with the interpreter detached: the waiting thread holds
    /// this mutex across its wait, so an attached taker could never be stopped.
    fn release_waiters(waiters: Vec<(Arc<Waiting>, bool)>, vm: &VirtualMachine) {
        if waiters.is_empty() {
            return;
        }
        vm.allow_threads(|| {
            for (w, received) in waiters {
                w.release(received);
            }
        });
    }

    fn release_waiters_detached(waiters: Vec<(Arc<Waiting>, bool)>) {
        for (w, received) in waiters {
            w.release(received);
        }
    }

    struct ChannelItem {
        /// The interpreter that added the item to the queue.
        interpid: i64,
        /// `None` once the owning interpreter is gone (the item is "unbound").
        data: Option<SharedValue>,
        unboundop: UnboundOp,
        waiting: Option<Arc<Waiting>>,
    }

    /// The interpreters bound to each end, in association order.
    #[derive(Default)]
    struct ChannelEnds {
        send: Vec<(i64, bool)>,
        recv: Vec<(i64, bool)>,
        numsendopen: isize,
        numrecvopen: isize,
    }

    impl ChannelEnds {
        fn list(&mut self, send: bool) -> &mut Vec<(i64, bool)> {
            if send { &mut self.send } else { &mut self.recv }
        }

        fn find(&self, interpid: i64, send: bool) -> Option<usize> {
            let list = if send { &self.send } else { &self.recv };
            list.iter().position(|&(id, _)| id == interpid)
        }

        fn add(&mut self, interpid: i64, send: bool) {
            self.list(send).push((interpid, true));
            if send {
                self.numsendopen += 1;
            } else {
                self.numrecvopen += 1;
            }
        }

        fn associate(&mut self, interpid: i64, send: bool) -> ChanResult<()> {
            match self.find(interpid, send) {
                Some(i) => {
                    if self.list(send)[i].1 {
                        Ok(())
                    } else {
                        Err(ChanErr::Closed)
                    }
                }
                None => {
                    self.add(interpid, send);
                    Ok(())
                }
            }
        }

        fn is_open(&self) -> bool {
            if self.numsendopen != 0 || self.numrecvopen != 0 {
                return true;
            }
            // The channel has never had any interpreters associated with it.
            self.send.is_empty() && self.recv.is_empty()
        }

        fn release_end(&mut self, index: usize, send: bool) {
            if !self.list(send)[index].1 {
                return;
            }
            self.list(send)[index].1 = false;
            if send {
                self.numsendopen -= 1;
            } else {
                self.numrecvopen -= 1;
            }
        }

        /// `which >= 0` releases the send end, `which <= 0` the recv end.
        fn release_interpreter(&mut self, interpid: i64, which: i32) {
            for (send, apply) in [(true, which >= 0), (false, which <= 0)] {
                if !apply {
                    continue;
                }
                let index = match self.find(interpid, send) {
                    Some(i) => i,
                    None => {
                        // Never associated, so add it first.
                        self.add(interpid, send);
                        self.list(send).len() - 1
                    }
                };
                self.release_end(index, send);
            }
        }

        fn release_all(&mut self) {
            for send in [true, false] {
                for i in 0..self.list(send).len() {
                    self.release_end(i, send);
                }
            }
        }

        fn clear_interpreter(&mut self, interpid: i64) {
            for send in [true, false] {
                if let Some(i) = self.find(interpid, send) {
                    self.release_end(i, send);
                }
            }
        }
    }

    struct ChannelState {
        queue: VecDeque<ChannelItem>,
        ends: ChannelEnds,
        unboundop: UnboundOp,
        fallback: i32,
        open: bool,
        /// Send is closed and the queue is draining.
        closing: bool,
    }

    struct Channel {
        state: Mutex<ChannelState>,
    }

    /// `_channelref`: the channel plus the number of live `ChannelID` objects.
    struct ChannelRef {
        chan: Option<Arc<Channel>>,
        objcount: isize,
    }

    struct Channels {
        next_id: i64,
        refs: BTreeMap<i64, ChannelRef>,
    }

    fn channels() -> &'static Mutex<Channels> {
        static CHANNELS: OnceLock<Mutex<Channels>> = OnceLock::new();
        CHANNELS.get_or_init(|| {
            Mutex::new(Channels {
                next_id: 0,
                refs: BTreeMap::new(),
            })
        })
    }

    /// `_channels_lookup`: the channel, or why it is unusable.
    fn channels_lookup(cid: i64) -> ChanResult<Arc<Channel>> {
        let table = channels().lock();
        let entry = table.refs.get(&cid).ok_or(ChanErr::NotFound)?;
        let chan = entry.chan.as_ref().ok_or(ChanErr::Closed)?;
        if !chan.state.lock().open {
            return Err(ChanErr::Closed);
        }
        Ok(chan.clone())
    }

    fn channel_create(unboundop: UnboundOp, fallback: i32) -> i64 {
        let mut table = channels().lock();
        let cid = table.next_id;
        table.next_id += 1;
        table.refs.insert(
            cid,
            ChannelRef {
                chan: Some(Arc::new(Channel {
                    state: Mutex::new(ChannelState {
                        queue: VecDeque::new(),
                        ends: ChannelEnds::default(),
                        unboundop,
                        fallback,
                        open: true,
                        closing: false,
                    }),
                })),
                objcount: 0,
            },
        );
        cid
    }

    /// `channel_destroy`: forget the channel entirely.
    fn channel_destroy(cid: i64) -> ChanResult<Vec<(Arc<Waiting>, bool)>> {
        let entry = channels()
            .lock()
            .refs
            .remove(&cid)
            .ok_or(ChanErr::NotFound)?;
        let items = match entry.chan {
            Some(chan) => core::mem::take(&mut chan.state.lock().queue),
            None => VecDeque::new(),
        };
        Ok(retire_items(items))
    }

    // Shared buffers can run owner callbacks when released. Call only after
    // unlocking both the directory and channel state.
    fn retire_items(items: VecDeque<ChannelItem>) -> Vec<(Arc<Waiting>, bool)> {
        items
            .into_iter()
            .filter_map(|item| item.waiting.map(|w| (w, false)))
            .collect()
    }

    /// `_channels_release_cid_object`: drop a `ChannelID` reference.
    fn release_cid_object(cid: i64) -> Vec<(Arc<Waiting>, bool)> {
        let mut table = channels().lock();
        let Some(entry) = table.refs.get_mut(&cid) else {
            // Already destroyed.
            return Vec::new();
        };
        entry.objcount -= 1;
        if entry.objcount != 0 {
            return Vec::new();
        }
        let entry = table.refs.remove(&cid).expect("just looked it up");
        drop(table);
        let items = match entry.chan {
            Some(chan) => core::mem::take(&mut chan.state.lock().queue),
            None => VecDeque::new(),
        };
        retire_items(items)
    }

    /// `_channels_add_id_object`.
    fn add_cid_object(cid: i64) -> ChanResult<()> {
        let mut table = channels().lock();
        let entry = table.refs.get_mut(&cid).ok_or(ChanErr::NotFound)?;
        entry.objcount += 1;
        Ok(())
    }

    /// `_channel_finish_closing`: a "closing" channel that just went empty is
    /// gone for good.
    fn finish_closing(cid: i64) {
        let mut table = channels().lock();
        let Some(entry) = table.refs.get_mut(&cid) else {
            return;
        };
        let Some(chan) = entry.chan.as_deref() else {
            return;
        };
        let done = {
            let mut state = chan.state.lock();
            if !state.closing || !state.queue.is_empty() {
                false
            } else {
                state.closing = false;
                state.open = false;
                true
            }
        };
        if done {
            entry.chan = None;
        }
    }

    /// `_channels_close`.
    fn channel_close(cid: i64, end: i32, force: bool) -> ChanResult<Vec<(Arc<Waiting>, bool)>> {
        let mut table = channels().lock();
        let entry = table.refs.get_mut(&cid).ok_or(ChanErr::NotFound)?;
        let chan = entry.chan.as_ref().ok_or(ChanErr::Closed)?.clone();
        let mut state = chan.state.lock();
        if !force && end == ChannelEnd::Send.as_i32() && state.closing {
            return Err(ChanErr::Closed);
        }
        if !state.open {
            return Err(ChanErr::Closed);
        }
        if !force && !state.queue.is_empty() {
            if end != ChannelEnd::Send.as_i32() {
                return Err(ChanErr::NotEmpty);
            }
            if state.closing {
                return Err(ChanErr::Closed);
            }
            // Mark the channel as closing; it is cleaned up once drained.
            state.closing = true;
            return Ok(Vec::new());
        }
        let items = core::mem::take(&mut state.queue);
        state.open = false;
        state.ends.release_all();
        drop(state);
        entry.chan = None;
        drop(table);
        Ok(retire_items(items))
    }

    /// `channel_release`: close one or both ends for the current interpreter.
    fn channel_release(cid: i64, interpid: i64, send: bool, recv: bool) -> ChanResult<()> {
        let chan = channels_lookup(cid)?;
        let mut state = chan.state.lock();
        if !state.open {
            return Err(ChanErr::Closed);
        }
        let which = i32::from(send) - i32::from(recv);
        state.ends.release_interpreter(interpid, which);
        state.open = state.ends.is_open();
        Ok(())
    }

    #[cfg_attr(not(feature = "threading"), allow(dead_code))]
    pub(crate) fn clear_interpreter(interpid: i64) {
        let chans: Vec<Arc<Channel>> = channels()
            .lock()
            .refs
            .values()
            .filter_map(|r| r.chan.clone())
            .collect();
        let mut waiters = Vec::new();
        let mut dropped = Vec::new();
        for chan in chans {
            let mut state = chan.state.lock();
            let mut i = 0;
            while i < state.queue.len() {
                let item = &mut state.queue[i];
                if item.interpid != interpid || item.data.is_none() {
                    i += 1;
                    continue;
                }
                if item.unboundop == UnboundOp::Remove {
                    let item = state.queue.remove(i).expect("index checked");
                    if let Some(w) = item.waiting {
                        waiters.push((w, false));
                    }
                    dropped.push(item.data);
                    continue;
                }
                // UNBOUND_ERROR / UNBOUND_REPLACE keep the slot but throw the
                // data away; the item is now "unbound".
                dropped.push(item.data.take());
                i += 1;
            }
            state.ends.clear_interpreter(interpid);
            state.open = state.ends.is_open();
        }
        release_waiters_detached(waiters);
        drop(dropped);
    }

    /// `resolve_unboundop`.
    fn resolve_unboundop(arg: i32, default: UnboundOp, vm: &VirtualMachine) -> PyResult<UnboundOp> {
        if arg < 0 {
            return Ok(default);
        }
        UnboundOp::from_i32(arg)
            .ok_or_else(|| vm.new_value_error(format!("unsupported unboundop {arg}")))
    }

    /// `resolve_fallback`.
    fn resolve_fallback(arg: i32, default: i32, vm: &VirtualMachine) -> PyResult<Fallback> {
        let value = if arg < 0 { default } else { arg };
        Fallback::from_i32(value)
            .ok_or_else(|| vm.new_value_error(format!("unsupported fallback {arg}")))
    }

    /// `channel_id_converter`.
    fn parse_cid(obj: &PyObject, vm: &VirtualMachine) -> PyResult<(i64, i32)> {
        if let Some(cid) = obj.downcast_ref::<ChannelID>() {
            return Ok((cid.cid, cid.end.as_i32()));
        }
        if !obj.number().is_index() {
            return Err(vm.new_type_error(format!(
                "channel ID must be an int, got {}",
                obj.class().name()
            )));
        }
        let n = obj.try_index(vm)?;
        let id = n
            .as_bigint()
            .to_i64()
            .ok_or_else(|| vm.new_overflow_error("int too big to convert"))?;
        if id < 0 {
            let repr = obj.repr(vm)?;
            return Err(
                vm.new_value_error(format!("channel ID must be a non-negative int, got {repr}"))
            );
        }
        Ok((id, ChannelEnd::Both.as_i32()))
    }

    /// The single-`cid` signature shared by several module functions.
    fn cid_arg(args: &FuncArgs, func: &'static str, vm: &VirtualMachine) -> PyResult<i64> {
        let parsed = ArgSpec {
            fname: func,
            keywords: &["cid"],
            required: 1,
            max_positional: 1,
        }
        .parse(args, vm)?;
        Ok(parse_cid(parsed[0].as_deref().unwrap(), vm)?.0)
    }

    /// The `(cid, *, send=False, recv=False, force=False)` signature shared by
    /// `channel_close` and `channel_release`.
    fn end_args(
        args: &FuncArgs,
        func: &'static str,
        vm: &VirtualMachine,
    ) -> PyResult<(i64, bool, bool, bool)> {
        let mut cid = None;
        let mut send = false;
        let mut recv = false;
        let mut force = false;
        ArgSpec {
            fname: func,
            keywords: &["cid", "send", "recv", "force"],
            required: 1,
            max_positional: 1,
        }
        .parse_with(
            args,
            |i, obj, vm| {
                match i {
                    0 => cid = Some(parse_cid(obj, vm)?.0),
                    1 => send = flag(obj, vm)?,
                    2 => recv = flag(obj, vm)?,
                    3 => force = flag(obj, vm)?,
                    _ => unreachable!(),
                }
                Ok(())
            },
            vm,
        )?;
        Ok((cid.unwrap(), send, recv, force))
    }

    /// The `p` converter: a predicate that only reads truthiness.
    fn flag(obj: &PyObject, vm: &VirtualMachine) -> PyResult<bool> {
        obj.to_owned().is_true(vm)
    }

    /// The `i` converter.
    fn int_arg(obj: &PyObject, vm: &VirtualMachine) -> PyResult<i32> {
        let ival =
            obj.try_index(vm)?.as_bigint().to_i64().ok_or_else(|| {
                vm.new_overflow_error("Python int too large to convert to C long")
            })?;
        i32::try_from(ival).map_err(|_| {
            let msg = if ival > i32::MAX as i64 {
                "signed integer is greater than maximum"
            } else {
                "signed integer is less than minimum"
            };
            vm.new_overflow_error(msg)
        })
    }

    #[pyattr]
    #[pyclass(name = "ChannelID", module = "_interpchannels")]
    #[derive(Debug, PyPayload)]
    pub(crate) struct ChannelID {
        cid: i64,
        end: ChannelEnd,
        resolve: bool,
    }

    impl Drop for ChannelID {
        fn drop(&mut self) {
            release_waiters_detached(release_cid_object(self.cid));
        }
    }

    impl ChannelID {
        #[inline]
        fn repr_str(zelf: &Py<Self>, _vm: &VirtualMachine) -> String {
            let name = zelf.class().name().to_string();
            match zelf.end {
                ChannelEnd::Send => format!("{name}({}, send=True)", zelf.cid),
                ChannelEnd::Recv => format!("{name}({}, recv=True)", zelf.cid),
                ChannelEnd::Both => format!("{name}({})", zelf.cid),
            }
        }
    }

    impl AsNumber for ChannelID {
        fn as_number() -> &'static PyNumberMethods {
            static METHODS: PyNumberMethods = PyNumberMethods {
                int: Some(|obj, vm| {
                    let zelf = obj.downcast_ref::<ChannelID>().unwrap();
                    Ok(vm.ctx.new_int(zelf.cid).into())
                }),
                index: Some(|obj, vm| {
                    let zelf = obj.downcast_ref::<ChannelID>().unwrap();
                    Ok(vm.ctx.new_int(zelf.cid).into())
                }),
                ..PyNumberMethods::NOT_IMPLEMENTED
            };
            &METHODS
        }
    }

    #[pyclass(with(AsNumber), flags(BASETYPE, IMMUTABLETYPE, DISALLOW_INSTANTIATION))]
    impl Py<ChannelID> {
        #[pymethod]
        #[inline]
        fn __hash__(
            zelf: &::rustpython_vm::PyObject,
            vm: &::rustpython_vm::VirtualMachine,
        ) -> PyResult<rustpython_common::hash::PyHash> {
            let zelf = zelf
                .downcast_ref::<ChannelID>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __hash__"))?;
            vm.ctx.new_int(zelf.cid).as_object().hash(vm)
        }

        #[pymethod]
        #[inline]
        fn __repr__(
            zelf: &::rustpython_vm::PyObject,
            vm: &::rustpython_vm::VirtualMachine,
        ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
            let zelf = zelf
                .downcast_ref::<ChannelID>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(ChannelID::repr_str(zelf, vm)))
        }

        // `channelid_richcompare`.
        #[pyslot]
        fn slot_richcompare(
            zelf: &PyObject,
            other: &PyObject,
            op: PyComparisonOp,
            vm: &VirtualMachine,
        ) -> PyResult<Either<PyObjectRef, PyComparisonValue>> {
            if !matches!(op, PyComparisonOp::Eq | PyComparisonOp::Ne) {
                return Ok(Either::B(PyComparisonValue::NotImplemented));
            }
            let Some(zelf) = zelf.downcast_ref::<ChannelID>() else {
                return Ok(Either::B(PyComparisonValue::NotImplemented));
            };
            let equal = if let Some(o) = other.downcast_ref::<ChannelID>() {
                zelf.end == o.end && zelf.cid == o.cid
            } else if let Some(n) = other.downcast_ref::<PyInt>() {
                // Fast path
                n.try_to_primitive::<i64>(vm)
                    .is_ok_and(|v| v >= 0 && v == zelf.cid)
            } else if PyNumber::check(other) {
                let id_obj: PyObjectRef = vm.ctx.new_int(zelf.cid).into();
                return id_obj.rich_compare(other.to_owned(), op, vm).map(Either::A);
            } else {
                return Ok(Either::B(PyComparisonValue::NotImplemented));
            };
            Ok(Either::B(PyComparisonValue::Implemented(
                (op == PyComparisonOp::Eq) == equal,
            )))
        }

        #[pygetset]
        fn end(&self) -> String {
            match self.end {
                ChannelEnd::Send => "send".to_owned(),
                ChannelEnd::Recv => "recv".to_owned(),
                ChannelEnd::Both => "both".to_owned(),
            }
        }

        #[pygetset]
        fn send(&self, vm: &VirtualMachine) -> PyResult {
            channel_id_from_parts(self.cid, ChannelEnd::Send.as_i32(), true, self.resolve, vm)
        }

        #[pygetset]
        fn recv(&self, vm: &VirtualMachine) -> PyResult {
            channel_id_from_parts(self.cid, ChannelEnd::Recv.as_i32(), true, self.resolve, vm)
        }

        #[pymethod]
        fn __str__(&self) -> String {
            self.cid.to_string()
        }
    }

    /// `newchannelid`.
    fn channel_id_from_parts(
        cid: i64,
        end: i32,
        force: bool,
        resolve: bool,
        vm: &VirtualMachine,
    ) -> PyResult {
        match add_cid_object(cid) {
            Ok(()) => {}
            Err(ChanErr::NotFound) if force => {}
            Err(e) => return Err(e.into_py(cid, vm)),
        }
        let end = ChannelEnd::from_i32(end).unwrap_or(ChannelEnd::Both);
        Ok(ChannelID { cid, end, resolve }.to_pyobject(vm))
    }

    pub(crate) fn channel_xid_incref(cid: i64) -> bool {
        add_cid_object(cid).is_ok()
    }

    pub(crate) fn channel_xid_decref(cid: i64) {
        // A retired item can own another channel lease. Queue those nested
        // releases on the current thread rather than recursively dropping the
        // queues. No borrow or lock is held while a payload is destroyed.
        std::thread_local! {
            static RETIRING: core::cell::RefCell<Option<Vec<i64>>> =
                const { core::cell::RefCell::new(None) };
        }
        RETIRING.with(|pending| {
            {
                let mut pending = pending.borrow_mut();
                if let Some(pending) = pending.as_mut() {
                    pending.push(cid);
                    return;
                }
                *pending = Some(Vec::new());
            }

            let mut next = Some(cid);
            while let Some(cid) = next {
                release_waiters_detached(release_cid_object(cid));
                let mut pending = pending.borrow_mut();
                next = pending.as_mut().expect("retirement is active").pop();
                if next.is_none() {
                    *pending = None;
                }
            }
        });
    }

    // The module's native state keeps the latest registration per interpreter.
    // Read one snapshot so a reload cannot mix two generations of endpoint types.
    fn registered_types(vm: &VirtualMachine) -> Option<crate::PyRef<PyTuple>> {
        let module = vm
            .state
            .modules
            .get()?
            .get_item_opt("_interpchannels", vm)
            .ok()??;
        let module = module.downcast_ref::<PyModule>()?;
        module.native_state()?.downcast::<PyTuple>().ok()
    }

    fn is_registered_endpoint(obj: &PyObject, vm: &VirtualMachine) -> bool {
        registered_types(vm).is_some_and(|types| {
            types
                .as_slice()
                .iter()
                .any(|cls| obj.class().as_object().is(cls))
        })
    }

    pub(crate) fn is_shareable_channel(obj: &PyObject, vm: &VirtualMachine) -> bool {
        obj.downcastable::<ChannelID>() || is_registered_endpoint(obj, vm)
    }

    pub(crate) fn channel_xid_parts(
        obj: &PyObject,
        vm: &VirtualMachine,
    ) -> Option<PyResult<(i64, i32, bool, bool)>> {
        if let Some(id) = obj.downcast_ref::<ChannelID>() {
            return Some(Ok((id.cid, id.end.as_i32(), id.resolve, false)));
        }
        if !is_registered_endpoint(obj, vm) {
            return None;
        }
        Some(obj.get_attr("_id", vm).and_then(|obj| {
            obj.downcast_ref::<ChannelID>()
                .map(|id| (id.cid, id.end.as_i32(), id.resolve, true))
                .ok_or_else(|| {
                    vm.new_type_error(format!(
                        "'_id' attribute must be an _interpchannels.ChannelID object, not {}",
                        obj.class().slot_name()
                    ))
                })
        }))
    }

    fn endpoint_type(end: ChannelEnd, vm: &VirtualMachine) -> PyResult<PyTypeRef> {
        let index = usize::from(end == ChannelEnd::Recv);
        let lookup = || {
            registered_types(vm).and_then(|types| {
                types
                    .as_slice()
                    .get(index)?
                    .clone()
                    .downcast::<PyType>()
                    .ok()
            })
        };
        if let Some(cls) = lookup() {
            return Ok(cls);
        }
        if vm.import("concurrent.interpreters._channels", 0).is_err() {
            vm.import("test.support.channels", 0)?;
        }
        lookup().ok_or_else(|| vm.new_runtime_error("channel end type is not registered"))
    }

    pub(crate) fn channel_from_xid(
        cid: i64,
        end: i32,
        resolve: bool,
        endpoint: bool,
        vm: &VirtualMachine,
    ) -> PyResult {
        vm.import("_interpchannels", 0)?;
        let id = channel_id_from_parts(cid, end, false, false, vm)?;
        let direction = ChannelEnd::from_i32(end).unwrap_or(ChannelEnd::Both);
        if direction == ChannelEnd::Both {
            return Ok(id);
        }
        let build_end = || {
            endpoint_type(direction, vm)?
                .as_object()
                .call((id.clone(),), vm)
        };
        if endpoint {
            build_end()
        } else if resolve {
            Ok(build_end().unwrap_or(id))
        } else {
            Ok(id)
        }
    }

    /// `_channelid_new`.
    fn channel_id_new(args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        let mut channel = None;
        let mut send = None;
        let mut recv = None;
        let mut force = false;
        let mut resolve = false;
        ArgSpec {
            fname: "ChannelID.__new__",
            keywords: &["id", "send", "recv", "force", "_resolve"],
            required: 1,
            max_positional: 1,
        }
        .parse_with(
            &args,
            |i, obj, vm| {
                match i {
                    0 => channel = Some(parse_cid(obj, vm)?),
                    1 => send = Some(flag(obj, vm)?),
                    2 => recv = Some(flag(obj, vm)?),
                    3 => force = flag(obj, vm)?,
                    4 => resolve = flag(obj, vm)?,
                    _ => unreachable!(),
                }
                Ok(())
            },
            vm,
        )?;
        let (cid, mut end) = channel.unwrap();
        match (send, recv) {
            (Some(false), Some(false)) => {
                return Err(vm.new_value_error("'send' and 'recv' cannot both be False"));
            }
            (Some(true), Some(true)) => end = ChannelEnd::Both.as_i32(),
            (Some(true), _) => end = ChannelEnd::Send.as_i32(),
            (_, Some(true)) => end = ChannelEnd::Recv.as_i32(),
            _ => {}
        }
        channel_id_from_parts(cid, end, force, resolve, vm)
    }

    #[pystruct_sequence_data]
    struct ChannelInfoData {
        open: bool,
        closing: bool,
        closed: bool,
        count: i64,
        num_interp_send: isize,
        num_interp_send_released: isize,
        num_interp_recv: isize,
        num_interp_recv_released: isize,
        #[pystruct_sequence(skip)]
        num_interp_both: isize,
        #[pystruct_sequence(skip)]
        num_interp_both_released: isize,
        #[pystruct_sequence(skip)]
        num_interp_both_send_released: isize,
        #[pystruct_sequence(skip)]
        num_interp_both_recv_released: isize,
        #[pystruct_sequence(skip)]
        send_associated: bool,
        #[pystruct_sequence(skip)]
        send_released: bool,
        #[pystruct_sequence(skip)]
        recv_associated: bool,
        #[pystruct_sequence(skip)]
        recv_released: bool,
    }

    #[pyattr]
    #[pystruct_sequence(
        name = "ChannelInfo",
        module = "_interpchannels",
        data = "ChannelInfoData"
    )]
    struct PyChannelInfo;

    #[pyclass(with(PyStructSequence))]
    impl PyChannelInfo {}

    #[pyfunction]
    fn create(args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        let mut unboundarg = -1;
        let mut fallbackarg = -1;
        ArgSpec {
            fname: "create",
            keywords: &["unboundop", "fallback"],
            required: 0,
            max_positional: 2,
        }
        .parse_with(
            &args,
            |i, obj, vm| {
                match i {
                    0 => unboundarg = int_arg(obj, vm)?,
                    1 => fallbackarg = int_arg(obj, vm)?,
                    _ => unreachable!(),
                }
                Ok(())
            },
            vm,
        )?;
        let unboundop = resolve_unboundop(unboundarg, UnboundOp::Replace, vm)?;
        let fallback = resolve_fallback(fallbackarg, Fallback::Full.as_i32(), vm)?;
        let cid = channel_create(unboundop, fallback.as_i32());
        channel_id_from_parts(cid, ChannelEnd::Both.as_i32(), false, false, vm)
    }

    #[pyfunction]
    fn destroy(args: FuncArgs, vm: &VirtualMachine) -> PyResult<()> {
        let cid = cid_arg(&args, "channel_destroy", vm)?;
        let waiters = channel_destroy(cid).map_err(|e| e.into_py(cid, vm))?;
        release_waiters(waiters, vm);
        Ok(())
    }

    #[pyfunction(signature_from_flags)]
    fn list_all(vm: &VirtualMachine) -> PyResult {
        let chans: Vec<(i64, UnboundOp, i32)> = channels()
            .lock()
            .refs
            .iter()
            .filter_map(|(&cid, r)| {
                let state = r.chan.as_deref()?.state.lock();
                Some((cid, state.unboundop, state.fallback))
            })
            .collect();
        let mut items = Vec::with_capacity(chans.len());
        for (cid, unboundop, fallback) in chans {
            items.push(
                vm.ctx
                    .new_tuple(vec![
                        channel_id_from_parts(cid, ChannelEnd::Both.as_i32(), false, false, vm)?,
                        vm.ctx.new_int(unboundop.as_i32()).into(),
                        vm.ctx.new_int(fallback).into(),
                    ])
                    .into(),
            );
        }
        Ok(vm.ctx.new_list(items).into())
    }

    #[pyfunction]
    fn list_interpreters(args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        let mut cid = None;
        let mut send = false;
        ArgSpec {
            fname: "channel_list_interpreters",
            keywords: &["cid", "send"],
            required: 2,
            max_positional: 1,
        }
        .parse_with(
            &args,
            |i, obj, vm| {
                match i {
                    0 => cid = Some(parse_cid(obj, vm)?.0),
                    1 => send = flag(obj, vm)?,
                    _ => unreachable!(),
                }
                Ok(())
            },
            vm,
        )?;
        let cid = cid.unwrap();
        let chan = channels_lookup(cid).map_err(|e| e.into_py(cid, vm))?;
        let interpreters = crate::vm::runtime::list_interpreters();
        let state = chan.state.lock();
        if send && state.closing {
            drop(state);
            return Err(ChanErr::Closed.into_py(cid, vm));
        }
        let mut out = Vec::new();
        for info in interpreters {
            if state.ends.find(info.id, send).is_some_and(|i| {
                if send {
                    state.ends.send[i].1
                } else {
                    state.ends.recv[i].1
                }
            }) {
                out.push(info.id);
            }
        }
        drop(state);
        Ok(vm
            .ctx
            .new_list(
                out.into_iter()
                    .map(|id| vm.ctx.new_int(id).into())
                    .collect(),
            )
            .into())
    }

    /// `channel_send` up to its `closing` check, which precedes converting the
    /// object to cross-interpreter data.
    fn send_begin(cid: i64, vm: &VirtualMachine) -> PyResult<Arc<Channel>> {
        let chan = channels_lookup(cid).map_err(|e| e.into_py(cid, vm))?;
        if chan.state.lock().closing {
            return Err(ChanErr::Closed.into_py(cid, vm));
        }
        Ok(chan)
    }

    #[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
    pub(crate) fn module_exec(vm: &VirtualMachine, module: &Py<PyModule>) -> PyResult<()> {
        crate::stdlib::_interpreters::init_xi_types(vm);
        __module_exec(vm, module);
        Ok(())
    }

    /// `_channel_add` plus, when `waiting` is set, `channel_send_wait`.
    fn do_send(
        chan: &Channel,
        cid: i64,
        value: SharedValue,
        unboundop: UnboundOp,
        blocking: bool,
        timeout: Option<Duration>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let waiting = blocking.then(Waiting::new);
        {
            let mut state = chan.state.lock();
            if !state.open {
                return Err(ChanErr::Closed.into_py(cid, vm));
            }
            state
                .ends
                .associate(vm.state.interpreter_id, true)
                .map_err(|_| ChanErr::InterpClosed.into_py(cid, vm))?;
            state.queue.push_back(ChannelItem {
                interpid: vm.state.interpreter_id,
                data: Some(value),
                unboundop,
                waiting: waiting.clone(),
            });
        }
        let Some(waiting) = waiting else {
            return Ok(());
        };

        let deadline = timeout.map(|t| Instant::now() + t);
        let timed_out = vm.allow_threads(|| {
            let mut state = waiting.state.lock();
            loop {
                if state.released {
                    return false;
                }
                let Some(deadline) = deadline else {
                    waiting.cond.wait(&mut state);
                    continue;
                };
                let now = Instant::now();
                if now >= deadline || waiting.cond.wait_until(&mut state, deadline).timed_out() {
                    return !state.released;
                }
            }
        });

        if timed_out {
            // The send is failing now, so make sure the item won't be received.
            let mut state = chan.state.lock();
            let removed = state
                .queue
                .iter()
                .position(|it| {
                    it.waiting
                        .as_ref()
                        .is_some_and(|w| Arc::ptr_eq(w, &waiting))
                })
                .and_then(|pos| state.queue.remove(pos));
            drop(state);
            finish_closing(cid);
            drop(removed);
            if !waiting.state.lock().received {
                return Err(vm
                    .new_os_subtype_error(
                        vm.ctx.exceptions.timeout_error.to_owned(),
                        None,
                        "timed out",
                    )
                    .upcast());
            }
            return Ok(());
        }
        if !waiting.state.lock().received {
            return Err(ChanErr::ClosedWaiting.into_py(cid, vm));
        }
        Ok(())
    }

    fn send_args(
        args: &FuncArgs,
        func: &'static str,
        vm: &VirtualMachine,
    ) -> PyResult<(
        i64,
        PyObjectRef,
        UnboundOp,
        Fallback,
        bool,
        Option<Duration>,
    )> {
        let mut cid = None;
        let mut unboundarg = -1;
        let mut fallbackarg = -1;
        let mut blocking = true;
        let parsed = ArgSpec {
            fname: func,
            keywords: &["cid", "obj", "unboundop", "fallback", "blocking", "timeout"],
            required: 2,
            max_positional: 4,
        }
        .parse_with(
            args,
            |i, obj, vm| {
                match i {
                    0 => cid = Some(parse_cid(obj, vm)?.0),
                    2 => unboundarg = int_arg(obj, vm)?,
                    3 => fallbackarg = int_arg(obj, vm)?,
                    4 => blocking = flag(obj, vm)?,
                    _ => {}
                }
                Ok(())
            },
            vm,
        )?;
        let cid = cid.unwrap();
        let obj = parsed[1].clone().unwrap();
        let timeout = parse_timeout(parsed[5].as_deref(), blocking, vm)?;
        // The channel is only consulted when one of the arguments needs its default.
        let (default_unboundop, default_fallback) = if unboundarg < 0 || fallbackarg < 0 {
            let chan = channels_lookup(cid).map_err(|e| e.into_py(cid, vm))?;
            let state = chan.state.lock();
            (state.unboundop, state.fallback)
        } else {
            (UnboundOp::Replace, -1)
        };
        let unboundop = resolve_unboundop(unboundarg, default_unboundop, vm)?;
        let fallback = resolve_fallback(fallbackarg, default_fallback, vm)?;
        Ok((cid, obj, unboundop, fallback, blocking, timeout))
    }

    #[pyfunction]
    fn send(args: FuncArgs, vm: &VirtualMachine) -> PyResult<()> {
        let (cid, obj, unboundop, fallback, blocking, timeout) =
            send_args(&args, "channel_send", vm)?;
        let chan = send_begin(cid, vm)?;
        let value = SharedValue::from_object(&obj, fallback, vm)?;
        do_send(&chan, cid, value, unboundop, blocking, timeout, vm)
    }

    #[pyfunction]
    fn send_buffer(args: FuncArgs, vm: &VirtualMachine) -> PyResult<()> {
        let (cid, obj, unboundop, fallback, blocking, timeout) =
            send_args(&args, "channel_send_buffer", vm)?;
        // The buffer is wrapped in a memoryview, and that is what gets shared.
        let view = PyMemoryView::from_object(&obj, vm)?.into_pyobject(vm);
        let chan = send_begin(cid, vm)?;
        let value = SharedValue::from_object(&view, fallback, vm)?;
        do_send(&chan, cid, value, unboundop, blocking, timeout, vm)
    }

    /// `PyThread_ParseTimeoutArg`.
    fn parse_timeout(
        timeout: Option<&PyObject>,
        blocking: bool,
        vm: &VirtualMachine,
    ) -> PyResult<Option<Duration>> {
        let Some(t) = timeout.filter(|t| !vm.is_none(t)) else {
            return Ok(None);
        };
        if !blocking {
            return Err(vm.new_value_error("can't specify a timeout for a non-blocking call"));
        }
        let nanoseconds = pytime::from_seconds_object(t, pytime::Round::Up, vm)?;
        if nanoseconds < 0 {
            return Err(vm.new_value_error("timeout value must be a non-negative number"));
        }
        pytime::check_thread_timeout(nanoseconds, vm)?;
        Ok(Some(Duration::from_nanos(nanoseconds as u64)))
    }

    #[pyfunction]
    fn recv(args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        let mut cid = None;
        let parsed = ArgSpec {
            fname: "channel_recv",
            keywords: &["cid", "default"],
            required: 1,
            max_positional: 2,
        }
        .parse_with(
            &args,
            |i, obj, vm| {
                if i == 0 {
                    cid = Some(parse_cid(obj, vm)?.0);
                }
                Ok(())
            },
            vm,
        )?;
        let cid = cid.unwrap();
        let default = parsed[1].as_deref();
        let popped = channel_next(cid, vm.state.interpreter_id);
        finish_closing(cid);
        let item = match popped {
            Ok(item) => item,
            Err(ChanErr::Empty) => match default {
                Some(d) => return Ok(vm.ctx.new_tuple(vec![d.to_owned(), vm.ctx.none()]).into()),
                None => return Err(ChanErr::Empty.into_py(cid, vm)),
            },
            Err(e) => return Err(e.into_py(cid, vm)),
        };
        let (data, unboundop, waiting) = item;
        let Some(data) = data else {
            // The item was unbound.
            return Ok(vm
                .ctx
                .new_tuple(vec![
                    vm.ctx.none(),
                    vm.ctx.new_int(unboundop.as_i32()).into(),
                ])
                .into());
        };
        let obj = data.into_object(vm);
        if let Some(w) = waiting {
            release_waiters(vec![(w, obj.is_ok())], vm);
        }
        Ok(vm.ctx.new_tuple(vec![obj?, vm.ctx.none()]).into())
    }

    /// `_channel_next`.
    #[allow(clippy::type_complexity)]
    fn channel_next(
        cid: i64,
        interpid: i64,
    ) -> ChanResult<(Option<SharedValue>, UnboundOp, Option<Arc<Waiting>>)> {
        let chan = channels_lookup(cid)?;
        let mut state = chan.state.lock();
        if !state.open {
            return Err(ChanErr::Closed);
        }
        state
            .ends
            .associate(interpid, false)
            .map_err(|_| ChanErr::InterpClosed)?;
        match state.queue.pop_front() {
            Some(item) => Ok((item.data, item.unboundop, item.waiting)),
            None => {
                if state.closing {
                    state.open = false;
                }
                Err(ChanErr::Empty)
            }
        }
    }

    #[pyfunction]
    fn close(args: FuncArgs, vm: &VirtualMachine) -> PyResult<()> {
        let (cid, send, recv, force) = end_args(&args, "channel_close", vm)?;
        let end = i32::from(send) - i32::from(recv);
        let waiters = channel_close(cid, end, force).map_err(|e| e.into_py(cid, vm))?;
        release_waiters(waiters, vm);
        Ok(())
    }

    #[pyfunction]
    fn release(args: FuncArgs, vm: &VirtualMachine) -> PyResult<()> {
        // The legacy parser converts force even though channel_release ignores it.
        let (cid, mut send, mut recv, _force) = end_args(&args, "channel_release", vm)?;
        if !send && !recv {
            send = true;
            recv = true;
        }
        channel_release(cid, vm.state.interpreter_id, send, recv).map_err(|e| e.into_py(cid, vm))
    }

    #[pyfunction]
    fn get_count(args: FuncArgs, vm: &VirtualMachine) -> PyResult<usize> {
        let cid = cid_arg(&args, "get_count", vm)?;
        let chan = channels_lookup(cid).map_err(|e| e.into_py(cid, vm))?;
        let count = chan.state.lock().queue.len();
        Ok(count)
    }

    #[pyfunction]
    fn get_info(args: FuncArgs, vm: &VirtualMachine) -> PyResult<ChannelInfoData> {
        let cid = cid_arg(&args, "_get_info", vm)?;
        let interpid = vm.state.interpreter_id;
        let table = channels().lock();
        let entry = table
            .refs
            .get(&cid)
            .ok_or_else(|| ChanErr::NotFound.into_py(cid, vm))?;
        let mut info = ChannelInfoData {
            open: false,
            closing: false,
            closed: true,
            count: 0,
            num_interp_send: 0,
            num_interp_send_released: 0,
            num_interp_recv: 0,
            num_interp_recv_released: 0,
            num_interp_both: 0,
            num_interp_both_released: 0,
            num_interp_both_send_released: 0,
            num_interp_both_recv_released: 0,
            send_associated: false,
            send_released: false,
            recv_associated: false,
            recv_released: false,
        };
        let Some(chan) = entry.chan.as_deref() else {
            return Ok(info);
        };
        let state = chan.state.lock();
        if !state.open {
            return Ok(info);
        }
        info.closed = false;
        info.closing = state.closing;
        info.open = !state.closing;
        info.count = state.queue.len() as i64;

        for &(id, open) in &state.ends.send {
            if id == interpid {
                info.send_associated = open;
                info.send_released = !open;
            }
            if open {
                info.num_interp_send += 1;
            } else {
                info.num_interp_send_released += 1;
            }
        }
        for &(id, recv_open) in &state.ends.recv {
            if id == interpid {
                info.recv_associated = recv_open;
                info.recv_released = !recv_open;
            }
            match state.ends.find(id, true).map(|i| state.ends.send[i].1) {
                None => {
                    if recv_open {
                        info.num_interp_recv += 1;
                    } else {
                        info.num_interp_recv_released += 1;
                    }
                }
                Some(send_open) => match (recv_open, send_open) {
                    (true, true) => {
                        info.num_interp_both += 1;
                        info.num_interp_send -= 1;
                    }
                    (true, false) => {
                        info.num_interp_both_recv_released += 1;
                        info.num_interp_send_released -= 1;
                    }
                    (false, true) => {
                        info.num_interp_both_send_released += 1;
                        info.num_interp_send -= 1;
                    }
                    (false, false) => {
                        info.num_interp_both_released += 1;
                        info.num_interp_send_released -= 1;
                    }
                },
            }
        }
        Ok(info)
    }

    #[pyfunction]
    fn get_channel_defaults(args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        let cid = cid_arg(&args, "get_channel_defaults", vm)?;
        let chan = channels_lookup(cid).map_err(|e| e.into_py(cid, vm))?;
        let (unboundop, fallback) = {
            let state = chan.state.lock();
            (state.unboundop, state.fallback)
        };
        Ok(vm
            .ctx
            .new_tuple(vec![
                vm.ctx.new_int(unboundop.as_i32()).into(),
                vm.ctx.new_int(fallback).into(),
            ])
            .into())
    }

    #[pyfunction]
    fn _channel_id(args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        channel_id_new(args, vm)
    }

    #[pyfunction]
    fn _register_end_types(
        module: &Py<PyModule>,
        args: FuncArgs,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let parsed = ArgSpec {
            fname: "_register_end_types",
            keywords: &["send", "recv"],
            required: 2,
            max_positional: 2,
        }
        .parse(&args, vm)?;
        for (slot, name) in parsed.iter().zip(["send", "recv"]) {
            if !slot.as_deref().unwrap().downcastable::<PyType>() {
                return Err(vm.new_type_error(format!("expected a type for '{name}'")));
            }
        }
        let types = parsed.into_iter().flatten().collect::<Vec<_>>();
        module.set_native_state(vm.ctx.new_tuple(types).into());
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::ChannelEnds;

        #[test]
        fn releasing_an_end_twice_is_a_noop() {
            let mut ends = ChannelEnds::default();
            ends.add(1, true);
            ends.add(1, false);

            let send = ends.find(1, true).unwrap();
            ends.release_end(send, true);
            ends.release_end(send, true);
            assert_eq!(ends.numsendopen, 0);
            assert_eq!(ends.numrecvopen, 1);
            assert!(ends.is_open());

            let recv = ends.find(1, false).unwrap();
            ends.release_end(recv, false);
            assert_eq!(ends.numrecvopen, 0);
            assert!(!ends.is_open());
        }
    }
}
