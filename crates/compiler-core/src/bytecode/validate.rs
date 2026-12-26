//! Verification of untrusted bytecode.
//!
//! The interpreter does not check most of what it assumes about a code object.
//! It takes for granted that operands are on the stack and not NULL, that some
//! of them have a certain type, that borrowed stack entries outlive the local
//! they were loaded from, and that indices are in range. [`verify`] proves all
//! of that by running the bytecode on abstract stacks until nothing changes.

use super::{
    CO_FAST_CELL, CO_FAST_FREE, CO_FAST_LOCAL, CodeFlags, CodeObject, CodeUnit, Constant,
    ExceptionTableEntry, OpArg, Opcode, StackEffect, UnverifiedCodeObject,
    oparg::{ImportName, LoadAttr, LoadGlobal, LoadSuperAttr, UnpackExArgs, VarNums},
};
use crate::varint::{read_varint, read_varint_with_start};
use alloc::{
    boxed::Box,
    collections::{BTreeSet, BinaryHeap},
    vec,
    vec::Vec,
};
use core::{cmp::Reverse, fmt, mem};
use stack::{Borrow, Kind, Nullness, Slot, State};

mod stack;

/// Error returned when a code object fails verification.
///
/// Positions are code unit indices; messages show them as byte offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BytecodeValidationError {
    EmptyBytecode,
    InvalidStackSize,
    FrameTooLarge,
    InvalidArgumentCount,
    InvalidLocalKinds,
    InvalidLocations,
    InvalidExceptionTable,
    TooComplex,
    InvalidOpcode(usize),
    TruncatedExtendedArg(usize),
    TooManyExtendedArgs(usize),
    OpargOutOfRange(usize),
    TruncatedCache(usize),
    InvalidCache(usize),
    InvalidConstIndex(usize),
    InvalidNameIndex(usize),
    InvalidLocalIndex(usize),
    InvalidFreeVarCount(usize),
    YieldOutsideGenerator(usize),
    InvalidJumpTarget(usize),
    InvalidExceptionHandler(usize),
    StackUnderflow(usize),
    StackOverflow(usize),
    InconsistentStackDepth(usize),
    NullOperand(usize),
    WrongOperandKind(usize),
    BorrowedLocalReleased(usize),
    FallthroughPastEnd(usize),
}

impl fmt::Display for BytecodeValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (what, unit) = match *self {
            Self::EmptyBytecode => return f.write_str("empty instruction stream"),
            Self::InvalidStackSize => return f.write_str("co_stacksize out of range"),
            Self::FrameTooLarge => return f.write_str("too many locals and stack slots"),
            Self::InvalidArgumentCount => {
                return f.write_str("argument counts do not match the local variables");
            }
            Self::InvalidLocalKinds => {
                return f.write_str("local variable kinds do not match the variable names");
            }
            Self::InvalidLocations => {
                return f.write_str("number of locations does not match the instructions");
            }
            Self::InvalidExceptionTable => return f.write_str("malformed exception table"),
            Self::TooComplex => return f.write_str("control flow too complex to verify"),
            Self::InvalidOpcode(pc) => ("invalid or non-base opcode at", pc),
            Self::TruncatedExtendedArg(pc) => {
                ("EXTENDED_ARG without a following instruction at", pc)
            }
            Self::TooManyExtendedArgs(pc) => ("too many EXTENDED_ARG prefixes at", pc),
            Self::OpargOutOfRange(pc) => ("oparg out of range at", pc),
            Self::TruncatedCache(pc) => ("truncated inline cache at", pc),
            Self::InvalidCache(pc) => ("inline cache holds an instruction at", pc),
            Self::InvalidConstIndex(pc) => ("constant index out of range at", pc),
            Self::InvalidNameIndex(pc) => ("name index out of range at", pc),
            Self::InvalidLocalIndex(pc) => ("local variable index out of range at", pc),
            Self::InvalidFreeVarCount(pc) => ("free variable count out of range at", pc),
            Self::YieldOutsideGenerator(pc) => ("yield without a generator flag at", pc),
            Self::InvalidJumpTarget(pc) => ("invalid jump target at", pc),
            Self::InvalidExceptionHandler(pc) => ("invalid exception handler for", pc),
            Self::StackUnderflow(pc) => ("stack underflow at", pc),
            Self::StackOverflow(pc) => ("stack overflow at", pc),
            Self::InconsistentStackDepth(pc) => ("inconsistent stack depth at", pc),
            Self::NullOperand(pc) => ("operand may be NULL at", pc),
            Self::WrongOperandKind(pc) => ("operand type cannot be proved at", pc),
            Self::BorrowedLocalReleased(pc) => {
                ("local variable released while borrowed by the stack at", pc)
            }
            Self::FallthroughPastEnd(pc) => ("execution falls off end of bytecode after", pc),
        };
        write!(f, "{what} offset {}", unit * mem::size_of::<CodeUnit>())
    }
}

impl core::error::Error for BytecodeValidationError {}

type Result<T, E = BytecodeValidationError> = core::result::Result<T, E>;

