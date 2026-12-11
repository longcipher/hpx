const SHIFT: i32 = 6;
const ONE_PX: i32 = 1 << SHIFT;
const SCALE_F64: f64 = ONE_PX as f64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct LayoutUnit(i32);

impl LayoutUnit {
    pub const ZERO: Self = Self(0);

    pub fn from_f64_px(v: f64) -> Self {
        if !v.is_finite() {
            return Self::ZERO;
        }
        let scaled = (v * SCALE_F64).round();
        let clamped = scaled.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
        Self(clamped)
    }

    pub fn from_taffy_f32(v: f32) -> Self {
        Self::from_f64_px(f64::from(v))
    }

    pub fn to_f64_px(self) -> f64 {
        f64::from(self.0) / SCALE_F64
    }

    pub fn raw(self) -> i32 {
        self.0
    }
}

impl std::ops::Add for LayoutUnit {
    type Output = Self;
    fn add(self, rhs: Self) -> Self::Output {
        Self(self.0.saturating_add(rhs.0))
    }
}

impl std::ops::Sub for LayoutUnit {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self::Output {
        Self(self.0.saturating_sub(rhs.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantizes_to_64ths() {
        let v = LayoutUnit::from_f64_px(1.3);
        assert_eq!(v.to_f64_px(), 1.296875);
        assert_eq!(v.raw(), 83);
    }

    #[test]
    fn integer_pixels_round_trip() {
        let v = LayoutUnit::from_f64_px(100.0);
        assert_eq!(v.to_f64_px(), 100.0);
    }

    #[test]
    fn nan_becomes_zero() {
        let v = LayoutUnit::from_f64_px(f64::NAN);
        assert_eq!(v.raw(), 0);
    }

    #[test]
    fn from_taffy_f32_quantizes() {
        let v = LayoutUnit::from_taffy_f32(1.3);
        assert_eq!(v.to_f64_px(), 1.296875);
    }
}
