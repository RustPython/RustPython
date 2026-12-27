//! Leaving compiled code in the middle of a function.
//!
//! When compiled code reaches a case it can't handle, it writes the values of
//! its locals and its value stack to a buffer, stores which bail point it
//! stopped at, and returns. The caller rebuilds the Python-level state from
//! that and continues in the interpreter.

use crate::{AbiValue, JitSig, JitType, UnTypedAbiValue, type_check};
use core::mem::offset_of;

/// How a call into compiled code ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Returned(Option<AbiValue>),
    Bailed(Bailout),
}

/// The state of a function that compiled code couldn't finish.
#[derive(Debug, Clone, PartialEq)]
pub struct Bailout {
    /// The index of the instruction to continue at.
    pub lasti: u32,
    /// The index and value of each local that is assigned.
    pub locals: Vec<(usize, AbiValue)>,
    /// The value stack, bottom first: what Python has loaded or computed at this
    /// point but not used yet.
    pub stack_values: Vec<StackValue>,
}

/// An entry of the value stack of a [`Bailout`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum StackValue {
    Value(AbiValue),
    None,
    /// The empty entry between a callable and its arguments.
    Null,
    /// The compiled function itself.
    Function,
    Tuple(Vec<Self>),
}

/// How a bailed-out callee ended, once the interpreter finished it.
#[derive(Debug, Clone, PartialEq)]
pub enum Resumed {
    /// It returned a value of the function's return type. The compiled caller
    /// continues with it.
    Value(Option<AbiValue>),
    /// It returned something else or raised. The compiled caller bails out next,
    /// right after its call. The callee's result is missing on its stack, so it
    /// has to be pushed, or the exception raised, before continuing.
    MustBail,
}

/// A place where compiled code can stop, and how to read the stack there.
pub(crate) struct BailPoint {
    pub(crate) lasti: u32,
    /// The kind of each stack entry, bottom first. The values themselves are in
    /// the buffer.
    pub(crate) stack_layout: Vec<StackEntry>,
}

/// What is known at compile time about an entry of the value stack.
pub(crate) enum StackEntry {
    /// A value of this type, in the next slot of the buffer.
    Slot(JitType),
    None,
    Null,
    Function,
    Tuple(Vec<Self>),
}

impl StackEntry {
    /// The number of buffer slots this entry's value takes.
    ///
    /// Used by `BailTable::new` to work out the size of the buffer.
    fn slot_count(&self) -> usize {
        match self {
            Self::Slot(_) => 1,
            Self::None | Self::Null | Self::Function => 0,
            Self::Tuple(entries) => entries.iter().map(Self::slot_count).sum(),
        }
    }

    /// Rebuilds the value of this entry, taking its slots from `slots`.
    ///
    /// Used by `BailTable::read` for each entry of the stack, bottom first.
    ///
    /// # Safety
    ///
    /// `slots` must yield a value of the entry's type for each of its slots.
    unsafe fn read(&self, slots: &mut impl Iterator<Item = UnTypedAbiValue>) -> StackValue {
        match self {
            // SAFETY: guaranteed by the caller.
            Self::Slot(ty) => StackValue::Value(unsafe { next_slot(slots).to_typed(ty) }),
            Self::None => StackValue::None,
            Self::Null => StackValue::Null,
            Self::Function => StackValue::Function,
            Self::Tuple(entries) => StackValue::Tuple(
                entries
                    .iter()
                    // SAFETY: guaranteed by the caller.
                    .map(|entry| unsafe { entry.read(slots) })
                    .collect(),
            ),
        }
    }
}

/// The next slot of the buffer, while a stored state is read back.
///
/// There always is one, unless `BailTable::slot_count` is wrong.
fn next_slot(slots: &mut impl Iterator<Item = UnTypedAbiValue>) -> UnTypedAbiValue {
    slots.next().expect("the bail buffer is too small")
}