const MAX_EXTENDED_ARGS: usize = 3;
// Keep `stack_effect_info`'s internal `i32` arithmetic (e.g. `oparg * 2`,
// `5 + (oparg - 1)`) well clear of overflow.
const MAX_SAFE_OPARG: u32 = (i32::MAX as u32) / 4;
/// Largest cached small integer, which is what `LOAD_SMALL_INT` can push.
const MAX_SMALL_INT: u32 = 256;
/// Limit on locals plus stack slots, so that the size of a frame cannot
/// overflow and stays within what an allocator can be expected to serve.
const MAX_FRAME_SLOTS: usize = 1 << 24;
/// Each code unit may cost this many stack slot visits, on top of
/// [`BASE_WORK`]. Compiled code stays far below; the limit bounds the time and
/// memory that crafted code can take.
const WORK_PER_UNIT: usize = 64;
const BASE_WORK: usize = 1 << 24;
/// Visits to one target after which its slack is widened to the maximum.
const SLACK_WIDEN_AFTER: u8 = 4;

fn requires_nonzero_oparg(op: Opcode) -> bool {
    matches!(
        op,
        Opcode::Copy
            | Opcode::Swap
            | Opcode::ListAppend
            | Opcode::ListExtend
            | Opcode::SetAdd
            | Opcode::SetUpdate
            | Opcode::DictUpdate
            | Opcode::DictMerge
            | Opcode::MapAdd
            // Function 0 is the invalid intrinsic.
            | Opcode::CallIntrinsic1
            | Opcode::CallIntrinsic2
    )
}

fn popped_before_raise(op: Opcode, effect: StackEffect) -> u32 {
    match op {
        Opcode::CleanupThrow
        | Opcode::Copy
        | Opcode::ForIter
        | Opcode::GetAnext
        | Opcode::GetLen
        | Opcode::ImportFrom
        | Opcode::MatchKeys
        | Opcode::MatchMapping
        | Opcode::MatchSequence
        | Opcode::PushExcInfo
        | Opcode::Swap
        | Opcode::WithExceptStart
        // `yield_value_event` runs before popping, and `gen.throw()` pushes
        // `None` back onto the stack before calling `unwind_blocks`.
        | Opcode::YieldValue => 0,
        Opcode::CheckExcMatch
        | Opcode::DictMerge
        | Opcode::DictUpdate
        | Opcode::ListAppend
        | Opcode::ListExtend
        | Opcode::Reraise
        | Opcode::Send
        | Opcode::SetAdd
        | Opcode::SetUpdate => 1,
        Opcode::MapAdd => 2,
        _ => effect.popped(),
    }
}

/// Decode every entry of `table`, or return `None` if any part of it is
/// malformed.
fn decode_exception_table_strict(table: &[u8]) -> Option<Vec<ExceptionTableEntry>> {
    let mut entries = Vec::new();
    let mut pos = 0;
    while pos < table.len() {
        let start = read_varint_with_start(table, &mut pos)?;
        let size = read_varint(table, &mut pos)?;
        let target = read_varint(table, &mut pos)?;
        let depth_lasti = read_varint(table, &mut pos)?;
        // A varint cut off by the end of the table still reads as a value, but
        // leaves the continuation bit set on the last byte.
        if table[pos - 1] & 0x40 != 0 {
            return None;
        }
        entries.push(ExceptionTableEntry {
            start,
            end: start.checked_add(size)?,
            target,
            depth: u16::try_from(depth_lasti >> 1).ok()?,
            push_lasti: (depth_lasti & 1) != 0,
        });
    }
    Some(entries)
}

/// Map each code unit to the first entry covering it, which is the one
/// `find_exception_handler` picks.
fn handlers_by_unit(
    entries: &[ExceptionTableEntry],
    len: usize,
) -> Vec<Option<&ExceptionTableEntry>> {
    fn first_free(next_free: &mut [usize], mut unit: usize) -> usize {
        while next_free[unit] != unit {
            next_free[unit] = next_free[next_free[unit]];
            unit = next_free[unit];
        }
        unit
    }

    let mut by_unit = vec![None; len];
    // Following `next_free` from a unit leads to the first unit at or after it
    // that has no entry yet, so overlapping entries do not rescan each other.
    let mut next_free: Vec<usize> = (0..=len).collect();
    for entry in entries {
        let end = (entry.end as usize).min(len);
        let mut unit = first_free(&mut next_free, (entry.start as usize).min(len));
        while unit < end {
            by_unit[unit] = Some(entry);
            next_free[unit] = unit + 1;
            unit = first_free(&mut next_free, unit + 1);
        }
    }
    by_unit
}

/// The parts of a code object that verification reads.
#[derive(Clone, Copy)]
struct CodeView<'a> {
    instructions: &'a [CodeUnit],
    exceptiontable: &'a [u8],
    stacksize: u32,
    flags: CodeFlags,
    posonlyarg_count: u32,
    arg_count: u32,
    kwonlyarg_count: u32,
    constants: usize,
    names: usize,
    varnames: usize,
    freevars: usize,
    localspluskinds: &'a [u8],
}

macro_rules! code_view {
    ($code:expr, $instructions:expr) => {
        CodeView {
            instructions: $instructions,
            exceptiontable: &$code.exceptiontable,
            stacksize: $code.max_stackdepth,
            flags: $code.flags,
            posonlyarg_count: $code.posonlyarg_count,
            arg_count: $code.arg_count,
            kwonlyarg_count: $code.kwonlyarg_count,
            constants: $code.constants.len(),
            names: $code.names.len(),
            varnames: $code.varnames.len(),
            freevars: $code.freevars.len(),
            localspluskinds: &$code.localspluskinds,
        }
    };
}

