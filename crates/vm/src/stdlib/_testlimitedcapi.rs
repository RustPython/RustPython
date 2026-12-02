pub(crate) use _testlimitedcapi::module_def;

#[pymodule]
mod _testlimitedcapi {
    use crate::{PyObjectRef, PyResult, VirtualMachine};

    #[pyfunction]
    fn sequence_setitem(
        seq: PyObjectRef,
        i: isize,
        value: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        seq.try_sequence(vm)?.set_item(i, value, vm)
    }

    #[pyfunction]
    fn sequence_getitem(seq: PyObjectRef, i: isize, vm: &VirtualMachine) -> PyResult {
        seq.try_sequence(vm)?.get_item(i, vm)
    }

    #[pyfunction]
    fn sequence_delitem(seq: PyObjectRef, i: isize, vm: &VirtualMachine) -> PyResult<()> {
        seq.try_sequence(vm)?.del_item(i, vm)
    }

    #[pyfunction]
    fn _py_getbuiltwithassert() -> bool {
        false
    }
}
