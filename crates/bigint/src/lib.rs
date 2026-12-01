//! RustPython's shared arbitrary-precision integer types and backend adapters.
#![no_std]

#[cfg(all(feature = "malachite-bigint", feature = "num-bigint"))]
compile_error!("select either malachite-bigint or num-bigint, not both");
#[cfg(not(any(feature = "malachite-bigint", feature = "num-bigint")))]
compile_error!("select a BigInt backend: malachite-bigint or num-bigint");

#[cfg(feature = "malachite-bigint")]
pub use malachite_bigint::{BigInt, BigUint, Sign, ToBigInt};
#[cfg(all(feature = "num-bigint", not(feature = "malachite-bigint")))]
pub use num_bigint::{BigInt, BigUint, Sign, ToBigInt};

/// Convert an integer to a finite float, or return None when it overflows.
#[inline(always)]
#[must_use]
pub fn bigint_to_finite_float(int: &BigInt) -> Option<f64> {
    use num_traits::{One, ToPrimitive};

    // malachite-bigint's ToPrimitive returns None when the input exceeds
    // the largest finite magnitude, even when nearest rounding is finite.
    let value = int
        .to_f64()
        .unwrap_or_else(|| true_div(int, &BigInt::one()));
    value.is_finite().then_some(value)
}

/// Express a finite binary64 value as a reduced ratio with a positive denominator.
#[cfg(feature = "malachite-bigint")]
#[must_use]
pub fn float_to_ratio(value: f64) -> Option<(BigInt, BigInt)> {
    use core::cmp::Ordering;
    use malachite_q::Rational;

    let sign = match value.partial_cmp(&0.0)? {
        Ordering::Less => Sign::Minus,
        Ordering::Equal => return Some((0.into(), 1.into())),
        Ordering::Greater => Sign::Plus,
    };
    Rational::try_from(value).ok().map(|x| {
        let (numer, denom) = x.into_numerator_and_denominator();
        (
            BigInt::from_biguint(sign, numer.into()),
            BigUint::from(denom).into(),
        )
    })
}

#[cfg(all(feature = "num-bigint", not(feature = "malachite-bigint")))]
#[must_use]
pub fn float_to_ratio(value: f64) -> Option<(BigInt, BigInt)> {
    let bits = value.to_bits();
    let raw_exponent = ((bits >> 52) & 0x7ff) as i32;
    if raw_exponent == 0x7ff {
        return None;
    }
    let mut mantissa = bits & ((1 << 52) - 1);
    if raw_exponent != 0 {
        mantissa |= 1 << 52;
    }
    if mantissa == 0 {
        return Some((0.into(), 1.into()));
    }
    let zeros = mantissa.trailing_zeros();
    mantissa >>= zeros;
    let exponent = raw_exponent.max(1) - 1075 + zeros as i32;
    let mut numerator = BigInt::from(mantissa);
    if bits >> 63 != 0 {
        numerator = -numerator;
    }
    Some(if exponent >= 0 {
        (numerator << exponent as usize, 1.into())
    } else {
        (numerator, BigInt::from(1) << (-exponent as usize))
    })
}

/// Round the quotient of two integers to a binary64 float. Denominator must be nonzero.
#[cfg(feature = "malachite-bigint")]
#[must_use]
pub fn true_div(numerator: &BigInt, denominator: &BigInt) -> f64 {
    use malachite_base::{num::conversion::traits::RoundingInto, rounding_modes::RoundingMode};
    use malachite_q::Rational;

    // Rational has no signed zero. Preserve the division sign before
    // converting a zero numerator, as CPython's long_true_divide does.
    if numerator.sign() == Sign::NoSign && denominator.sign() == Sign::Minus {
        return -0.0;
    }
    let rational = Rational::from_integers_ref(numerator.into(), denominator.into());
    // Nearest rounding can return the largest finite value for a quotient
    // slightly beyond it; overflow starts at the halfway rounding boundary.
    rational.rounding_into(RoundingMode::Nearest).0
}