impl CodeView<'_> {
    /// Number of locals that hold an argument when a frame starts.
    fn total_args(&self) -> u64 {
        u64::from(self.arg_count)
            + u64::from(self.kwonlyarg_count)
            + u64::from(self.flags.contains(CodeFlags::VARARGS))
            + u64::from(self.flags.contains(CodeFlags::VARKEYWORDS))
    }

    /// Check the parts of the code object that do not depend on instructions.
    fn check_frame_layout(&self) -> Result<()> {
        if self.stacksize > i32::MAX as u32 {
            return Err(BytecodeValidationError::InvalidStackSize);
        }
        let nlocalsplus = self.localspluskinds.len();
        if nlocalsplus.saturating_add(self.stacksize as usize) > MAX_FRAME_SLOTS {
            return Err(BytecodeValidationError::FrameTooLarge);
        }
        if self.posonlyarg_count > self.arg_count || self.total_args() > self.varnames as u64 {
            return Err(BytecodeValidationError::InvalidArgumentCount);
        }
        // Locals come first, then the cells that are not locals, then the free
        // variables.
        let cells = nlocalsplus
            .checked_sub(self.varnames)
            .and_then(|rest| rest.checked_sub(self.freevars))
            .ok_or(BytecodeValidationError::InvalidLocalKinds)?;
        let (locals, rest) = self.localspluskinds.split_at(self.varnames);
        let (cells, frees) = rest.split_at(cells);
        let all = CO_FAST_LOCAL | CO_FAST_CELL | CO_FAST_FREE;
        for (kinds, mask, expected) in [
            // A local may be a cell too.
            (locals, all & !CO_FAST_CELL, CO_FAST_LOCAL),
            (cells, all, CO_FAST_CELL),
            (frees, all, CO_FAST_FREE),
        ] {
            if kinds.iter().any(|kind| kind & mask != expected) {
                return Err(BytecodeValidationError::InvalidLocalKinds);
            }
        }
        Ok(())
    }
}

/// What a code unit is part of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnitRole {
    /// First unit of an instruction, which is an `EXTENDED_ARG` if it has any.
    Start,
    /// A unit that follows an `EXTENDED_ARG` prefix.
    Prefixed,
    Cache,
}

/// An instruction with its prefixes and inline caches.
#[derive(Clone, Copy, Debug)]
struct Decoded {
    op: Opcode,
    oparg: u32,
    /// Unit of the opcode, after all prefixes.
    pc: usize,
    /// Unit after the inline caches.
    next_pc: usize,
}

impl Decoded {
    /// Decode the instruction starting at `start`.
    fn read(instructions: &[CodeUnit], start: usize) -> Result<Self> {
        let mut oparg = 0u32;
        let mut pc = start;
        let op = loop {
            let unit = instructions
                .get(pc)
                .ok_or(BytecodeValidationError::TruncatedExtendedArg(start))?;
            oparg = (oparg << 8) | u32::from(u8::from(unit.arg));
            let op = unit.op.as_opcode();
            if !matches!(op, Opcode::ExtendedArg) {
                break op;
            }
            pc += 1;
            if pc - start > MAX_EXTENDED_ARGS {
                return Err(BytecodeValidationError::TooManyExtendedArgs(start));
            }
        };
        Ok(Self {
            op,
            oparg,
            pc,
            next_pc: pc + 1 + op.cache_entries(),
        })
    }

    /// Unit the jump of this instruction leads to.
    fn jump_target(&self) -> Option<usize> {
        let distance = self.oparg as usize;
        match self.op {
            // The operand of `END_ASYNC_FOR` leads back to the `SEND` it finishes.
            Opcode::JumpBackward | Opcode::JumpBackwardNoInterrupt | Opcode::EndAsyncFor => {
                self.next_pc.checked_sub(distance)
            }
            _ => self.next_pc.checked_add(distance),
        }
    }
}

/// Locals an instruction names. Both are the same if there is only one.
fn local_operands(op: Opcode, oparg: u32) -> Option<(usize, usize)> {
    match op {
        Opcode::DeleteDeref
        | Opcode::DeleteFast
        | Opcode::LoadDeref
        | Opcode::LoadFast
        | Opcode::LoadFastAndClear
        | Opcode::LoadFastBorrow
        | Opcode::LoadFastCheck
        | Opcode::LoadFromDictOrDeref
        | Opcode::MakeCell
        | Opcode::StoreDeref
        | Opcode::StoreFast => Some((oparg as usize, oparg as usize)),
        Opcode::LoadFastBorrowLoadFastBorrow
        | Opcode::LoadFastLoadFast
        | Opcode::StoreFastLoadFast
        | Opcode::StoreFastStoreFast => {
            let (first, second) = VarNums::from_u32(oparg).indexes();
            Some((first.as_usize(), second.as_usize()))
        }
        _ => None,
    }
}

fn name_operand(op: Opcode, oparg: u32) -> Option<usize> {
    let name = match op {
        Opcode::LoadAttr => LoadAttr::from_u32(oparg).name_idx(),
        Opcode::LoadSuperAttr => LoadSuperAttr::from_u32(oparg).name_idx(),
        Opcode::LoadGlobal => LoadGlobal::from_u32(oparg).name_idx(),
        Opcode::ImportName => ImportName::from_u32(oparg).name_idx(),
        _ if op.has_name() => oparg.into(),
        _ => return None,
    };
    Some(name.as_usize())
}

