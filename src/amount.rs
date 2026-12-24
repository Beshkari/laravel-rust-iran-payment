use std::num::NonZeroU64;
use thiserror::Error;

const RIALS_PER_TOMAN: u64 = 10;

/// An invalid or unrepresentable payment amount.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum AmountError {
    #[error("payment amount must be positive")]
    Zero,
    #[error("currency conversion exceeds the integer range")]
    Overflow,
    #[error("amount is not a whole number of tomans")]
    FractionalToman,
}

/// A positive amount in whole rials.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Rial(NonZeroU64);

impl Rial {
    pub fn new(value: u64) -> Result<Self, AmountError> {
        NonZeroU64::new(value).map(Self).ok_or(AmountError::Zero)
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

/// A positive amount in whole tomans.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Toman(NonZeroU64);

impl Toman {
    pub fn new(value: u64) -> Result<Self, AmountError> {
        NonZeroU64::new(value).map(Self).ok_or(AmountError::Zero)
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl TryFrom<Toman> for Rial {
    type Error = AmountError;

    fn try_from(toman: Toman) -> Result<Self, Self::Error> {
        let value = toman
            .get()
            .checked_mul(RIALS_PER_TOMAN)
            .ok_or(AmountError::Overflow)?;
        Self::new(value)
    }
}

impl TryFrom<Rial> for Toman {
    type Error = AmountError;

    fn try_from(rial: Rial) -> Result<Self, Self::Error> {
        if !rial.get().is_multiple_of(RIALS_PER_TOMAN) {
            return Err(AmountError::FractionalToman);
        }
        Self::new(rial.get() / RIALS_PER_TOMAN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_convert_exactly_and_check_boundaries() {
        let max_toman = Toman::new(u64::MAX / 10).unwrap();
        let rial = Rial::try_from(max_toman).unwrap();
        assert_eq!(rial.get(), u64::MAX - 5);
        assert_eq!(Toman::try_from(rial), Ok(max_toman));
        assert_eq!(
            Rial::try_from(Toman::new(max_toman.get() + 1).unwrap()),
            Err(AmountError::Overflow)
        );
        assert_eq!(
            Toman::try_from(Rial::new(11).unwrap()),
            Err(AmountError::FractionalToman)
        );
        assert_eq!(Rial::new(0), Err(AmountError::Zero));
        assert_eq!(Toman::new(0), Err(AmountError::Zero));
    }

    #[test]
    fn integer_conversion_matches_a_wide_arithmetic_oracle() {
        let boundary = u64::MAX / 10;
        let mut sample = 0x9e37_79b9_7f4a_7c15u64;
        let generated = std::iter::from_fn(|| {
            sample = sample
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            Some(sample.max(1))
        })
        .take(8_192);
        for value in (boundary - 20..=boundary + 20).chain(generated) {
            let toman = Toman::new(value).unwrap();
            let rial = Rial::new(value).unwrap();
            let expected = u64::try_from(u128::from(value) * 10);
            match expected {
                Ok(expected) => {
                    let converted = Rial::try_from(toman).unwrap();
                    assert_eq!(converted.get(), expected);
                    assert_eq!(Toman::try_from(converted), Ok(toman));
                }
                Err(_) => assert_eq!(Rial::try_from(toman), Err(AmountError::Overflow)),
            }
            match Toman::try_from(rial) {
                Ok(converted) => assert_eq!(Rial::try_from(converted), Ok(rial)),
                Err(error) => {
                    assert_eq!(error, AmountError::FractionalToman);
                    assert_ne!(value % 10, 0);
                }
            }
        }
    }
}
