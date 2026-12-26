/*! The python `frame` type.

*/

use super::{PyAnyDict, PyAsyncGen, PyCode, PyCoroutine, PyGenerator, PyIntRef};
#[cfg(feature = "threading")]
use crate::frame::with_stopped_world;
use crate::{
    AsObject, Context, Py, PyObjectRef, PyPayload, PyRef, PyResult, VirtualMachine,
    class::PyClassImpl,
    frame::{FrameObject, FrameOwner},
    function::PySetterValue,
};
use core::sync::atomic::Ordering::Relaxed;
#[allow(unused_imports)]
use rustpython_common::atomic::Radium;
use rustpython_compiler_core::bytecode::{self, Constant, Instruction, StackEffect};
use stack_analysis::*;

/// Stack state analysis for safe line-number jumps.
///
/// Models the evaluation stack as a 64-bit integer, encoding the kind of each
/// stack entry in 3-bit blocks. Used by `set_f_lineno` to verify that a jump
/// is safe and to determine how many values need to be popped.
pub(crate) mod stack_analysis {
    use super::*;

    const BITS_PER_BLOCK: u32 = 3;
    const MASK: i64 = (1 << BITS_PER_BLOCK) - 1; // 0b111
    const MAX_STACK_ENTRIES: u32 = 63 / BITS_PER_BLOCK; // 21
    const WILL_OVERFLOW: u64 = 1u64 << ((MAX_STACK_ENTRIES - 1) * BITS_PER_BLOCK);

    pub(crate) const EMPTY_STACK: i64 = 0;
    pub(crate) const UNINITIALIZED: i64 = -2;
    pub(crate) const OVERFLOWED: i64 = -1;

    /// Kind of a stack entry.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    #[repr(i64)]
    pub(crate) enum Kind {
        Iterator = 1,
        Except = 2,
        Object = 3,
        Null = 4,
        Lasti = 5,
    }

    impl Kind {
        const fn from_i64(v: i64) -> Option<Self> {
            Some(match v {
                1 => Self::Iterator,
                2 => Self::Except,
                3 => Self::Object,
                4 => Self::Null,
                5 => Self::Lasti,
                _ => return None,
            })
        }
    }

    pub(crate) const fn push_value(stack: i64, kind: i64) -> i64 {
        if (stack as u64) >= WILL_OVERFLOW {
            OVERFLOWED
        } else {
            (stack << BITS_PER_BLOCK) | kind
        }
    }

    pub(crate) const fn pop_value(stack: i64) -> i64 {
        stack >> BITS_PER_BLOCK
    }

    pub(crate) const fn top_of_stack(stack: i64) -> i64 {
        stack & MASK
    }

    const fn peek(stack: i64, n: u32) -> i64 {
        debug_assert!(n >= 1);
        (stack >> (BITS_PER_BLOCK * (n - 1))) & MASK
    }

    const fn stack_swap(stack: i64, n: u32) -> i64 {
        debug_assert!(n >= 1);
        let to_swap = peek(stack, n);
        let top = top_of_stack(stack);
        let shift = BITS_PER_BLOCK * (n - 1);
        let replaced_low = (stack & !(MASK << shift)) | (top << shift);
        (replaced_low & !MASK) | to_swap
    }

    const fn pop_to_level(mut stack: i64, level: u32) -> i64 {
        if level == 0 {
            return EMPTY_STACK;
        }
        let max_item: i64 = (1 << BITS_PER_BLOCK) - 1;
        let level_max_stack = max_item << ((level - 1) * BITS_PER_BLOCK);
        while stack > level_max_stack {
            stack = pop_value(stack);
        }
        stack
    }

    #[must_use]
    const fn compatible_kind(from: i64, to: i64) -> bool {
        if to == 0 {
            false
        } else if to == Kind::Object as i64 {
            from != Kind::Null as i64
        } else if to == Kind::Null as i64 {
            true
        } else {
            from == to
        }
    }

    #[must_use]
    pub(crate) const fn compatible_stack(from_stack: i64, to_stack: i64) -> bool {
        if from_stack < 0 || to_stack < 0 {
            return false;
        }
        let mut from = from_stack;
        let mut to = to_stack;
        while from > to {
            from = pop_value(from);
        }
        while from != 0 {
            let from_top = top_of_stack(from);
            let to_top = top_of_stack(to);
            if !compatible_kind(from_top, to_top) {
                return false;
            }
            from = pop_value(from);
            to = pop_value(to);
        }
        to == 0
    }

    pub(crate) const fn explain_incompatible_stack(to_stack: i64) -> &'static str {
        debug_assert!(to_stack != 0);

        if to_stack == OVERFLOWED {
            return "stack is too deep to analyze";
        }