/// Bytecode in which every instruction is well-formed on its own.
struct Verifier<'a> {
    code: CodeView<'a>,
    handler_at: Vec<Option<&'a ExceptionTableEntry>>,
    roles: Vec<UnitRole>,
    /// Units that more than one predecessor may lead to.
    is_target: Vec<bool>,
    targets: Vec<Option<Box<Target>>>,
    /// Targets whose state changed since they were last interpreted, in
    /// bytecode order so that most predecessors come first.
    worklist: BinaryHeap<Reverse<usize>>,
    scratch: Vec<Slot>,
    /// Locals that some instruction pushes without checking them. Nothing
    /// depends on whether the others are bound.
    pushed_unchecked: u16,
    work_left: usize,
}

/// Join of the states that lead to a jump target or exception handler.
struct Target {
    slots: Vec<Slot>,
    slack: u32,
    bound: u16,
    slack_changes: u8,
    queued: bool,
}

impl<'a> Verifier<'a> {
    /// Check each instruction on its own, reachable or not, and the targets of
    /// all exception handlers.
    fn new(code: CodeView<'a>, handlers: &'a [ExceptionTableEntry]) -> Result<Self> {
        let len = code.instructions.len();
        let mut this = Self {
            code,
            handler_at: handlers_by_unit(handlers, len),
            roles: vec![UnitRole::Cache; len],
            is_target: vec![false; len],
            targets: Vec::new(),
            worklist: BinaryHeap::new(),
            scratch: Vec::new(),
            pushed_unchecked: 0,
            work_left: len.saturating_mul(WORK_PER_UNIT).saturating_add(BASE_WORK),
        };
        this.targets.resize_with(len, || None);

        let mut start = 0;
        while start < len {
            let instr = Decoded::read(code.instructions, start)?;
            this.check_instruction(&instr)?;
            if matches!(instr.op, Opcode::StoreFastLoadFast) {
                let (_, loaded) = VarNums::from_u32(instr.oparg).indexes();
                this.pushed_unchecked |= stack::bound_bit(loaded.as_usize());
            }
            this.roles[start] = UnitRole::Start;
            this.roles[start + 1..=instr.pc].fill(UnitRole::Prefixed);
            start = instr.next_pc;
        }

        // Targets can be checked only now that all roles are known.
        let mut start = 0;
        while start < len {
            let instr = Decoded::read(code.instructions, start)?;
            if instr.op.has_jump() {
                let target = instr
                    .jump_target()
                    .filter(|&target| this.is_start(target))
                    .ok_or(BytecodeValidationError::InvalidJumpTarget(instr.pc))?;
                this.is_target[target] = true;
                if matches!(instr.op, Opcode::ForIter) {
                    let target = this.for_iter_exit(target);
                    if !this.is_start(target) {
                        return Err(BytecodeValidationError::InvalidJumpTarget(instr.pc));
                    }
                    this.is_target[target] = true;
                }
            }
            start = instr.next_pc;
        }
        for entry in handlers {
            let target = entry.target as usize;
            if !this.is_start(target) {
                return Err(BytecodeValidationError::InvalidExceptionHandler(
                    entry.start as usize,
                ));
            }
            this.is_target[target] = true;
        }
        Ok(this)
    }

    fn is_start(&self, unit: usize) -> bool {
        self.roles.get(unit) == Some(&UnitRole::Start)
    }

    /// An exhausted `FOR_ITER` skips an `END_FOR` at its target.
    fn for_iter_exit(&self, target: usize) -> usize {
        let skipped = matches!(
            self.code.instructions[target].op.as_opcode(),
            Opcode::EndFor
        );
        target + usize::from(skipped)
    }

    fn check_instruction(&self, instr: &Decoded) -> Result<()> {
        let &Decoded {
            op,
            oparg,
            pc,
            next_pc,
        } = instr;
        if op.deopt().is_some()
            || op.is_instrumented()
            || matches!(
                op,
                Opcode::Cache
                    | Opcode::Reserved
                    | Opcode::EnterExecutor
                    | Opcode::TraceRecord
                    | Opcode::InterpreterExit
            )
        {
            return Err(BytecodeValidationError::InvalidOpcode(pc));
        }

        let caches = self
            .code
            .instructions
            .get(pc + 1..next_pc)
            .ok_or(BytecodeValidationError::TruncatedCache(pc))?;
        // Some passes over the code look at every unit.
        if let Some(bad) = caches
            .iter()
            .position(|unit| !matches!(unit.op.as_opcode(), Opcode::Cache))
        {
            return Err(BytecodeValidationError::InvalidCache(pc + 1 + bad));
        }

        if oparg > MAX_SAFE_OPARG
            || (requires_nonzero_oparg(op) && oparg == 0)
            || (matches!(op, Opcode::LoadSmallInt) && oparg > MAX_SMALL_INT)
            || !op.as_instruction().accepts_oparg(OpArg::new(oparg))
        {
            return Err(BytecodeValidationError::OpargOutOfRange(pc));
        }
        if op.has_const() && oparg as usize >= self.code.constants {
            return Err(BytecodeValidationError::InvalidConstIndex(pc));
        }
        if name_operand(op, oparg).is_some_and(|name| name >= self.code.names) {
            return Err(BytecodeValidationError::InvalidNameIndex(pc));
        }
        let nlocalsplus = self.code.localspluskinds.len();
        match local_operands(op, oparg) {
            Some((first, second)) => {
                if first.max(second) >= nlocalsplus {
                    return Err(BytecodeValidationError::InvalidLocalIndex(pc));
                }
            }
            // The effect on locals must be known.
            None if op.has_local() || op.has_free() => {
                return Err(BytecodeValidationError::InvalidOpcode(pc));
            }
            None => {}
        }
        if matches!(op, Opcode::CopyFreeVars) && oparg as usize > self.code.freevars {
            return Err(BytecodeValidationError::InvalidFreeVarCount(pc));
        }
        if matches!(op, Opcode::YieldValue)
            && !self.code.flags.intersects(
                CodeFlags::GENERATOR | CodeFlags::COROUTINE | CodeFlags::ASYNC_GENERATOR,
            )
        {
            return Err(BytecodeValidationError::YieldOutsideGenerator(pc));
        }
        Ok(())
    }