/// All bail points of a compiled function.
///
/// The buffer holds two slots per local, whether it is assigned and its value,
/// followed by one slot per runtime value on the stack.
#[derive(Default)]
pub(crate) struct BailTable {
    locals: Vec<(usize, JitType)>,
    points: Vec<BailPoint>,
    /// The size of the buffer that has room for the state at any bail point.
    pub(crate) slot_count: usize,
}

impl BailTable {
    /// Works out how large the buffer has to be for `points`. `locals` holds the
    /// index and type of each local that compiled code stores there.
    ///
    /// Used at the end of the code generation, when all bail points are known.
    /// Compiled code refers to a bail point by its index in `points`.
    pub(crate) fn new(locals: Vec<(usize, JitType)>, points: Vec<BailPoint>) -> Self {
        let slot_count = points
            .iter()
            .map(|point| {
                let stack: usize = point.stack_layout.iter().map(StackEntry::slot_count).sum();
                // Each local takes two slots: whether it is assigned, and its value.
                // A resumed callee's result takes one slot, see `resume_callee`.
                (2 * locals.len() + stack).max(1)
            })
            .max()
            .unwrap_or(0);
        Self {
            locals,
            points,
            slot_count,
        }
    }

    /// Rebuilds the state at bail point `id` from the buffer.
    ///
    /// The slots are raw machine values. The types recorded at compile time say
    /// how to read them, and the bail point adds what isn't in the buffer: the
    /// instruction to continue at, and stack entries without a runtime value.
    /// Locals that aren't assigned are left out.
    ///
    /// Used by `BailContext::take_bailout` after compiled code bailed out. The
    /// result is what the interpreter needs to continue the function.
    ///
    /// # Safety
    ///
    /// `slots` must hold the state that compiled code stored at bail point
    /// `id` of this table.
    unsafe fn read(&self, id: usize, slots: &[UnTypedAbiValue]) -> Bailout {
        let point = &self.points[id];
        let mut slots = slots.iter().copied();
        let mut locals = Vec::with_capacity(self.locals.len());
        for (idx, ty) in &self.locals {
            let bound = next_slot(&mut slots);
            let value = next_slot(&mut slots);
            // SAFETY: the first slot of a local is a bool, the second one a
            // value of the local's type.
            if unsafe { bound.boolean } != 0 {
                locals.push((*idx, unsafe { value.to_typed(ty) }));
            }
        }
        let stack_values = point
            .stack_layout
            .iter()
            // SAFETY: the stack's slots follow, in the order of its entries.
            .map(|entry| unsafe { entry.read(&mut slots) })
            .collect();
        Bailout {
            lasti: point.lasti,
            locals,
            stack_values,
        }
    }
}

/// Passed through every call of the compiled function, from the outermost one
/// down. One buffer is enough at any depth: a state is always read before
/// anything else runs that could write the next one.
#[repr(C)]
pub(crate) struct BailContext<'a> {
    /// 0 while running normally, else the index of the bail point plus one.
    status: i64,
    slots: *mut UnTypedAbiValue,
    // Compiled code doesn't use the fields below.
    slot_count: usize,
    table: &'a BailTable,
    sig: &'a JitSig,
    resume: &'a mut dyn FnMut(Bailout) -> Resumed,
}

