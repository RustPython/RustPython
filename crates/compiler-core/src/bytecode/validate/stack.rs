//! Abstract value stack used by the bytecode verifier.

use super::BytecodeValidationError;
use alloc::vec::Vec;

/// Whether a stack slot may hold NULL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Nullness {
    NonNull,
    Null,
    MaybeNull,
}

impl Nullness {
    fn join(self, other: Self) -> Self {
        if self == other { self } else { Self::MaybeNull }
    }
}

/// What the interpreter may assume about the type of a stack slot's object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Unknown,
    List,
    Set,
    Dict,
    /// A function that nothing but this stack slot refers to.
    Function,
}

impl Kind {
    fn join(self, other: Self) -> Self {
        if self == other { self } else { Self::Unknown }
    }
}

/// The local variable whose reference keeps a stack slot's object alive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Borrow {
    None,
    Local(u32),
    AnyLocal,
}

impl Borrow {
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (borrow, Self::None) | (Self::None, borrow) => borrow,
            (Self::Local(a), Self::Local(b)) if a == b => self,
            _ => Self::AnyLocal,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Slot {
    pub(super) null: Nullness,
    pub(super) kind: Kind,
    pub(super) borrow: Borrow,
}

impl Slot {
    pub(super) const VALUE: Self = Self::of_kind(Kind::Unknown);
    pub(super) const NULL: Self = Self {
        null: Nullness::Null,
        ..Self::VALUE
    };
    pub(super) const MAYBE_NULL: Self = Self {
        null: Nullness::MaybeNull,
        ..Self::VALUE
    };

    pub(super) const fn of_kind(kind: Kind) -> Self {
        Self {
            null: Nullness::NonNull,
            kind,
            borrow: Borrow::None,
        }
    }

    pub(super) const fn borrowing(borrow: Borrow) -> Self {
        Self {
            borrow,
            ..Self::VALUE
        }
    }

    pub(super) fn join(self, other: Self) -> Self {
        Self {
            null: self.null.join(other.null),
            kind: self.kind.join(other.kind),
            borrow: self.borrow.join(other.borrow),
        }
    }
}

/// How many of the first locals have their "surely bound" state tracked.
///
/// `STORE_FAST_LOAD_FAST` is the only instruction that pushes a local without
/// checking it, and it names that local with four bits.
const TRACKED_LOCALS: usize = 16;

/// Bit of `local` in [`State::bound`], or 0 if its state is not tracked.
pub(super) fn bound_bit(local: usize) -> u16 {
    if local < TRACKED_LOCALS {
        1 << local
    } else {
        0
    }
}

/// Interpreter state at one point of the bytecode.
///
/// `slots` has the recorded depth. When the real depth may be lower, `slack`
/// says by how much, and slots are matched from the top of the stack.
#[derive(Clone, Debug)]
pub(super) struct State {
    pub(super) slots: Vec<Slot>,
    pub(super) slack: u32,
    /// Bit `i` is set when local `i` is not NULL.
    pub(super) bound: u16,
    /// Number of slots with a borrow.
    borrowed: usize,
}

impl State {
    pub(super) fn new(slots: Vec<Slot>, slack: u32, bound: u16) -> Self {
        let borrowed = slots
            .iter()
            .filter(|slot| slot.borrow != Borrow::None)
            .count();
        Self {
            slots,
            slack,
            bound,
            borrowed,
        }
    }

    /// The state in which a frame starts when its first `args` locals are
    /// arguments.
    pub(super) fn entry(args: u64) -> Self {
        let bound = (0..TRACKED_LOCALS)
            .filter(|&local| (local as u64) < args)
            .fold(0, |bound, local| bound | bound_bit(local));
        Self::new(Vec::new(), 0, bound)
    }

    pub(super) fn min_depth(&self) -> usize {
        self.slots.len() - self.slack as usize
    }

    pub(super) fn push(&mut self, slot: Slot) {
        self.borrowed += usize::from(slot.borrow != Borrow::None);
        self.slots.push(slot);
    }

    pub(super) fn push_values(&mut self, count: usize) {
        self.slots.resize(self.slots.len() + count, Slot::VALUE);
    }

    /// Pop a slot that may hold NULL.
    pub(super) fn pop_any(&mut self, pc: usize) -> Result<Slot, BytecodeValidationError> {
        if self.min_depth() == 0 {
            return Err(BytecodeValidationError::StackUnderflow(pc));
        }
        let slot = self
            .slots
            .pop()
            .ok_or(BytecodeValidationError::StackUnderflow(pc))?;
        self.borrowed -= usize::from(slot.borrow != Borrow::None);
        Ok(slot)
    }

