//! Zero-dependency 3D vector and transform math utilities.

use std::ops::{Add, AddAssign, Div, Mul, Neg, Sub, SubAssign};

/// Self-contained 3D vector for procedural SDF evaluation and mesh geometry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

impl Vec3 {
    pub const ZERO: Self = Self {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    };
    pub const ONE: Self = Self {
        x: 1.0,
        y: 1.0,
        z: 1.0,
    };
    pub const UP: Self = Self {
        x: 0.0,
        y: 1.0,
        z: 0.0,
    };

    #[inline(always)]
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }

    #[inline(always)]
    pub fn dot(self, other: Self) -> f32 {
        self.x * other.x + self.y * other.y + self.z * other.z
    }

    #[inline(always)]
    pub fn cross(self, other: Self) -> Self {
        Self {
            x: self.y * other.z - self.z * other.y,
            y: self.z * other.x - self.x * other.z,
            z: self.x * other.y - self.y * other.x,
        }
    }

    #[inline(always)]
    pub fn length_sq(self) -> f32 {
        self.dot(self)
    }

    #[inline(always)]
    pub fn length(self) -> f32 {
        let sq = self.length_sq();
        if sq.is_finite() || !self.x.is_finite() || !self.y.is_finite() || !self.z.is_finite() {
            return sq.sqrt();
        }
        // Finite components whose sum of squares overflowed f32::MAX: scale by max component
        // via division (avoids subnormal underflow on 1.0 / f32::MAX).
        let scale = self.abs().max_elem();
        if scale <= 0.0 {
            return 0.0;
        }
        let scaled = self / scale;
        scale * scaled.length_sq().sqrt()
    }

    #[inline(always)]
    pub fn normalize(self) -> Self {
        if !self.x.is_finite() || !self.y.is_finite() || !self.z.is_finite() {
            return Self::UP;
        }
        let sq = self.length_sq();
        if sq.is_finite() {
            let len = sq.sqrt();
            if len > 1e-8 {
                return self * (1.0 / len);
            }
            return Self::UP;
        }
        let scale = self.abs().max_elem();
        if scale <= 0.0 || !scale.is_finite() {
            return Self::UP;
        }
        let scaled = self / scale;
        let scaled_len = scaled.length_sq().sqrt();
        if scaled_len.is_finite() && scaled_len > 1e-8 {
            scaled * (1.0 / scaled_len)
        } else {
            Self::UP
        }
    }

    #[inline(always)]
    pub fn abs(self) -> Self {
        Self::new(self.x.abs(), self.y.abs(), self.z.abs())
    }

    #[inline(always)]
    pub fn max_elem(self) -> f32 {
        self.x.max(self.y.max(self.z))
    }

    #[inline(always)]
    pub fn min_elem(self) -> f32 {
        self.x.min(self.y.min(self.z))
    }

    #[inline(always)]
    pub fn component_max(self, other: Self) -> Self {
        Self::new(
            self.x.max(other.x),
            self.y.max(other.y),
            self.z.max(other.z),
        )
    }

    #[inline(always)]
    pub fn component_min(self, other: Self) -> Self {
        Self::new(
            self.x.min(other.x),
            self.y.min(other.y),
            self.z.min(other.z),
        )
    }

    #[inline(always)]
    pub fn to_array(self) -> [f32; 3] {
        [self.x, self.y, self.z]
    }

    #[inline(always)]
    pub fn from_array(arr: [f32; 3]) -> Self {
        Self::new(arr[0], arr[1], arr[2])
    }
}

impl Add for Vec3 {
    type Output = Self;
    #[inline(always)]
    fn add(self, rhs: Self) -> Self {
        Self::new(self.x + rhs.x, self.y + rhs.y, self.z + rhs.z)
    }
}

impl AddAssign for Vec3 {
    #[inline(always)]
    fn add_assign(&mut self, rhs: Self) {
        self.x += rhs.x;
        self.y += rhs.y;
        self.z += rhs.z;
    }
}

impl Sub for Vec3 {
    type Output = Self;
    #[inline(always)]
    fn sub(self, rhs: Self) -> Self {
        Self::new(self.x - rhs.x, self.y - rhs.y, self.z - rhs.z)
    }
}

impl SubAssign for Vec3 {
    #[inline(always)]
    fn sub_assign(&mut self, rhs: Self) {
        self.x -= rhs.x;
        self.y -= rhs.y;
        self.z -= rhs.z;
    }
}

impl Mul<f32> for Vec3 {
    type Output = Self;
    #[inline(always)]
    fn mul(self, rhs: f32) -> Self {
        Self::new(self.x * rhs, self.y * rhs, self.z * rhs)
    }
}

impl Mul<Vec3> for Vec3 {
    type Output = Self;
    #[inline(always)]
    fn mul(self, rhs: Vec3) -> Self {
        Self::new(self.x * rhs.x, self.y * rhs.y, self.z * rhs.z)
    }
}

impl Div<f32> for Vec3 {
    type Output = Self;
    #[inline(always)]
    fn div(self, rhs: f32) -> Self {
        Self::new(self.x / rhs, self.y / rhs, self.z / rhs)
    }
}

impl Neg for Vec3 {
    type Output = Self;
    #[inline(always)]
    fn neg(self) -> Self {
        Self::new(-self.x, -self.y, -self.z)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vec3_normalize_rejects_non_finite_components_without_nan() {
        for bad in [
            Vec3::new(f32::INFINITY, 0.0, 0.0),
            Vec3::new(1.0, f32::NEG_INFINITY, 0.0),
            Vec3::new(0.0, 0.0, f32::NAN),
            Vec3::new(f32::INFINITY, f32::NEG_INFINITY, f32::INFINITY),
        ] {
            let n = bad.normalize();
            assert_eq!(n, Vec3::UP, "expected Vec3::UP for {bad:?}, got {n:?}");
            assert!(n.x.is_finite() && n.y.is_finite() && n.z.is_finite());
        }
    }

    #[test]
    fn vec3_length_and_normalize_handle_large_finite_components_without_overflow() {
        let huge_x = Vec3::new(1e20, 0.0, 0.0);
        let len = huge_x.length();
        assert!(
            len.is_finite(),
            "expected finite length for {huge_x:?}, got {len}"
        );
        assert!((len - 1e20).abs() <= 1e14, "unexpected length {len}");

        let n_x = huge_x.normalize();
        assert!(
            (n_x.x - 1.0).abs() < 1e-6 && n_x.y.abs() < 1e-6 && n_x.z.abs() < 1e-6,
            "got {n_x:?}"
        );

        let huge_diag = Vec3::new(f32::MAX, f32::MAX, 0.0);
        let n_diag = huge_diag.normalize();
        let expected = std::f32::consts::FRAC_1_SQRT_2;
        assert!(
            (n_diag.x - expected).abs() < 1e-5
                && (n_diag.y - expected).abs() < 1e-5
                && n_diag.z.abs() < 1e-6,
            "expected unit diagonal ({expected}, {expected}, 0), got {n_diag:?}"
        );
    }

    #[test]
    fn vec3_length_and_normalize_preserve_normal_and_near_zero_vectors() {
        let v = Vec3::new(3.0, 4.0, 0.0);
        assert!((v.length() - 5.0).abs() < 1e-6);
        let n = v.normalize();
        assert!((n.x - 0.6).abs() < 1e-6 && (n.y - 0.8).abs() < 1e-6 && n.z.abs() < 1e-6);
        assert_eq!(Vec3::ZERO.normalize(), Vec3::UP);
        assert_eq!(Vec3::new(1e-12, 0.0, 0.0).normalize(), Vec3::UP);
    }
}