    fn charge(&mut self, work: usize) -> Result<()> {
        self.work_left = self
            .work_left
            .checked_sub(work)
            .ok_or(BytecodeValidationError::TooComplex)?;
        Ok(())
    }

    /// Interpret everything reachable until no state changes.
    fn run(&mut self) -> Result<()> {
        self.is_target[0] = true;
        let entry = State::entry(self.code.total_args());
        self.flow_to(0, &entry.slots, 0, entry.bound, None)?;
        while let Some(Reverse(start)) = self.worklist.pop() {
            let Some(target) = &mut self.targets[start] else {
                continue;
            };
            target.queued = false;
            let depth = target.slots.len();
            let mut state = State::new(target.slots.clone(), target.slack, target.bound);
            self.charge(depth)?;
            let mut pc = start;
            while let Some(next_pc) = self.interpret(pc, &mut state)? {
                if self.is_target[next_pc] {
                    self.flow_to(next_pc, &state.slots, state.slack, state.bound, None)?;
                    break;
                }
                pc = next_pc;
            }
        }
        Ok(())
    }

    /// Join a state into the one recorded for `target`.
    ///
    /// `slack` that keeps growing is set to `widen_to`, or to the whole depth.
    fn flow_to(
        &mut self,
        target: usize,
        slots: &[Slot],
        slack: u32,
        bound: u16,
        widen_to: Option<u32>,
    ) -> Result<()> {
        self.charge(slots.len())?;
        let bound = bound & self.pushed_unchecked;
        let changed = match &mut self.targets[target] {
            Some(known) => {
                if known.slots.len() != slots.len() {
                    return Err(BytecodeValidationError::InconsistentStackDepth(target));
                }
                let mut changed = false;
                for (known, slot) in known.slots.iter_mut().zip(slots) {
                    let joined = known.join(*slot);
                    changed |= joined != *known;
                    *known = joined;
                }
                changed |= known.bound & !bound != 0;
                known.bound &= bound;
                if slack > known.slack {
                    changed = true;
                    known.slack_changes = known.slack_changes.saturating_add(1);
                    known.slack = if known.slack_changes >= SLACK_WIDEN_AFTER {
                        slack.max(widen_to.unwrap_or(slots.len() as u32))
                    } else {
                        slack
                    };
                }
                changed && !mem::replace(&mut known.queued, true)
            }
            unseen => {
                *unseen = Some(Box::new(Target {
                    slots: slots.to_vec(),
                    slack,
                    bound,
                    slack_changes: 0,
                    queued: true,
                }));
                true
            }
        };
        if changed {
            self.worklist.push(Reverse(target));
        }
        Ok(())
    }

    /// Record the state in which the handler of `unit` starts when an exception
    /// is raised with at least `live` of the entries in `state` left.
    fn raise_at(&mut self, unit: usize, instr: &Decoded, state: &State, live: usize) -> Result<()> {
        let Some(entry) = self.handler_at[unit] else {
            return Ok(());
        };
        let target = entry.target as usize;
        let depth = usize::from(entry.depth);
        if depth + usize::from(entry.push_lasti) + 1 > self.code.stacksize as usize {
            return Err(BytecodeValidationError::StackOverflow(target));
        }

        let mut slots = mem::take(&mut self.scratch);
        slots.clear();
        // Unwinding pops down to the recorded depth. If the stack is lower than
        // that already, nothing is popped and positions are not known.
        let known = state.slack == 0 && depth <= live;
        if known {
            slots.extend_from_slice(&state.slots[..depth]);
            // `throw()` replaces the yielded value by `None`.
            if matches!(instr.op, Opcode::YieldValue)
                && depth == state.slots.len()
                && let Some(top) = slots.last_mut()
            {
                *top = top.join(Slot::VALUE);
            }
        } else {
            self.charge(state.slots.len())?;
            let mut any = state.join_all();
            // The first local is on the stack when loading the second one fails.
            if let Some((first, _)) = local_operands(instr.op, instr.oparg)
                && matches!(instr.op, Opcode::LoadFastBorrowLoadFastBorrow)
            {
                any = any.join(Slot::borrowing(Borrow::Local(first as u32)));
            }
            slots.resize(depth, any);
        }
        // Anything may have run by the time the handler starts.
        if let Some(top) = slots.last_mut()
            && top.kind == Kind::Function
        {
            top.kind = Kind::Unknown;
        }
        // The index of the raising instruction, then the exception.
        slots.resize(depth + usize::from(entry.push_lasti) + 1, Slot::VALUE);

        let slack = depth.saturating_sub(live) as u32;
        let result = self.flow_to(target, &slots, slack, state.bound, Some(depth as u32));
        self.scratch = slots;
        result
    }