    /// Pop a slot that must not hold NULL.
    pub(super) fn pop(&mut self, pc: usize) -> Result<Slot, BytecodeValidationError> {
        let slot = self.pop_any(pc)?;
        if slot.null != Nullness::NonNull {
            return Err(BytecodeValidationError::NullOperand(pc));
        }
        Ok(slot)
    }

    pub(super) fn pop_values(
        &mut self,
        count: usize,
        pc: usize,
    ) -> Result<(), BytecodeValidationError> {
        for _ in 0..count {
            self.pop(pc)?;
        }
        Ok(())
    }

    /// Position of the slot `depth` entries below the top.
    fn position(&self, depth: usize, pc: usize) -> Result<usize, BytecodeValidationError> {
        if depth >= self.min_depth() {
            return Err(BytecodeValidationError::StackUnderflow(pc));
        }
        Ok(self.slots.len() - 1 - depth)
    }

    pub(super) fn peek_any(
        &self,
        depth: usize,
        pc: usize,
    ) -> Result<Slot, BytecodeValidationError> {
        Ok(self.slots[self.position(depth, pc)?])
    }

    /// Require that the slot `depth` entries below the top is not NULL.
    pub(super) fn peek(&self, depth: usize, pc: usize) -> Result<Slot, BytecodeValidationError> {
        let slot = self.peek_any(depth, pc)?;
        if slot.null != Nullness::NonNull {
            return Err(BytecodeValidationError::NullOperand(pc));
        }
        Ok(slot)
    }

    pub(super) fn peek_kind(
        &self,
        depth: usize,
        kind: Kind,
        pc: usize,
    ) -> Result<(), BytecodeValidationError> {
        if self.peek(depth, pc)?.kind != kind {
            return Err(BytecodeValidationError::WrongOperandKind(pc));
        }
        Ok(())
    }

    pub(super) fn swap_top(
        &mut self,
        depth: usize,
        pc: usize,
    ) -> Result<(), BytecodeValidationError> {
        let other = self.position(depth, pc)?;
        let top = self.position(0, pc)?;
        self.slots.swap(other, top);
        Ok(())
    }

    /// A function can be changed in place only by the instruction right after
    /// the one that pushed it. Later on it may have other owners.
    pub(super) fn share_top_function(&mut self) {
        if let Some(top) = self.slots.last_mut()
            && top.kind == Kind::Function
        {
            top.kind = Kind::Unknown;
        }
    }

    /// Give every slot its own reference.
    pub(super) fn promote(&mut self) {
        if self.borrowed != 0 {
            for slot in &mut self.slots {
                slot.borrow = Borrow::None;
            }
            self.borrowed = 0;
        }
    }

    /// Check that no slot depends on a local in `locals`, all of which are
    /// about to drop or move what they hold.
    pub(super) fn release_locals(
        &self,
        locals: core::ops::Range<usize>,
        pc: usize,
    ) -> Result<(), BytecodeValidationError> {
        if self.borrowed == 0 || locals.is_empty() {
            return Ok(());
        }
        let depends = self.slots.iter().any(|slot| match slot.borrow {
            Borrow::None => false,
            Borrow::Local(local) => locals.contains(&(local as usize)),
            Borrow::AnyLocal => true,
        });
        if depends {
            return Err(BytecodeValidationError::BorrowedLocalReleased(pc));
        }
        Ok(())
    }

    /// Number of slots a call to [`Self::release_locals`] looks at.
    pub(super) fn release_cost(&self) -> usize {
        if self.borrowed == 0 {
            0
        } else {
            self.slots.len()
        }
    }

    pub(super) fn is_bound(&self, local: usize) -> bool {
        self.bound & bound_bit(local) != 0
    }

    pub(super) fn set_bound(&mut self, local: usize, bound: bool) {
        if bound {
            self.bound |= bound_bit(local);
        } else {
            self.bound &= !bound_bit(local);
        }
    }

    /// Store a popped slot into `local`.
    pub(super) fn store_local(
        &mut self,
        local: usize,
        value: Slot,
        pc: usize,
    ) -> Result<(), BytecodeValidationError> {
        self.release_locals(local..local + 1, pc)?;
        self.set_bound(local, value.null == Nullness::NonNull);
        Ok(())
    }

    /// Join of everything that may be on the stack while an instruction runs.
    pub(super) fn join_all(&self) -> Slot {
        self.slots
            .iter()
            .fold(Slot::VALUE, |joined, slot| joined.join(*slot))
    }
}