#[cfg(all(feature = "num-bigint", not(feature = "malachite-bigint")))]
#[must_use]
pub fn true_div(numerator: &BigInt, denominator: &BigInt) -> f64 {
    use core::cmp::Ordering;
    use num_integer::Integer;
    use num_traits::ToPrimitive;

    let sign =
        u64::from((numerator.sign() == Sign::Minus) ^ (denominator.sign() == Sign::Minus)) << 63;
    let numerator = numerator.magnitude();
    let denominator = denominator.magnitude();
    assert!(denominator.bits() > 0, "division by zero");
    if numerator.bits() == 0 {
        return f64::from_bits(sign);
    }

    // Estimate the exponent by the length difference, then compare the
    // normalized integers to resolve the one-bit uncertainty.
    let mut exponent = i128::from(numerator.bits()) - i128::from(denominator.bits());
    if exponent > 1024 {
        return f64::from_bits(sign | (0x7ff << 52));
    }
    if exponent < -1075 {
        return f64::from_bits(sign);
    }
    let below_power = if exponent >= 0 {
        numerator < &(denominator << exponent as usize)
    } else {
        &(numerator << (-exponent as usize)) < denominator
    };
    if below_power {
        exponent -= 1;
    }
    if exponent > 1023 {
        return f64::from_bits(sign | (0x7ff << 52));
    }
    if exponent < -1075 {
        return f64::from_bits(sign);
    }

    // Round once, directly to a normal or subnormal significand.
    let hidden = 1u64 << 52;
    let shift = 52 - exponent.max(-1022);
    let (quotient, rem, divisor) = if shift >= 0 {
        let (q, r) = (numerator << shift as usize).div_rem(denominator);
        (q, r, alloc::borrow::Cow::Borrowed(denominator))
    } else {
        let divisor = denominator << (-shift as usize);
        let (q, r) = numerator.div_rem(&divisor);
        (q, r, alloc::borrow::Cow::Owned(divisor))
    };
    let mut significand = quotient.to_u64().expect("binary64 significand fits u64");
    let round_up = match (rem << 1usize).cmp(divisor.as_ref()) {
        Ordering::Greater => true,
        Ordering::Equal => significand & 1 != 0,
        Ordering::Less => false,
    };
    significand += u64::from(round_up);
    let magnitude = if exponent < -1022 {
        // Rounding the largest subnormal upwards produces the first normal.
        significand
    } else {
        // A carry out of the significand increments the biased exponent.
        ((exponent + 1023) as u64 * hidden) + significand - hidden
    };
    f64::from_bits(sign | magnitude)
}

#[cfg(all(feature = "num-bigint", not(feature = "malachite-bigint")))]
extern crate alloc;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_to_float_checks_the_halfway_overflow_boundary() {
        let one = BigInt::from(1);
        let halfway = (&one << 1024usize) - (&one << 970usize);
        let just_below = &halfway - &one;
        assert_eq!(bigint_to_finite_float(&just_below), Some(f64::MAX));
        assert_eq!(bigint_to_finite_float(&-&just_below), Some(-f64::MAX));
        assert_eq!(bigint_to_finite_float(&halfway), None);
        assert_eq!(bigint_to_finite_float(&-&halfway), None);
    }

    #[test]
    fn exact_float_ratios() {
        assert_eq!(float_to_ratio(-0.0), Some((0.into(), 1.into())));
        assert_eq!(float_to_ratio(-1.25), Some(((-5).into(), 4.into())));
        assert_eq!(float_to_ratio(f64::INFINITY), None);
        assert_eq!(float_to_ratio(f64::NAN), None);
        assert_eq!(
            float_to_ratio(f64::from_bits(1)),
            Some((1.into(), BigInt::from(1) << 1074usize))
        );
    }

    #[test]
    fn integer_division_rounds_once_to_nearest_even() {
        let one = BigInt::from(1);
        let d = &one << 53usize;
        assert_eq!(true_div(&(&d + 1), &d).to_bits(), 1.0f64.to_bits());
        assert_eq!(true_div(&(&d + 3), &d).to_bits(), 1.0f64.to_bits() + 2);
        let d = &one << 1075usize;
        assert_eq!(true_div(&(-&one), &d).to_bits(), (-0.0f64).to_bits());
        assert_eq!(true_div(&BigInt::from(3), &d).to_bits(), 2);
        let threshold = (&one << 1024usize) - (&one << 970usize);
        assert_eq!(true_div(&(&threshold - 1), &one), f64::MAX);
        assert_eq!(true_div(&threshold, &one), f64::INFINITY);
        assert_eq!(true_div(&0.into(), &(-one)).to_bits(), (-0.0f64).to_bits());
    }
}
