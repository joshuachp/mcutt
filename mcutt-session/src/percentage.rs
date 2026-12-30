//! Percentage that can't be greater than 100.

/// Percentage, between 0 and 100.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Percentage(u8);

impl Percentage {
    /// Creates the percentage, it's [`None`] if the value is greater than 100.
    #[must_use]
    pub const fn new(value: u8) -> Option<Self> {
        if value > 100 {
            return None;
        }

        Some(Self(value))
    }

    /// Returns the value, between 0 and 100.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn at_most_100() {
        for value in [0, 20, 100] {
            assert_eq!(Percentage::new(value).map(Percentage::get), Some(value));
        }

        for value in [101, u8::MAX] {
            assert_eq!(Percentage::new(value), None);
        }
    }
}
