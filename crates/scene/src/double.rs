//! Approximately 106-bit double-double arithmetic for extreme multiscale coordinates.
//! Integer subtraction has already removed the distant canvas origin before conversion.

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Double {
    pub hi: f64,
    pub lo: f64,
}

impl Double {
    pub fn scalar(hi: f64) -> Self {
        Self { hi, lo: 0.0 }
    }

    pub fn integer(n: i128) -> Self {
        let hi = n as f64;
        Self { hi, lo: n.saturating_sub(hi as i128) as f64 }
    }

    pub fn normalized(hi: f64, lo: f64) -> Self {
        let sum = hi + lo;
        Self { hi: sum, lo: lo - (sum - hi) }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn add(self, b: Self) -> Self {
        let sum = self.hi + b.hi;
        let v = sum - self.hi;
        let error = (self.hi - (sum - v)) + (b.hi - v) + self.lo + b.lo;
        Self::normalized(sum, error)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn neg(self) -> Self {
        Self { hi: -self.hi, lo: -self.lo }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn sub(self, b: Self) -> Self {
        self.add(b.neg())
    }

    #[allow(clippy::should_implement_trait)]
    pub fn mul(self, b: Self) -> Self {
        let product = self.hi * b.hi;
        Self::normalized(product, self.hi.mul_add(b.hi, -product) + self.hi * b.lo + self.lo * b.hi + self.lo * b.lo)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn div(self, b: Self) -> Self {
        let q = self.hi / b.hi;
        let remainder = self.sub(b.mul(Self::scalar(q)));
        Self::normalized(q, (remainder.hi + remainder.lo) / b.hi)
    }

    pub fn sqrt(self) -> Self {
        let root = self.hi.max(0.0).sqrt();
        if root == 0.0 {
            return Self::scalar(0.0);
        }
        Self::scalar(root).add(self.sub(Self::scalar(root).mul(Self::scalar(root))).div(Self::scalar(2.0 * root)))
    }

    pub fn value(self) -> f64 {
        self.hi + self.lo
    }
}

#[cfg(test)]
mod tests {
    use super::Double;

    #[test]
    fn integer_and_arithmetic_preserve_wide_precision() {
        let big = 1_i128 << 80;
        let a = Double::integer(big + 12345);
        let b = Double::integer(big);
        assert!((a.sub(b).value() - 12345.0).abs() < 1e-9);
        let two = Double::scalar(2.0);
        assert!((two.sqrt().mul(two.sqrt()).value() - 2.0).abs() < 1e-15);
        assert_eq!(Double::scalar(0.0).sqrt().value(), 0.0);
    }
}