    /// Apply the instruction at `start` to `state` and record the states it
    /// jumps or raises with. Returns where execution continues, if it does.
    fn interpret(&mut self, start: usize, state: &mut State) -> Result<Option<usize>> {
        let instr = Decoded::read(self.code.instructions, start)?;
        let Decoded {
            op,
            oparg,
            pc,
            next_pc,
        } = instr;

        let effect = op.stack_effect_info(oparg);
        if state.min_depth() < effect.popped() as usize {
            return Err(BytecodeValidationError::StackUnderflow(pc));
        }
        let new_depth = state.slots.len() - effect.popped() as usize + effect.pushed() as usize;
        if new_depth > self.code.stacksize as usize {
            return Err(BytecodeValidationError::StackOverflow(pc));
        }
        self.charge(1 + effect.pushed() as usize + state.release_cost())?;

        // An exception coming back from an inlined call is looked up at the last
        // cache unit. The eval breaker can raise at an `EXTENDED_ARG` prefix,
        // before the instruction has popped anything.
        let live = state.min_depth() - popped_before_raise(op, effect) as usize;
        let mut checked = None;
        for unit in (pc..next_pc).chain(start..pc) {
            let entry = self.handler_at[unit];
            if entry.is_none() || checked == entry {
                continue;
            }
            checked = entry;
            let live = if unit < pc { state.min_depth() } else { live };
            self.raise_at(unit, &instr, state, live)?;
        }

        self.apply(&instr, state)?;
        debug_assert_eq!(state.slots.len(), new_depth, "{op:?} {oparg}");

        // `END_ASYNC_FOR` only names its `SEND`.
        if op.has_jump() && !matches!(op, Opcode::EndAsyncFor) {
            let target = instr
                .jump_target()
                .ok_or(BytecodeValidationError::InvalidJumpTarget(pc))?;
            if matches!(op, Opcode::ForIter) {
                // The value is pushed only if the loop goes on.
                let exit = self.for_iter_exit(target);
                let depth = state.slots.len() - 1;
                self.flow_to(exit, &state.slots[..depth], state.slack, state.bound, None)?;
            } else {
                self.flow_to(target, &state.slots, state.slack, state.bound, None)?;
            }
        }
        if matches!(op, Opcode::YieldValue) {
            self.finish_delegation(&instr, state)?;
        }

        if op.is_no_fallthrough() {
            return Ok(None);
        }
        if next_pc >= self.code.instructions.len() {
            return Err(BytecodeValidationError::FallthroughPastEnd(pc));
        }
        Ok(Some(next_pc))
    }

    /// A frame suspended at the `YIELD_VALUE` of a `SEND` loop may have its
    /// delegate resumed without running the frame. When the delegate returns,
    /// the frame continues at the exit of the `SEND`; when it raises, the
    /// exception is looked up at the `SEND`.
    ///
    /// `state` is the one after the yield.
    fn finish_delegation(&mut self, instr: &Decoded, state: &State) -> Result<()> {
        let instructions = self.code.instructions;
        let send_size = 1 + Opcode::Send.cache_entries();
        let delegates = u8::from(instructions[instr.pc].arg) >= 1
            && matches!(
                instructions
                    .get(instr.next_pc)
                    .map(|unit| unit.op.as_opcode()),
                Some(Opcode::Resume)
            );
        let Some(send) = instr
            .pc
            .checked_sub(send_size)
            .filter(|&send| delegates && self.is_start(send))
        else {
            return Ok(());
        };
        let send = Decoded::read(instructions, send)?;
        if !matches!(send.op, Opcode::Send) {
            return Ok(());
        }
        let exit = send
            .jump_target()
            .ok_or(BytecodeValidationError::InvalidJumpTarget(send.pc))?;
        self.flow_to(exit, &state.slots, state.slack, state.bound, None)?;
        // The value `state` has on top is not there when the delegate raises.
        self.raise_at(instr.pc - 1, &send, state, state.min_depth() - 1)
    }

