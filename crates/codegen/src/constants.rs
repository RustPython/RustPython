use malachite_bigint::BigInt;
use rustpython_compiler_core::bytecode::ConstantData;

/// Python numeric value equality, not the compiler's typed constant-key equality.
pub(crate) fn numeric_eq(left: &ConstantData, right: &ConstantData) -> Option<bool> {
    use ConstantData::{Boolean, Complex, Float, Integer};

    match (left, right) {
        (Integer { value: left }, Integer { value: right }) => Some(left == right),
        (Boolean { value: left }, Boolean { value: right }) => Some(left == right),
        (Boolean { value }, Integer { value: int })
        | (Integer { value: int }, Boolean { value }) => {
            Some(BigInt::from(u8::from(*value)) == *int)
        }
        (Float { value: left }, Float { value: right }) => Some(left == right),
        (Integer { value: int }, Float { value: float })
        | (Float { value: float }, Integer { value: int }) => {
            Some(float_integer_equal(*float, int))
        }
        (Boolean { value }, Float { value: float })
        | (Float { value: float }, Boolean { value }) => {
            Some(float_integer_equal(*float, &BigInt::from(u8::from(*value))))
        }
        (Complex { value: left }, Complex { value: right }) => {
            Some(left.re == right.re && left.im == right.im)
        }
        (Complex { value: complex }, other) | (other, Complex { value: complex }) => {
            Some(complex.im == 0.0 && float_real_constant_equal(complex.re, other).unwrap_or(false))
        }
        _ => Option::None,
    }
}

fn float_real_constant_equal(float: f64, other: &ConstantData) -> Option<bool> {
    match other {
        ConstantData::Integer { value } => Some(float_integer_equal(float, value)),
        ConstantData::Boolean { value } => {
            Some(float_integer_equal(float, &BigInt::from(u8::from(*value))))
        }
        ConstantData::Float { value } => Some(float == *value),
        _ => None,
    }
}

fn float_integer_equal(float: f64, int: &BigInt) -> bool {
    float_to_integer(float).is_some_and(|float_int| &float_int == int)
}

fn float_to_integer(value: f64) -> Option<BigInt> {
    if !value.is_finite() {
        return None;
    }
    if value == 0.0 {
        return Some(BigInt::from(0));
    }

    let bits = value.to_bits();
    let negative = (bits >> 63) != 0;
    let exponent_bits = i32::try_from((bits >> 52) & 0x7ff).ok()?;
    let fraction = bits & ((1_u64 << 52) - 1);
    let (mantissa, exponent) = if exponent_bits == 0 {
        (fraction, -1074)
    } else {
        ((1_u64 << 52) | fraction, exponent_bits - 1023 - 52)
    };

    let mut integer = if exponent >= 0 {
        BigInt::from(mantissa) << u32::try_from(exponent).ok()?
    } else {
        let shift = u32::try_from(-exponent).ok()?;
        if shift >= u64::BITS {
            return None;
        }
        let mask = (1_u64 << shift) - 1;
        if mantissa & mask != 0 {
            return None;
        }
        BigInt::from(mantissa >> shift)
    };

    if negative {
        integer = -integer;
    }
    Some(integer)
}