        if to_stack == UNINITIALIZED {
            return "can't jump into an exception handler, or code may be unreachable";
        }

        match Kind::from_i64(top_of_stack(to_stack)) {
            Some(Kind::Except) => "can't jump into an 'except' block as there's no exception",
            Some(Kind::Lasti) => "can't jump into a re-raising block as there's no location",
            Some(Kind::Iterator) => "can't jump into the body of a for loop",
            _ => "incompatible stacks",
        }
    }

    /// Analyze bytecode and compute the stack state at each instruction index.
    pub(crate) fn mark_stacks(code: &PyCode) -> Vec<i64> {
        let instructions = &*code.instructions;
        let len = instructions.len();
        let monitoring_data = code.monitoring_data.lock();
        let base_opcode = |i| {
            let mut op = code.instructions.read_op(i);
            if let Some(data) = monitoring_data.as_ref() {
                if matches!(op, Instruction::InstrumentedLine) {
                    op = Instruction::try_from(data.line_opcodes[i])
                        .expect("INSTRUMENTED_LINE without original opcode");
                }
                if matches!(op, Instruction::InstrumentedInstruction) {
                    op = Instruction::try_from(data.per_instruction_opcodes[i])
                        .expect("INSTRUMENTED_INSTRUCTION without original opcode");
                }
            }
            op.to_base().unwrap_or(op).deoptimize()
        };

        let mut stacks = vec![UNINITIALIZED; len + 1];
        stacks[0] = EMPTY_STACK;

        let mut todo = true;
        while todo {
            todo = false;

            let mut i = 0;
            while i < len {
                let mut next_stack = stacks[i];
                let mut opcode = base_opcode(i);
                let mut oparg: u32 = 0;

                // Accumulate EXTENDED_ARG prefixes
                while matches!(opcode, Instruction::ExtendedArg) {
                    oparg = (oparg << 8) | u32::from(u8::from(instructions[i].arg));
                    i += 1;
                    if i >= len {
                        break;
                    }
                    stacks[i] = next_stack;
                    opcode = base_opcode(i);
                }
                if i >= len {
                    break;
                }
                oparg = (oparg << 8) | u32::from(u8::from(instructions[i].arg));

                let caches = opcode.cache_entries();
                let next_i = i + 1 + caches;

                if next_stack == UNINITIALIZED {
                    i = next_i;
                    continue;
                }

                match opcode {
                    Instruction::PopJumpIfFalse { .. }
                    | Instruction::PopJumpIfTrue { .. }
                    | Instruction::PopJumpIfNone { .. }
                    | Instruction::PopJumpIfNotNone { .. } => {
                        // Relative forward: target = after_caches + delta
                        let j = next_i + oparg as usize;
                        next_stack = pop_value(next_stack);
                        let target_stack = next_stack;
                        if j < stacks.len() && stacks[j] == UNINITIALIZED {
                            stacks[j] = target_stack;
                        }
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                    Instruction::Send { .. } => {
                        // Relative forward: target = after_caches + delta
                        let j = next_i + oparg as usize;
                        if j < stacks.len() && stacks[j] == UNINITIALIZED {
                            stacks[j] = next_stack;
                        }
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                    Instruction::JumpForward { .. } => {
                        // Relative forward: target = after_caches + delta
                        let j = next_i + oparg as usize;
                        if j < stacks.len() && stacks[j] == UNINITIALIZED {
                            stacks[j] = next_stack;
                        }
                    }
                    Instruction::JumpBackward { .. }
                    | Instruction::JumpBackwardNoInterrupt { .. } => {
                        // Relative backward: target = after_caches - delta
                        let j = next_i - oparg as usize;
                        if j < stacks.len() && stacks[j] == UNINITIALIZED {
                            stacks[j] = next_stack;
                            if j < i {
                                todo = true;
                            }
                        }
                    }
                    Instruction::GetIter { .. } => {
                        next_stack = push_value(pop_value(next_stack), Kind::Iterator as i64);
                        next_stack = push_value(next_stack, Kind::Iterator as i64);
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                    Instruction::GetAiter => {
                        next_stack = push_value(pop_value(next_stack), Kind::Iterator as i64);
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                    Instruction::ForIter { .. } => {
                        // Both the body and the END_FOR target start with the
                        // next value pushed.
                        let target_stack = push_value(next_stack, Kind::Object as i64);
                        if next_i < stacks.len() {
                            stacks[next_i] = target_stack;
                        }
                        let j = next_i + oparg as usize;
                        if j < stacks.len() {
                            debug_assert!(stacks[j] == UNINITIALIZED || stacks[j] == target_stack);
                            stacks[j] = target_stack;
                        }
                    }
                    Instruction::EndAsyncFor => {
                        next_stack = pop_value(pop_value(next_stack));
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                    Instruction::PushExcInfo => {
                        next_stack = push_value(next_stack, Kind::Except as i64);
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                    Instruction::PopExcept => {
                        next_stack = pop_value(next_stack);
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                    Instruction::ReturnValue => {
                        // End of block, no fall-through
                    }
                    Instruction::RaiseVarargs { .. } => {
                        // End of block, no fall-through
                    }
                    Instruction::Reraise { .. } => {
                        // End of block, no fall-through
                    }
                    Instruction::PushNull => {
                        next_stack = push_value(next_stack, Kind::Null as i64);
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                    Instruction::LoadGlobal { .. } => {
                        next_stack = push_value(next_stack, Kind::Object as i64);
                        if oparg & 1 != 0 {
                            next_stack = push_value(next_stack, Kind::Null as i64);
                        }
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                    Instruction::LoadAttr { .. } => {
                        // LoadAttr: pops object, pushes result
                        // If oparg & 1, it also pushes Null (method load)
                        let attr_oparg = oparg;
                        if attr_oparg & 1 != 0 {
                            next_stack = pop_value(next_stack);
                            next_stack = push_value(next_stack, Kind::Object as i64);
                            next_stack = push_value(next_stack, Kind::Null as i64);
                        }
                        // else: default stack_effect handles it
                        else {
                            let effect: StackEffect = opcode.stack_effect_info(oparg);
                            let popped = effect.popped() as i64;
                            let pushed = effect.pushed() as i64;
                            for _ in 0..popped {
                                next_stack = pop_value(next_stack);
                            }
                            for _ in 0..pushed {
                                next_stack = push_value(next_stack, Kind::Object as i64);
                            }
                        }
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                    Instruction::Swap { .. } => {
                        let n = oparg;
                        next_stack = stack_swap(next_stack, n);
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                    Instruction::Copy { .. } => {
                        let n = oparg;
                        next_stack = push_value(next_stack, peek(next_stack, n));
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                    _ => {
                        // PyCompile_OpcodeStackEffect: apply the net delta so
                        // overlapping in/out (GET_ANEXT: aiter -- aiter, awaitable)
                        // keep the original kind of the surviving entries.
                        let mut delta = opcode.stack_effect(oparg);
                        while delta < 0 {
                            next_stack = pop_value(next_stack);
                            delta += 1;
                        }
                        while delta > 0 {
                            next_stack = push_value(next_stack, Kind::Object as i64);
                            delta -= 1;
                        }
                        if next_i < stacks.len() {
                            stacks[next_i] = next_stack;
                        }
                    }
                }
                i = next_i;
            }

            // Scan exception table
            let exception_table = bytecode::decode_exception_table(&code.exceptiontable);
            for entry in &exception_table {
                let start_offset = entry.start as usize;
                let handler = entry.target as usize;
                let level = entry.depth as u32;
                let has_lasti = entry.push_lasti;

                if start_offset < stacks.len()
                    && stacks[start_offset] != UNINITIALIZED
                    && handler < stacks.len()
                    && stacks[handler] == UNINITIALIZED
                {
                    todo = true;
                    let mut target_stack = pop_to_level(stacks[start_offset], level);
                    if has_lasti {
                        target_stack = push_value(target_stack, Kind::Lasti as i64);
                    }
                    target_stack = push_value(target_stack, Kind::Except as i64);
                    stacks[handler] = target_stack;
                }
            }
        }

        stacks
    }

    /// Build a mapping from instruction index to line number.
    /// Returns -1 for indices with no line start.
    pub(crate) fn mark_lines<C: Constant>(code: &bytecode::CodeObject<C>) -> Vec<i32> {
        let len = code.instructions.len();
        let mut line_starts = vec![-1i32; len];
        let mut last_line: i32 = -1;

        for (i, (loc, _)) in code.locations.iter().enumerate() {
            if i >= len {
                break;
            }
            let line = loc.line.get() as i32;
            if line != last_line && line > 0 {
                line_starts[i] = line;
                last_line = line;
            }
        }
        line_starts
    }

    /// Find the first line number >= `line` that has code.
    pub(crate) fn first_line_not_before(lines: &[i32], line: i32) -> i32 {
        let mut result = i32::MAX;
        for &l in lines {
            if l >= line && l < result {
                result = l;
            }
        }
        if result == i32::MAX { -1 } else { result }
    }
}

pub(crate) fn init(context: &'static Context) {
    FrameObject::extend_class(context, context.types.frame_type);
}

impl FrameObject {
    fn repr_str(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<String> {
        let code = zelf.iframe().code();
        let file_repr = code.source_path().to_owned().as_object().repr(vm)?;
        let lineno = zelf.lineno();
        let name = code.code.obj_name.as_wtf8();
        let ptr = zelf as *const Py<Self> as usize;
        Ok(format!(
            "<frame at {ptr:#x}, file {}, line {lineno}, code {name}>",
            file_repr.as_wtf8(),
        ))
    }
}

impl FrameObject {
    /// Find the live source InterpreterFrame on the TLS chain for a
    /// materialized FrameObject. Returns the raw pointer if found, or null
    /// if this FrameObject has no live source (already returned or not
    /// currently executing on this thread).
    pub(crate) fn find_live_source_iframe(&self) -> *const crate::frame::InterpreterFrame {
        let self_py_ptr = unsafe { Py::<Self>::from_payload_ptr(self) } as usize;
        let mut cur = crate::vm::thread::get_current_frame();
        while !cur.is_null() {
            let materialized = unsafe { (*cur).materialized.load(Relaxed) };
            if materialized == self_py_ptr {
                return cur;
            }
            cur = unsafe { &*cur }.previous();
        }
        core::ptr::null()
    }
}

impl FrameObject {
    /// Current line, or -1 when the linetable has no line for lasti.
    pub fn lineno(&self) -> i32 {
        self.f_code().addr2line(self.f_lasti() as i32)
    }

    pub fn f_code(&self) -> PyRef<PyCode> {
        self.iframe().code().to_owned()
    }
    fn f_lasti(&self) -> u32 {
        // Byte offset of the current opcode. lasti is stored as the next
        // instruction index (see FrameObject::run), so the executing unit
        // is lasti-1.
        let live = self.find_live_source_iframe();
        let val = if !live.is_null() {
            unsafe { (*live).lasti.load(Relaxed) }
        } else {
            self.cross_thread_live_lasti()
                .unwrap_or_else(|| self.lasti())
        };
        if val == 0 { 0 } else { (val - 1) * 2 }
    }

    /// Live instruction index of a frame still running on another thread.
    ///
    /// `find_live_source_iframe` only walks this thread's TLS chain, so a
    /// reader that did not materialize the frame itself would otherwise keep
    /// the `lasti` copied at materialize time. The source pointer is only
    /// followed with the world stopped and `attached_tid` still set: the
    /// owner clears both in `detach()` before freeing the iframe.
    #[cfg(feature = "threading")]
    fn cross_thread_live_lasti(&self) -> Option<u32> {
        let attached = self.iframe().attached_tid();
        if attached == 0 || attached == crate::frame::current_thread_ident() {
            return None;
        }
        let src = self.iframe().cold_opt()?.source_iframe.load(Relaxed);
        if src == 0 {
            return None;
        }
        crate::vm::thread::try_with_current_vm(|vm| {
            with_stopped_world(vm, || {
                if self.iframe().attached_tid() == 0 {
                    return None;
                }
                let src = self.iframe().cold_opt()?.source_iframe.load(Relaxed);
                if src == 0 {
                    return None;
                }
                Some(unsafe {
                    (*(src as *const crate::frame::InterpreterFrame))
                        .lasti
                        .load(Relaxed)
                })
            })
        })
        .flatten()
    }

    #[cfg(not(feature = "threading"))]
    fn cross_thread_live_lasti(&self) -> Option<u32> {
        None
    }
}

#[pyclass(
    itemsize = core::mem::size_of::<crate::PyObjectRef>(),
    flags(DISALLOW_INSTANTIATION),
    with(Py )
)]
impl FrameObject {
    #[pymethod]
    #[inline]
    fn __repr__(
        zelf: &::rustpython_vm::PyObject,
        vm: &VirtualMachine,
    ) -> PyResult<::rustpython_vm::builtins::PyStrRef> {
        let zelf = zelf
            .downcast_ref::<Self>()
            .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
        Ok(vm.ctx.new_str(Self::repr_str(zelf, vm)?))
    }
}

#[pyclass]
impl Py<FrameObject> {
    #[pymethod]
    // = frame_clear_impl
    fn clear(&self, vm: &VirtualMachine) -> PyResult<()> {
        // Materialized stack frames are FrameObject-owned even while their
        // source iframe is still executing. TLS lookup below only sees the
        // calling thread, so attached_tid is the cross-thread-safe execution
        // state check.
        if self.iframe().attached_tid() != 0 {
            return Err(vm.new_runtime_error("cannot clear an executing frame"));
        }
        let owner = FrameOwner::from_i8(
            self.iframe()
                .owner
                .load(core::sync::atomic::Ordering::Acquire),
        );
        match owner {
            FrameOwner::Generator => {
                // RETURN_GENERATOR executes the creation preamble, so lasti
                // no longer distinguishes a created frame from a suspended one.
                if let Some(owner) = self.iframe().generator.to_owned() {
                    let coro = if let Some(coro) = owner.downcast_ref::<PyCoroutine>() {
                        coro.as_coro()
                    } else if let Some(async_gen) = owner.downcast_ref::<PyAsyncGen>() {
                        async_gen.as_coro()
                    } else if let Some(generator) = owner.downcast_ref::<PyGenerator>() {
                        generator.as_coro()
                    } else {
                        unreachable!("generator-owned frame has no coroutine owner")
                    };
                    coro.clear_frame(&owner, vm)?;
                }
                return Ok(());
            }
            FrameOwner::Thread => {
                return Err(vm.new_runtime_error("cannot clear an executing frame"));
            }
            FrameOwner::FrameObject => {
                if !self.find_live_source_iframe().is_null() {
                    return Err(vm.new_runtime_error("cannot clear an executing frame"));
                }
            }
        }

        // Move references out before dropping them. Their finalizers may
        // re-enter this frame, so no locals borrow or cold-data lock may be
        // held while they run.
        let fastlocals = {
            // SAFETY: FrameObject is not executing (detached or stopped).
            let slots = unsafe { self.fastlocals_mut() };
            slots
                .iter_mut()
                .filter_map(Option::take)
                .collect::<Vec<_>>()
        };

        // Clear the evaluation stack and cell references
        self.clear_stack_and_cells();

        let (temporary_refs, extra_locals, locals_cache, overwritten, retained_back) =
            match self.iframe().cold_opt() {
                Some(cold) => (
                    core::mem::take(&mut *cold.temporary_refs.lock()),
                    cold.f_extra_locals.lock().take(),
                    cold.f_locals_cache.lock().take(),
                    core::mem::take(&mut *cold.f_overwritten_fast_locals.lock()),
                    cold.retained_back.lock().take(),
                ),
                None => (Vec::new(), None, None, Vec::new(), None),
            };
        drop((
            fastlocals,
            temporary_refs,
            extra_locals,
            locals_cache,
            overwritten,
            retained_back,
        ));

        Ok(())
    }

    #[pygetset]
    pub fn f_locals(&self, vm: &VirtualMachine) -> PyResult {
        // A frame still running on another thread has empty fast locals on
        // this object; copy the owner's slots with the world stopped.
        #[cfg(feature = "threading")]
        if self.is_executing_on_other_thread() {
            return self.snapshot_other_thread_locals(vm).map(Into::into);
        }
        if self.uses_locals_proxy(vm)? {
            let proxy = crate::builtins::FrameLocalsProxy::new(self.to_owned());
            Ok(proxy.into_ref(&vm.ctx).into())
        } else {
            Ok(self.iframe().locals.clone_mapping(vm).into())
        }
    }

    #[pygetset]
    fn f_generator(&self) -> Option<PyObjectRef> {
        self.iframe().generator.to_owned()
    }

    #[pygetset]
    pub fn f_back(&self, #[allow(unused)] vm: &VirtualMachine) -> Option<PyRef<FrameObject>> {
        let mut prev = self.previous_iframe();

        // For materialized frames (previous == 0), find the source iframe on
        // the TLS chain and use its `previous` instead.
        if prev.is_null() {
            // materialized stores `*const Py<FrameObject>` as usize.
            // `self` is `&Py<FrameObject>` — compare addresses directly.
            let self_py_ptr = self as *const Self as usize;
            let mut cur = crate::vm::thread::get_current_frame();
            while !cur.is_null() {
                let materialized = unsafe { (*cur).materialized.load(Relaxed) };
                if materialized == self_py_ptr {
                    // Found the source iframe — use its previous
                    prev = unsafe { (*cur).previous() };
                    break;
                }
                cur = unsafe { (*cur).previous() };
            }
            if prev.is_null() {
                // Check retained_back for frames whose callers have returned
                let retained = self.iframe().cold().retained_back.lock().clone();
                if let Some(frame) = retained {
                    return Some(frame);
                }
                #[cfg(feature = "threading")]
                {
                    let attached = self.iframe().attached_tid();
                    if attached != 0 && attached != crate::frame::current_thread_ident() {
                        return f_back_from_attached_thread(self, vm, attached);
                    }
                }
                return None;
            }
        }

        // Walk the TLS chain to find the prev iframe and materialize it.
        // This handles both heap-allocated FrameObjects and stack-allocated
        // iframes that haven't been observed yet.
        {
            let mut cur = crate::vm::thread::get_current_frame();
            while !cur.is_null() {
                if core::ptr::eq(cur, prev) {
                    // SAFETY: cur was found on this thread's live active chain.
                    let cur = unsafe { crate::frame::first_complete_iframe(cur) };
                    if cur.is_null() {
                        return None;
                    }
                    let iframe_ref = unsafe { &*cur };
                    let fo = iframe_ref.materialize(vm);
                    return Some(fo.to_owned());
                }
                cur = unsafe { (*cur).previous() };
            }
        }

        // The caller already returned — check retained_back
        let retained = self.iframe().cold().retained_back.lock().clone();
        if let Some(frame) = retained {
            return Some(frame);
        }

        // The caller lives on another thread. Use stop-the-world to
        // safely materialize the cross-thread frame chain.
        #[cfg(feature = "threading")]
        {
            // Enter STW before dereferencing the caller — the owning thread may
            // return and free the stack-allocated iframe at any time.
            vm.state.stop_the_world.stop_the_world(&vm.state);
            scopeguard::defer! { vm.state.stop_the_world.start_the_world(&vm.state); }
            // `prev` was read while the owning thread was running, which may
            // have unlinked this frame and freed the caller since.
            // SAFETY: the world is stopped, preserving the live chain.
            let prev = unsafe { crate::frame::first_complete_iframe(self.previous_iframe()) };
            if prev.is_null() {
                return self.iframe().cold().retained_back.lock().clone();
            }
            let prev_ref = unsafe { &*prev };
            // Fast path: already materialized.
            if let Some(fo) = prev_ref.frame_obj() {
                return Some(fo.to_owned());
            }
            // Slow path: copy the whole chain, linked through retained_back.
            // SAFETY: the world is stopped, so the owning thread is parked.
            let fo = unsafe {
                prev_ref.materialize_complete_detached_chain(vm, self.iframe().attached_tid())
            };
            return Some(fo);
        }

        #[allow(unreachable_code)]
        None
    }

    #[pygetset]
    pub fn f_globals(&self) -> PyRef<PyAnyDict> {
        self.iframe().globals().to_owned()
    }

    #[pygetset]
    pub fn f_builtins(&self) -> PyObjectRef {
        self.iframe().builtins().to_owned()
    }

    #[pygetset]
    pub fn f_code(&self) -> PyRef<PyCode> {
        self.payload.f_code()
    }

    #[pygetset]
    fn f_lasti(&self) -> u32 {
        self.payload.f_lasti()
    }

    #[pygetset]
    fn f_lineno(&self) -> Option<usize> {
        let lineno = self.lineno();
        (lineno >= 0).then_some(lineno as usize)
    }

    #[pygetset(setter)]
    fn set_f_lineno(&self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
        let l_new_lineno = match value {
            PySetterValue::Assign(val) => {
                let line_ref: PyIntRef = val
                    .downcast()
                    .map_err(|_| vm.new_value_error("lineno must be an integer"))?;
                line_ref
                    .try_to_primitive::<i32>(vm)
                    .map_err(|_| vm.new_value_error("lineno must be an integer"))?
            }
            PySetterValue::Delete => {
                return Err(vm.new_attribute_error("cannot delete attribute"));
            }
        };

        let Some(what_event) = vm.what_event.get() else {
            return Err(
                vm.new_value_error("f_lineno can only be set in a trace function".to_owned())
            );
        };
        {
            use crate::stdlib::sys::monitoring::MonitoringEvent as Ev;
            match what_event {
                Ev::PyResume
                | Ev::Jump
                | Ev::Branch
                | Ev::BranchLeft
                | Ev::BranchRight
                | Ev::Line
                | Ev::PyYield => {}
                Ev::PyStart => {
                    return Err(vm.new_value_error(
                        "can't jump from the 'call' trace event of a new frame".to_owned(),
                    ));
                }
                Ev::Call | Ev::CReturn => {
                    return Err(vm.new_value_error("can't jump during a call".to_owned()));
                }
                Ev::PyReturn
                | Ev::PyUnwind
                | Ev::PyThrow
                | Ev::Raise
                | Ev::CRaise
                | Ev::Instruction
                | Ev::ExceptionHandled => {
                    return Err(
                        vm.new_value_error("can only jump from a 'line' trace event".to_owned())
                    );
                }
                Ev::StopIteration | Ev::Reraise => {
                    return Err(vm.new_system_error("unexpected event type".to_owned()));
                }
            }
        }

        // The iframe to change: the live one if this frame is executing.
        let live = self.find_live_source_iframe();
        let target = if !live.is_null() {
            unsafe { &*live }
        } else {
            self.iframe()
        };
        let fired_event = core::ptr::from_ref(target) as usize == vm.what_event_frame.get();
        if !fired_event {
            // Only the frame that fired the event finishes the jump. A frame
            // further out is in the middle of an instruction. Resuming a
            // suspended frame pushes the value sent to it, and throwing into
            // it looks up the handler of the instruction before the target.
            if !live.is_null() || self.is_executing_on_other_thread() {
                return Err(vm.new_value_error("can't jump during a call"));
            }
            if FrameOwner::from_i8(self.iframe().owner.load(Relaxed)) == FrameOwner::Generator {
                return Err(vm.new_value_error("f_lineno can only be set in a trace function"));
            }
        }

        let first_line = self
            .iframe()
            .code()
            .first_line_number
            .map_or(1, |n| n.get() as i32);

        if l_new_lineno < first_line {
            return Err(vm.new_value_error(format!(
                "line {l_new_lineno} comes before the current code block"
            )));
        }

        let py_code: &Py<PyCode> = self.iframe().code();
        let code = &py_code.code;
        let lines = mark_lines(code);

        // Find the first line >= target that has actual code
        let new_lineno = first_line_not_before(&lines, l_new_lineno);
        if new_lineno < 0 {
            return Err(vm.new_value_error(format!(
                "line {l_new_lineno} comes after the current code block"
            )));
        }

        let stacks = mark_stacks(py_code);
        let len = self.iframe().code().instructions.len();

        // lasti points past the current instruction (already incremented).
        // stacks[lasti - 1] gives the stack state before executing the
        // instruction that triggered this trace event, which is the current
        // evaluation stack.  Read from the live iframe when available so the
        // value reflects the actual execution position.
        let current_lasti = target.lasti.load(Relaxed) as usize;
        let start_idx = current_lasti.saturating_sub(1);
        let start_stack = if start_idx < stacks.len() {
            stacks[start_idx]
        } else {
            OVERFLOWED
        };
        let mut best_stack = OVERFLOWED;
        let mut best_addr: i32 = -1;
        let mut err: i32 = -1;
        let mut msg = "cannot find bytecode for specified line";

        for i in 0..len {
            if lines[i] == new_lineno {
                let target_stack = stacks[i];
                if compatible_stack(start_stack, target_stack) {
                    err = 0;
                    if target_stack > best_stack {
                        best_stack = target_stack;
                        best_addr = i as i32;
                    }
                } else if err < 0 {
                    if start_stack == OVERFLOWED {
                        msg = "stack to deep to analyze";
                    } else if start_stack == UNINITIALIZED {
                        msg = "can't jump from unreachable code";
                    } else {
                        msg = explain_incompatible_stack(target_stack);
                        err = 1;
                    }
                }
            }
        }

        if err != 0 {
            return Err(vm.new_value_error(msg.to_owned()));
        }

        // Count how many entries to pop
        let mut pop_count = 0usize;
        {
            let mut s = start_stack;
            while s > best_stack {
                pop_count += 1;
                s = pop_value(s);
            }
        }

        // The model does not tell what an object on the stack is.
        if fired_event && !target.stack_allows_jump(best_addr as usize, pop_count, vm) {
            return Err(vm.new_value_error("incompatible stacks"));
        }

        // Bind None into any NULL localsplus slots the jump target may
        // assume exist, rather than leaving LOAD_FAST to raise later.
        let unbound = {
            let fastlocals = unsafe {
                let ptr = target as *const crate::frame::InterpreterFrame
                    as *mut crate::frame::InterpreterFrame;
                (*ptr).localsplus.fastlocals()
            };
            fastlocals.iter().filter(|slot| slot.is_none()).count()
        };
        if unbound > 0 {
            let s = if unbound == 1 { "" } else { "s" };
            crate::stdlib::_warnings::warn(
                vm.ctx.exceptions.runtime_warning,
                format!("assigning None to {unbound} unbound local{s}"),
                1,
                vm,
            )?;
            let none = vm.ctx.none();
            let fastlocals = unsafe {
                let ptr = target as *const crate::frame::InterpreterFrame
                    as *mut crate::frame::InterpreterFrame;
                (*ptr).localsplus.fastlocals_mut()
            };
            for slot in fastlocals.iter_mut() {
                if slot.is_none() {
                    *slot = Some(none.clone());
                }
            }
        }

        // Store the pending unwind and new lasti together: the warning above can
        // raise, and an earlier callback can have requested a jump already.
        let cold = target.cold();
        cold.pending_stack_pops.store(pop_count as u32, Relaxed);
        cold.pending_unwind_from_stack.store(start_stack, Relaxed);
        target.lasti.store(best_addr as u32, Relaxed);
        Ok(())
    }

    #[pygetset]
    fn f_trace(&self, vm: &VirtualMachine) -> PyObjectRef {
        // Read from live source iframe if available.
        let live = self.find_live_source_iframe();
        let trace = if !live.is_null() {
            unsafe { &*live }.cold().trace.lock().clone()
        } else {
            self.iframe().cold().trace.lock().clone()
        };
        trace.unwrap_or_else(|| vm.ctx.none())
    }

    #[pygetset(setter)]
    fn set_f_trace(&self, value: PySetterValue, vm: &VirtualMachine) {
        let trace = match value {
            PySetterValue::Assign(v) => {
                if vm.is_none(&v) {
                    None
                } else {
                    Some(v)
                }
            }
            PySetterValue::Delete => None,
        };
        // Whether this assignment turns tracing on for a frame that was
        // previously untraced (e.g. bdb stepping back into a caller frame
        // that had no f_trace). If so, `prev_line` may be stale -- it is
        // only updated on the cold trace-event path -- and must be
        // synced again to the currently-executing line so the next instruction
        // doesn't fire a spurious 'line' event. See
        // `InterpreterFrame::sync_prev_line_from_lasti`.
        //
        // Determine the canonical iframe to check/update *before* writing
        // anything: for a live materialized frame, `self.iframe()` and the
        // live source iframe found below alias the same underlying storage,
        // so checking "was it unset" after writing through one of them
        // would always observe the just-written value through the other.
        let trace_is_some = trace.is_some();
        let live = self.find_live_source_iframe();
        let canonical = if !live.is_null() {
            unsafe { &*live }
        } else {
            self.iframe()
        };
        let was_unset = canonical.cold().trace.lock().is_none();

        // Set on the materialized FrameObject.
        // Keep replaced traces alive until both copies are updated and no
        // trace lock is held: their finalizers can access this frame again.
        let previous = core::mem::replace(&mut *self.iframe().cold().trace.lock(), trace.clone());
        // Also propagate to the live source iframe if this is a
        // materialized copy of a stack-allocated frame, so pdb's
        // f_trace assignment takes effect on the executing frame.
        let previous_live = if !live.is_null() {
            core::mem::replace(&mut *unsafe { &*live }.cold().trace.lock(), trace)
        } else {
            None
        };

        if was_unset && trace_is_some {
            canonical.sync_prev_line_from_lasti();
        }
        drop((previous, previous_live));
    }

    #[pygetset]
    fn f_trace_opcodes(&self, vm: &VirtualMachine) -> PyObjectRef {
        let trace_opcodes = self.iframe().cold().trace_opcodes.lock();
        vm.ctx.new_bool(*trace_opcodes).into()
    }

    #[pygetset(setter)]
    fn set_f_trace_opcodes(&self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
        match value {
            PySetterValue::Assign(value) => {
                if !value.class().is(vm.ctx.types.bool_type) {
                    return Err(vm.new_type_error("attribute value type must be bool"));
                }
                let val = value.is(&vm.ctx.true_value);
                *self.iframe().cold().trace_opcodes.lock() = val;
                // Propagate to live source iframe.
                let live = self.find_live_source_iframe();
                if !live.is_null() {
                    *unsafe { &*live }.cold().trace_opcodes.lock() = val;
                }

                // TODO: Implement the equivalent of _PyEval_SetOpcodeTrace()

                Ok(())
            }
            PySetterValue::Delete => Err(vm.new_attribute_error(
                "attribute 'f_trace_opcodes' of 'frame' objects cannot be deleted",
            )),
        }
    }
}

/// `f_back` for a frame whose source iframe is still running on `owner_tid`.
/// The world is stopped before the source pointer is followed.
#[cfg(feature = "threading")]
fn f_back_from_attached_thread(
    zelf: &Py<FrameObject>,
    vm: &VirtualMachine,
    owner_tid: u64,
) -> Option<PyRef<FrameObject>> {
    with_stopped_world(vm, || {
        if zelf.iframe().attached_tid() == 0 {
            return None;
        }
        let src = zelf.iframe().cold_opt()?.source_iframe.load(Relaxed);
        if src == 0 {
            return None;
        }
        let prev = unsafe { (*(src as *const crate::frame::InterpreterFrame)).previous() };
        // SAFETY: the world is stopped, preserving the live chain.
        let prev = unsafe { crate::frame::first_complete_iframe(prev) };
        if prev.is_null() {
            return None;
        }
        let prev_ref = unsafe { &*prev };
        if let Some(fo) = prev_ref.frame_obj() {
            return Some(fo.to_owned());
        }
        Some(unsafe { prev_ref.materialize_complete_detached_chain(vm, owner_tid) })
    })
}