    /// Effect of an instruction on the stack and the locals.
    fn apply(&self, instr: &Decoded, state: &mut State) -> Result<()> {
        let &Decoded { op, oparg, pc, .. } = instr;
        let n = oparg as usize;
        if !matches!(op, Opcode::SetFunctionAttribute) {
            state.share_top_function();
        }
        match op {
            Opcode::PushNull => state.push(Slot::NULL),
            Opcode::PopTop => {
                state.pop_any(pc)?;
            }
            Opcode::PopIter => {
                state.pop_any(pc)?;
                state.pop(pc)?;
            }
            Opcode::EndFor => {
                // The instrumented form reads the iterator.
                state.peek(2, pc)?;
                state.pop(pc)?;
            }
            Opcode::EndSend => {
                state.pop(pc)?;
                state.pop_any(pc)?;
                state.pop(pc)?;
                state.push(Slot::VALUE);
            }
            Opcode::GetIter => {
                state.pop(pc)?;
                state.push(Slot::VALUE);
                state.push(Slot::NULL);
            }
            Opcode::ForIter => {
                state.peek(1, pc)?;
                state.push(Slot::VALUE);
            }
            Opcode::Send => {
                state.pop(pc)?;
                state.peek(1, pc)?;
                state.push(Slot::VALUE);
            }
            Opcode::CleanupThrow => {
                state.pop(pc)?;
                state.pop(pc)?;
                let index_or_null = state.pop_any(pc)?;
                state.pop(pc)?;
                state.push(Slot::VALUE);
                state.push(index_or_null);
                state.push(Slot::VALUE);
            }
            Opcode::GetAnext
            | Opcode::GetLen
            | Opcode::ImportFrom
            | Opcode::MatchMapping
            | Opcode::MatchSequence => {
                state.peek(0, pc)?;
                state.push(Slot::VALUE);
            }
            Opcode::MatchKeys => {
                state.peek(0, pc)?;
                state.peek(1, pc)?;
                state.push(Slot::VALUE);
            }
            Opcode::WithExceptStart => {
                state.peek(4, pc)?;
                state.push(Slot::VALUE);
            }
            Opcode::CheckExcMatch => {
                state.pop(pc)?;
                state.peek(0, pc)?;
                state.push(Slot::VALUE);
            }
            Opcode::Reraise => {
                state.pop(pc)?;
            }
            // The operand may stay where it is.
            Opcode::FormatSimple | Opcode::ToBool => {
                let value = state.pop(pc)?;
                state.push(Slot::borrowing(value.borrow));
            }
            Opcode::Copy => {
                let copied = state.peek_any(n - 1, pc)?;
                state.push(Slot {
                    borrow: Borrow::None,
                    ..copied
                });
            }
            Opcode::Swap => state.swap_top(n - 1, pc)?,

            Opcode::LoadGlobal => {
                state.push(Slot::VALUE);
                if LoadGlobal::from_u32(oparg).push_null() {
                    state.push(Slot::NULL);
                }
            }
            Opcode::LoadAttr => {
                let owner = state.pop(pc)?;
                state.push(Slot::VALUE);
                if LoadAttr::from_u32(oparg).is_method() {
                    state.push(Slot {
                        borrow: owner.borrow,
                        ..Slot::MAYBE_NULL
                    });
                }
            }
            Opcode::LoadSuperAttr => {
                state.pop_values(3, pc)?;
                state.push(Slot::VALUE);
                if LoadSuperAttr::from_u32(oparg).is_load_method() {
                    state.push(Slot::MAYBE_NULL);
                }
            }
            Opcode::LoadSpecial => {
                state.pop(pc)?;
                state.push(Slot::VALUE);
                state.push(Slot::MAYBE_NULL);
            }
            Opcode::Call => {
                state.pop_values(n, pc)?;
                state.pop_any(pc)?;
                state.pop(pc)?;
                state.push(Slot::VALUE);
            }
            Opcode::CallKw => {
                state.pop_values(n + 1, pc)?;
                state.pop_any(pc)?;
                state.pop(pc)?;
                state.push(Slot::VALUE);
            }
            Opcode::CallFunctionEx => {
                state.pop_any(pc)?;
                state.pop(pc)?;
                state.pop_any(pc)?;
                state.pop(pc)?;
                state.push(Slot::VALUE);
            }

            Opcode::BuildList => {
                state.pop_values(n, pc)?;
                state.push(Slot::of_kind(Kind::List));
            }
            Opcode::BuildSet => {
                state.pop_values(n, pc)?;
                state.push(Slot::of_kind(Kind::Set));
            }
            Opcode::BuildMap => {
                state.pop_values(2 * n, pc)?;
                state.push(Slot::of_kind(Kind::Dict));
            }
            Opcode::UnpackEx => {
                state.pop(pc)?;
                let UnpackExArgs { before, after } = UnpackExArgs::from(oparg);
                state.push_values(after as usize);
                state.push(Slot::of_kind(Kind::List));
                state.push_values(usize::from(before));
            }
            Opcode::ListAppend | Opcode::ListExtend => {
                state.pop(pc)?;
                state.peek_kind(n - 1, Kind::List, pc)?;
            }
            Opcode::SetUpdate => {
                state.pop(pc)?;
                state.peek_kind(n - 1, Kind::Set, pc)?;
            }
            Opcode::SetAdd | Opcode::DictUpdate => {
                state.pop(pc)?;
                state.peek(n - 1, pc)?;
            }
            Opcode::DictMerge => {
                state.pop(pc)?;
                state.peek_kind(n - 1, Kind::Dict, pc)?;
                // Error messages name the callable.
                state.peek(n + 2, pc)?;
            }
            Opcode::MapAdd => {
                state.pop_values(2, pc)?;
                state.peek_kind(n - 1, Kind::Dict, pc)?;
            }
            Opcode::MakeFunction => {
                state.pop(pc)?;
                state.push(Slot::of_kind(Kind::Function));
            }
            Opcode::SetFunctionAttribute => {
                state.peek_kind(0, Kind::Function, pc)?;
                state.pop_values(2, pc)?;
                state.push(Slot::of_kind(Kind::Function));
            }

            Opcode::YieldValue => {
                state.pop(pc)?;
                state.promote();
                state.push(Slot::VALUE);
            }
            // The frame outlives this run, with whatever is on its stack.
            Opcode::ReturnGenerator => {
                state.release_locals(0..self.code.localspluskinds.len(), pc)?;
                state.push(Slot::VALUE);
            }
            Opcode::CopyFreeVars => {
                let nlocalsplus = self.code.localspluskinds.len();
                state.release_locals(nlocalsplus - n..nlocalsplus, pc)?;
                for local in nlocalsplus - n..nlocalsplus {
                    state.set_bound(local, true);
                }
            }

            _ => {
                if let Some((first, second)) = local_operands(op, oparg) {
                    return Self::apply_to_locals(op, first, second, state, pc);
                }
                let effect = op.stack_effect_info(oparg);
                state.pop_values(effect.popped() as usize, pc)?;
                state.push_values(effect.pushed() as usize);
            }
        }
        Ok(())
    }