/// Where compiled code finds the fields it uses.
pub(crate) const STATUS_OFFSET: i32 = offset_of!(BailContext<'_>, status) as i32;
pub(crate) const SLOTS_OFFSET: i32 = offset_of!(BailContext<'_>, slots) as i32;

impl<'a> BailContext<'a> {
    /// The context for one call from Rust into compiled code. `slots` is the
    /// buffer, with at least `table.slot_count` slots.
    ///
    /// Used by `CompiledCode::invoke_raw`, which passes it to the entry wrapper.
    pub(crate) fn new(
        slots: &'a mut [UnTypedAbiValue],
        table: &'a BailTable,
        sig: &'a JitSig,
        resume: &'a mut dyn FnMut(Bailout) -> Resumed,
    ) -> Self {
        Self {
            status: 0,
            slots: slots.as_mut_ptr(),
            slot_count: slots.len(),
            table,
            sig,
            resume,
        }
    }

    /// If compiled code bailed out, returns the state it stored and resets the
    /// status, so that a second call returns `None`.
    ///
    /// Used when the outermost call has returned to Rust, and by `resume_callee`
    /// for a recursive call.
    ///
    /// # Safety
    ///
    /// Only code compiled together with `table` may have run with this context.
    pub(crate) unsafe fn take_bailout(&mut self) -> Option<Bailout> {
        let id = usize::try_from(core::mem::take(&mut self.status))
            .ok()?
            .checked_sub(1)?;
        // SAFETY: `slots` and `slot_count` come from a slice that is borrowed
        // for `'a`, and the caller guarantees what it contains.
        Some(unsafe {
            let slots = core::slice::from_raw_parts(self.slots, self.slot_count);
            self.table.read(id, slots)
        })
    }
}

/// Called by compiled code after a recursive call that bailed out, to finish
/// the callee. Returns whether the caller can continue, with the callee's
/// result, if it has one, in the first slot of the buffer.
///
/// # Safety
///
/// `bail_ctx` must be the context the compiled function was called with, and its
/// status must be set.
pub(crate) unsafe extern "C" fn resume_callee(bail_ctx: *mut BailContext<'_>) -> u8 {
    // SAFETY: guaranteed by the caller. Compiled code doesn't access the
    // context until this function returns.
    let bail_ctx = unsafe { &mut *bail_ctx };
    let bailout = unsafe { bail_ctx.take_bailout() }.expect("the callee didn't bail out");
    match (bail_ctx.resume)(bailout) {
        Resumed::Value(value) => {
            // The caller would misread a value of another type. `resume` must not
            // return one, see `CompiledCode::invoke`, so aborting here is fine.
            assert!(
                bail_ctx.sig.returns(value.as_ref()),
                "resumed with a value of the wrong type"
            );
            if let Some(value) = value {
                // SAFETY: a function with a bail point has at least one slot.
                unsafe { bail_ctx.slots.write(UnTypedAbiValue::from_typed(&value)) };
            }
            1
        }
        Resumed::MustBail => 0,
    }
}

impl JitSig {
    /// Whether `value` is what a function with this signature returns.
    ///
    /// Used when the interpreter has finished a callee, to check that its
    /// compiled caller can continue with the result.
    pub(crate) fn returns(&self, value: Option<&AbiValue>) -> bool {
        match (&self.ret, value) {
            (Some(JitType::None), None) => true,
            (Some(ty), Some(value)) => type_check(ty, value).is_ok(),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The buffer as compiled code would leave it, with one value per slot.
    /// Used in place of code that bails out.
    fn buffer(values: &[AbiValue]) -> Vec<UnTypedAbiValue> {
        values.iter().map(UnTypedAbiValue::from_typed).collect()
    }

    /// A function `f(int) -> ret`. Used where a test needs a signature.
    fn sig(ret: JitType) -> JitSig {
        JitSig {
            args: vec![JitType::Int],
            ret: Some(ret),
        }
    }

    #[test]
    fn slot_count() {
        let point = |stack_layout| BailPoint {
            lasti: 0,
            stack_layout,
        };

        assert_eq!(
            BailTable::new(vec![(0, JitType::Int)], vec![]).slot_count,
            0
        );
        // The result of a resumed callee needs a slot.
        assert_eq!(BailTable::new(vec![], vec![point(vec![])]).slot_count, 1);
        // The largest point counts.
        let small = point(vec![StackEntry::Null, StackEntry::Slot(JitType::Int)]);
        let large = point(vec![
            StackEntry::Slot(JitType::Int),
            StackEntry::Tuple(vec![StackEntry::None, StackEntry::Slot(JitType::Bool)]),
        ]);
        let table = BailTable::new(vec![(0, JitType::Int)], vec![large, small]);
        assert_eq!(table.slot_count, 4);
    }

    #[test]
    fn take_bailout() {
        let table = BailTable::new(
            vec![(0, JitType::Int), (2, JitType::Float), (3, JitType::Float)],
            vec![
                BailPoint {
                    lasti: 3,
                    stack_layout: vec![],
                },
                BailPoint {
                    lasti: 7,
                    stack_layout: vec![
                        StackEntry::Function,
                        StackEntry::Null,
                        StackEntry::Slot(JitType::Int),
                        StackEntry::Tuple(vec![StackEntry::Slot(JitType::Bool), StackEntry::None]),
                    ],
                },
            ],
        );
        // Local 2 isn't assigned.
        let mut slots = buffer(&[
            AbiValue::Bool(true),
            AbiValue::Int(5),
            AbiValue::Bool(false),
            AbiValue::Float(0.0),
            AbiValue::Bool(true),
            AbiValue::Float(1.5),
            AbiValue::Int(-1),
            AbiValue::Bool(true),
        ]);
        assert_eq!(table.slot_count, slots.len());

        let sig = sig(JitType::Int);
        let mut resume = |_| unreachable!();
        let mut bail_ctx = BailContext::new(&mut slots, &table, &sig, &mut resume);
        // SAFETY: `slots` holds a state for the second bail point of `table`.
        unsafe {
            assert_eq!(bail_ctx.take_bailout(), None);
            bail_ctx.status = 2;
            assert_eq!(
                bail_ctx.take_bailout(),
                Some(Bailout {
                    lasti: 7,
                    locals: vec![(0, AbiValue::Int(5)), (3, AbiValue::Float(1.5))],
                    stack_values: vec![
                        StackValue::Function,
                        StackValue::Null,
                        StackValue::Value(AbiValue::Int(-1)),
                        StackValue::Tuple(vec![
                            StackValue::Value(AbiValue::Bool(true)),
                            StackValue::None,
                        ]),
                    ],
                })
            );
            assert_eq!(bail_ctx.take_bailout(), None);
        }
    }

    #[test]
    fn resume_callee_outcomes() {
        let table = BailTable::new(
            vec![],
            vec![BailPoint {
                lasti: 4,
                stack_layout: vec![StackEntry::Slot(JitType::Int)],
            }],
        );
        // The return type, how the callee ended, whether the caller can
        // continue, and what is in the first slot then.
        for (ret, resumed, can_continue, slot) in [
            (JitType::Int, Resumed::Value(Some(AbiValue::Int(9))), 1, 9),
            (JitType::None, Resumed::Value(None), 1, 6),
            (JitType::Int, Resumed::MustBail, 0, 6),
        ] {
            let sig = sig(ret);
            let mut slots = buffer(&[AbiValue::Int(6)]);
            let mut resume = |bailout: Bailout| {
                assert_eq!(bailout.lasti, 4);
                assert_eq!(bailout.stack_values, [StackValue::Value(AbiValue::Int(6))]);
                resumed.clone()
            };
            let mut bail_ctx = BailContext::new(&mut slots, &table, &sig, &mut resume);
            bail_ctx.status = 1;
            // SAFETY: `slots` holds a state for the only bail point of `table`.
            assert_eq!(unsafe { resume_callee(&raw mut bail_ctx) }, can_continue);
            assert_eq!(bail_ctx.status, 0);
            // SAFETY: only ints were stored.
            assert_eq!(unsafe { slots[0].int }, slot);
        }
    }

    #[test]
    fn returns() {
        assert!(sig(JitType::Int).returns(Some(&AbiValue::Int(1))));
        assert!(!sig(JitType::Int).returns(Some(&AbiValue::Float(1.0))));
        assert!(!sig(JitType::Int).returns(None));
        assert!(sig(JitType::None).returns(None));
        assert!(!sig(JitType::None).returns(Some(&AbiValue::Int(1))));
    }
}