    fn apply_to_locals(
        op: Opcode,
        first: usize,
        second: usize,
        state: &mut State,
        pc: usize,
    ) -> Result<()> {
        match op {
            Opcode::LoadFast | Opcode::LoadFastCheck => {
                state.push(Slot::VALUE);
                state.set_bound(first, true);
            }
            Opcode::LoadFastLoadFast => {
                state.push_values(2);
                state.set_bound(first, true);
                state.set_bound(second, true);
            }
            Opcode::LoadFastBorrow => {
                state.push(Slot::borrowing(Borrow::Local(first as u32)));
                state.set_bound(first, true);
            }
            Opcode::LoadFastBorrowLoadFastBorrow => {
                for local in [first, second] {
                    state.push(Slot::borrowing(Borrow::Local(local as u32)));
                    state.set_bound(local, true);
                }
            }
            Opcode::LoadFastAndClear => {
                state.release_locals(first..first + 1, pc)?;
                state.set_bound(first, false);
                state.push(Slot::MAYBE_NULL);
            }
            Opcode::StoreFast => {
                let value = state.pop_any(pc)?;
                state.store_local(first, value, pc)?;
            }
            Opcode::StoreFastLoadFast => {
                let value = state.pop_any(pc)?;
                state.store_local(first, value, pc)?;
                state.push(if state.is_bound(second) {
                    Slot::VALUE
                } else {
                    Slot::MAYBE_NULL
                });
            }
            Opcode::StoreFastStoreFast => {
                for local in [first, second] {
                    let value = state.pop_any(pc)?;
                    state.store_local(local, value, pc)?;
                }
            }
            Opcode::DeleteFast => {
                state.release_locals(first..first + 1, pc)?;
                state.set_bound(first, false);
            }
            Opcode::MakeCell => {
                state.release_locals(first..first + 1, pc)?;
                state.set_bound(first, true);
            }
            // These use the cell in the local and leave the local alone.
            Opcode::DeleteDeref => {}
            Opcode::LoadDeref => state.push(Slot::VALUE),
            Opcode::LoadFromDictOrDeref => {
                state.pop(pc)?;
                state.push(Slot::VALUE);
            }
            Opcode::StoreDeref => {
                state.pop(pc)?;
            }
            _ => return Err(BytecodeValidationError::InvalidOpcode(pc)),
        }
        Ok(())
    }
}

/// Check that running `code` cannot break an assumption of the interpreter.
fn verify_view(code: CodeView<'_>) -> Result<()> {
    if code.instructions.is_empty() {
        return Err(BytecodeValidationError::EmptyBytecode);
    }
    code.check_frame_layout()?;
    let handlers = decode_exception_table_strict(code.exceptiontable)
        .ok_or(BytecodeValidationError::InvalidExceptionTable)?;
    Verifier::new(code, &handlers)?.run()
}

/// Check that there is one name for each slot. Cells that are locals too share
/// the slot of the local.
fn check_name_count<C: Constant>(code: &UnverifiedCodeObject<C>) -> Result<()> {
    let cells = if code.cellvars.is_empty() {
        0
    } else {
        let locals = code
            .varnames
            .iter()
            .map(C::name_key)
            .collect::<BTreeSet<_>>();
        code.cellvars
            .iter()
            .filter(|name| !locals.contains(&C::name_key(name)))
            .count()
    };
    if code.varnames.len() + cells + code.freevars.len() != code.localspluskinds.len() {
        return Err(BytecodeValidationError::InvalidLocalKinds);
    }
    Ok(())
}

/// Check that running `code` cannot break an assumption of the interpreter.
pub(super) fn verify<C: Constant>(code: &UnverifiedCodeObject<C>) -> Result<()> {
    if code.locations.len() != code.instructions.len() {
        return Err(BytecodeValidationError::InvalidLocations);
    }
    check_name_count(code)?;
    verify_view(code_view!(code, &code.instructions))
}

/// What a stack must look like for execution to continue at some instruction.
#[derive(Clone, Debug)]
pub struct ExpectedStack {
    pub min_depth: usize,
    /// Entries from the bottom of the deepest stack that is allowed. A stack
    /// that is lower has only the last of them.
    pub slots: Vec<ExpectedSlot>,
}

/// What a stack entry must be. All fields that are set must hold.
#[derive(Clone, Copy, Debug)]
pub struct ExpectedSlot {
    pub non_null: bool,
    pub list: bool,
    pub set: bool,
    pub dict: bool,
    /// The entry must be a function that has no other owner.
    pub unshared_function: bool,
}

impl<C: Constant> CodeObject<C> {
    /// The stack that execution can continue with at `target`, or `None` if
    /// verification did not cover continuing there.
    ///
    /// `instructions` is the bytecode without specialization and
    /// instrumentation. All locals must be bound, and no stack entry may be
    /// borrowed.
    #[must_use]
    pub fn expected_stack(
        &self,
        instructions: &[CodeUnit],
        target: usize,
    ) -> Option<ExpectedStack> {
        let code = code_view!(self, instructions);
        if instructions.is_empty() {
            return None;
        }
        let handlers = decode_exception_table_strict(code.exceptiontable)?;
        let mut verifier = Verifier::new(code, &handlers).ok()?;
        if !verifier.is_start(target) {
            return None;
        }
        verifier.is_target[target] = true;
        verifier.run().ok()?;
        let state = verifier.targets[target].take()?;
        Some(ExpectedStack {
            min_depth: state.slots.len() - state.slack as usize,
            slots: state
                .slots
                .iter()
                .map(|slot| ExpectedSlot {
                    non_null: slot.null == Nullness::NonNull,
                    list: slot.kind == Kind::List,
                    set: slot.kind == Kind::Set,
                    dict: slot.kind == Kind::Dict,
                    unshared_function: slot.kind == Kind::Function,
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests;
