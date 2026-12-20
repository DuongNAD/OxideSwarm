//! Pure-Rust 3D Linear Algebra & Cardano/Smith Eigen-Decomposition for Skeletal Rigging.
//!
//! Provides zero-external-dependency `Vec3`, `Mat4`, `Quat`, rigid matrix inversion,
//! and closed-form 3x3 real symmetric eigen-decomposition.

use std::ops::{Add, Div, Mul, Neg, Sub};

/// 3D Vector for rigging geometry and spatial landmarks.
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
    pub const DOWN: Self = Self {
        x: 0.0,
        y: -1.0,
        z: 0.0,
    };
    pub const FORWARD: Self = Self {
        x: 0.0,
        y: 0.0,
        z: 1.0,
    };
    pub const BACK: Self = Self {
        x: 0.0,
        y: 0.0,
        z: -1.0,
    };
    pub const RIGHT: Self = Self {
        x: 1.0,
        y: 0.0,
        z: 0.0,
    };
    pub const LEFT: Self = Self {
        x: -1.0,
        y: 0.0,
        z: 0.0,
    };

    #[inline(always)]
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }

    #[inline(always)]
    pub fn dot(self, rhs: Self) -> f32 {
        self.x * rhs.x + self.y * rhs.y + self.z * rhs.z
    }

    #[inline(always)]
    pub fn cross(self, rhs: Self) -> Self {
        Self {
            x: self.y * rhs.z - self.z * rhs.y,
            y: self.z * rhs.x - self.x * rhs.z,
            z: self.x * rhs.y - self.y * rhs.x,
        }
    }

    #[inline(always)]
    pub fn length_sq(self) -> f32 {
        self.dot(self)
    }

    #[inline(always)]
    pub fn length(self) -> f32 {
        self.length_sq().sqrt()
    }

    #[inline(always)]
    pub fn distance(self, rhs: Self) -> f32 {
        (self - rhs).length()
    }

    #[inline(always)]
    pub fn normalize(self) -> Self {
        if !self.x.is_finite() || !self.y.is_finite() || !self.z.is_finite() {
            return Self::UP;
        }
        let len = self.length();
        if len.is_finite() {
            if len > 1e-8 {
                Self::new(self.x / len, self.y / len, self.z / len)
            } else {
                Self::UP
            }
        } else {
            let scale = self.x.abs().max(self.y.abs()).max(self.z.abs());
            if scale > 0.0 && scale.is_finite() {
                let scaled = Self::new(self.x / scale, self.y / scale, self.z / scale);
                let slen = scaled.length();
                if slen.is_finite() && slen > 1e-8 {
                    Self::new(scaled.x / slen, scaled.y / slen, scaled.z / slen)
                } else {
                    Self::UP
                }
            } else {
                Self::UP
            }
        }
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

impl Sub for Vec3 {
    type Output = Self;
    #[inline(always)]
    fn sub(self, rhs: Self) -> Self {
        Self::new(self.x - rhs.x, self.y - rhs.y, self.z - rhs.z)
    }
}

impl Neg for Vec3 {
    type Output = Self;
    #[inline(always)]
    fn neg(self) -> Self {
        Self::new(-self.x, -self.y, -self.z)
    }
}

impl Mul<f32> for Vec3 {
    type Output = Self;
    #[inline(always)]
    fn mul(self, rhs: f32) -> Self {
        Self::new(self.x * rhs, self.y * rhs, self.z * rhs)
    }
}

impl Div<f32> for Vec3 {
    type Output = Self;
    #[inline(always)]
    fn div(self, rhs: f32) -> Self {
        let inv = 1.0 / rhs;
        Self::new(self.x * inv, self.y * inv, self.z * inv)
    }
}

/// Unit Quaternion [x, y, z, w] representing 3D spatial rotations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quat {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}

impl Quat {
    pub const IDENTITY: Self = Self {
        x: 0.0,
        y: 0.0,
        z: 0.0,
        w: 1.0,
    };

    #[inline(always)]
    pub const fn new(x: f32, y: f32, z: f32, w: f32) -> Self {
        Self { x, y, z, w }
    }

    #[inline(always)]
    pub fn to_array(self) -> [f32; 4] {
        [self.x, self.y, self.z, self.w]
    }

    #[inline(always)]
    pub fn from_array(arr: [f32; 4]) -> Self {
        Self::new(arr[0], arr[1], arr[2], arr[3])
    }

    /// Creates a unit quaternion from an axis and rotation angle (in radians).
    #[inline]
    pub fn from_axis_angle(axis: Vec3, angle_rad: f32) -> Self {
        if !angle_rad.is_finite() {
            return Self::IDENTITY;
        }
        let half = angle_rad * 0.5;
        let s = half.sin();
        let c = half.cos();
        let norm_axis = axis.normalize();
        Self {
            x: norm_axis.x * s,
            y: norm_axis.y * s,
            z: norm_axis.z * s,
            w: c,
        }
    }

    /// Creates a unit quaternion from Tait-Bryan Euler angles:
    /// `pitch` (X), `yaw` (Y), and `roll` (Z) in intrinsic Y-X-Z order.
    #[inline]
    pub fn from_euler(pitch: f32, yaw: f32, roll: f32) -> Self {
        let cx = (pitch * 0.5).cos();
        let sx = (pitch * 0.5).sin();
        let cy = (yaw * 0.5).cos();
        let sy = (yaw * 0.5).sin();
        let cz = (roll * 0.5).cos();
        let sz = (roll * 0.5).sin();

        Self {
            x: cy * sx * cz + sy * cx * sz,
            y: sy * cx * cz - cy * sx * sz,
            z: cy * cx * sz - sy * sx * cz,
            w: cy * cx * cz + sy * sx * sz,
        }
        .normalize()
    }

    #[inline(always)]
    pub fn dot(self, rhs: Self) -> f32 {
        self.x * rhs.x + self.y * rhs.y + self.z * rhs.z + self.w * rhs.w
    }

    #[inline(always)]
    pub fn length(self) -> f32 {
        (self.dot(self)).sqrt()
    }

    #[inline(always)]
    pub fn normalize(self) -> Self {
        if !self.x.is_finite() || !self.y.is_finite() || !self.z.is_finite() || !self.w.is_finite()
        {
            return Self::IDENTITY;
        }
        let len = self.length();
        if len.is_finite() {
            if len > 1e-8 {
                let inv = 1.0 / len;
                Self::new(self.x * inv, self.y * inv, self.z * inv, self.w * inv)
            } else {
                Self::IDENTITY
            }
        } else {
            let scale = self
                .x
                .abs()
                .max(self.y.abs())
                .max(self.z.abs())
                .max(self.w.abs());
            if scale > 0.0 && scale.is_finite() {
                let sx = self.x / scale;
                let sy = self.y / scale;
                let sz = self.z / scale;
                let sw = self.w / scale;
                let slen = (sx * sx + sy * sy + sz * sz + sw * sw).sqrt();
                if slen.is_finite() && slen > 1e-8 {
                    Self::new(sx / slen, sy / slen, sz / slen, sw / slen)
                } else {
                    Self::IDENTITY
                }
            } else {
                Self::IDENTITY
            }
        }
    }

    /// Hamilton quaternion product: `self * rhs`.
    #[inline]
    pub fn mul_quat(&self, rhs: &Self) -> Self {
        Self {
            x: self.w * rhs.x + self.x * rhs.w + self.y * rhs.z - self.z * rhs.y,
            y: self.w * rhs.y - self.x * rhs.z + self.y * rhs.w + self.z * rhs.x,
            z: self.w * rhs.z + self.x * rhs.y - self.y * rhs.x + self.z * rhs.w,
            w: self.w * rhs.w - self.x * rhs.x - self.y * rhs.y - self.z * rhs.z,
        }
    }

    /// Rotates a 3D vector by this quaternion.
    #[inline]
    pub fn rotate_vec3(&self, v: Vec3) -> Vec3 {
        let q_vec = Vec3::new(self.x, self.y, self.z);
        let uv = q_vec.cross(v);
        let uuv = q_vec.cross(uv);
        v + (uv * self.w + uuv) * 2.0
    }

    /// Spherical Linear Interpolation (Slerp) with shortest-path inversion
    /// and normalized lerp fallback for near-collinear quaternions.
    #[inline]
    pub fn slerp(q1: Self, q2: Self, t: f32) -> Self {
        let q1 = q1.normalize();
        if !t.is_finite() {
            return q1;
        }
        let mut q2 = q2.normalize();
        let mut dot = q1.dot(q2);
        if dot < 0.0 {
            q2 = Self::new(-q2.x, -q2.y, -q2.z, -q2.w);
            dot = -dot;
        }

        if dot > 0.9995 {
            // NLERP fallback
            let inv_t = 1.0 - t;
            Self::new(
                inv_t * q1.x + t * q2.x,
                inv_t * q1.y + t * q2.y,
                inv_t * q1.z + t * q2.z,
                inv_t * q1.w + t * q2.w,
            )
            .normalize()
        } else {
            let theta_0 = dot.clamp(-1.0, 1.0).acos();
            let sin_theta_0 = theta_0.sin();
            if !sin_theta_0.is_finite() || sin_theta_0.abs() <= 1e-6 {
                let inv_t = 1.0 - t;
                return Self::new(
                    inv_t * q1.x + t * q2.x,
                    inv_t * q1.y + t * q2.y,
                    inv_t * q1.z + t * q2.z,
                    inv_t * q1.w + t * q2.w,
                )
                .normalize();
            }
            let theta = theta_0 * t;
            let sin_theta = theta.sin();

            let s0 = (theta_0 - theta).sin() / sin_theta_0;
            let s1 = sin_theta / sin_theta_0;

            Self::new(
                s0 * q1.x + s1 * q2.x,
                s0 * q1.y + s1 * q2.y,
                s0 * q1.z + s1 * q2.z,
                s0 * q1.w + s1 * q2.w,
            )
            .normalize()
        }
    }
}

/// 4x4 Column-Major Affine Transformation Matrix for skeletal animation and Inverse Bind Matrices.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mat4 {
    /// Column-major storage: `cols[col][row]`
    pub cols: [[f32; 4]; 4],
}

impl Mat4 {
    pub const IDENTITY: Self = Self {
        cols: [
            [1.0, 0.0, 0.0, 0.0], // Col 0
            [0.0, 1.0, 0.0, 0.0], // Col 1
            [0.0, 0.0, 1.0, 0.0], // Col 2
            [0.0, 0.0, 0.0, 1.0], // Col 3
        ],
    };

    #[inline]
    pub const fn from_cols(cols: [[f32; 4]; 4]) -> Self {
        Self { cols }
    }

    /// Constructs a translation matrix.
    #[inline]
    pub fn from_translation(t: Vec3) -> Self {
        Self {
            cols: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [t.x, t.y, t.z, 1.0],
            ],
        }
    }

    /// Constructs a transformation matrix from Translation, Rotation (Quat), and Scale.
    #[inline]
    pub fn from_trs(t: Vec3, r: Quat, s: Vec3) -> Self {
        let x2 = r.x + r.x;
        let y2 = r.y + r.y;
        let z2 = r.z + r.z;

        let xx = r.x * x2;
        let xy = r.x * y2;
        let xz = r.x * z2;
        let yy = r.y * y2;
        let yz = r.y * z2;
        let zz = r.z * z2;
        let wx = r.w * x2;
        let wy = r.w * y2;
        let wz = r.w * z2;

        Self {
            cols: [
                [
                    (1.0 - (yy + zz)) * s.x,
                    (xy + wz) * s.x,
                    (xz - wy) * s.x,
                    0.0,
                ],
                [
                    (xy - wz) * s.y,
                    (1.0 - (xx + zz)) * s.y,
                    (yz + wx) * s.y,
                    0.0,
                ],
                [
                    (xz + wy) * s.z,
                    (yz - wx) * s.z,
                    (1.0 - (xx + yy)) * s.z,
                    0.0,
                ],
                [t.x, t.y, t.z, 1.0],
            ],
        }
    }

    /// Matrix multiplication: `self * rhs`.
    #[inline]
    #[allow(clippy::needless_range_loop)]
    pub fn mul_mat4(&self, rhs: &Self) -> Self {
        let mut out = [[0.0f32; 4]; 4];
        for col in 0..4 {
            for row in 0..4 {
                out[col][row] = self.cols[0][row] * rhs.cols[col][0]
                    + self.cols[1][row] * rhs.cols[col][1]
                    + self.cols[2][row] * rhs.cols[col][2]
                    + self.cols[3][row] * rhs.cols[col][3];
            }
        }
        Self { cols: out }
    }

    /// Exact inverse for rigid affine transformations (Rotation + Translation).
    ///
    /// For W = [ R  T ], W^(-1) = [ R^T  -R^T * T ]
    ///         [ 0  1 ]           [ 0       1     ]
    #[inline]
    pub fn inverse_rigid(&self) -> Self {
        // Transpose 3x3 upper-left rotation block
        let r00 = self.cols[0][0];
        let r01 = self.cols[1][0];
        let r02 = self.cols[2][0];
        let r10 = self.cols[0][1];
        let r11 = self.cols[1][1];
        let r12 = self.cols[2][1];
        let r20 = self.cols[0][2];
        let r21 = self.cols[1][2];
        let r22 = self.cols[2][2];

        // Translation vector
        let tx = self.cols[3][0];
        let ty = self.cols[3][1];
        let tz = self.cols[3][2];

        // Inverse translation: -R^T * T
        let itx = -(r00 * tx + r10 * ty + r20 * tz);
        let ity = -(r01 * tx + r11 * ty + r21 * tz);
        let itz = -(r02 * tx + r12 * ty + r22 * tz);

        Self {
            cols: [
                [r00, r01, r02, 0.0],
                [r10, r11, r12, 0.0],
                [r20, r21, r22, 0.0],
                [itx, ity, itz, 1.0],
            ],
        }
    }

    /// Transforms a 3D point by this 4x4 matrix (assuming w = 1.0).
    #[inline]
    pub fn transform_point3(&self, p: Vec3) -> Vec3 {
        Vec3::new(
            self.cols[0][0] * p.x + self.cols[1][0] * p.y + self.cols[2][0] * p.z + self.cols[3][0],
            self.cols[0][1] * p.x + self.cols[1][1] * p.y + self.cols[2][1] * p.z + self.cols[3][1],
            self.cols[0][2] * p.x + self.cols[1][2] * p.y + self.cols[2][2] * p.z + self.cols[3][2],
        )
    }

    /// Serializes matrix to a 16-element column-major float array compliant with glTF 2.0.
    #[inline]
    pub fn to_column_major_array(&self) -> [f32; 16] {
        [
            self.cols[0][0],
            self.cols[0][1],
            self.cols[0][2],
            self.cols[0][3],
            self.cols[1][0],
            self.cols[1][1],
            self.cols[1][2],
            self.cols[1][3],
            self.cols[2][0],
            self.cols[2][1],
            self.cols[2][2],
            self.cols[2][3],
            self.cols[3][0],
            self.cols[3][1],
            self.cols[3][2],
            self.cols[3][3],
        ]
    }
}

/// 3x3 Real Symmetric Eigen-Decomposition output.
#[derive(Debug, Clone, PartialEq)]
pub struct EigenDecomposition3 {
    /// Eigenvalues in descending order: lambda1 >= lambda2 >= lambda3 >= 0.
    pub eigenvalues: [f32; 3],
    /// Corresponding orthonormal eigenvectors (unit length).
    pub eigenvectors: [Vec3; 3],
}

/// Computes the closed-form real symmetric 3x3 eigen-decomposition of matrix `C`
/// using Smith's trigonometric Cardano solver.
#[inline]
pub fn eigen_decomposition_3x3(c: [[f32; 3]; 3]) -> EigenDecomposition3 {
    eigen_symmetric_3x3(c)
}

/// Computes the closed-form real symmetric 3x3 eigen-decomposition of matrix `C`
/// using Smith's trigonometric Cardano solver in scale-normalized `f64` arithmetic.
///
/// Guarantees a finite, right-handed orthonormal eigenbasis even for repeated eigenvalues
/// (prolate/oblate symmetry), small/large scales, or non-finite inputs.
pub fn eigen_symmetric_3x3(c: [[f32; 3]; 3]) -> EigenDecomposition3 {
    let canonical = |ev: f32| EigenDecomposition3 {
        eigenvalues: [ev, ev, ev],
        eigenvectors: [Vec3::RIGHT, Vec3::UP, Vec3::FORWARD],
    };

    if c.iter().flatten().any(|v| !v.is_finite()) {
        return canonical(0.0);
    }

    let c00 = f64::from(c[0][0]);
    let c11 = f64::from(c[1][1]);
    let c22 = f64::from(c[2][2]);
    let c01 = 0.5 * (f64::from(c[0][1]) + f64::from(c[1][0]));
    let c02 = 0.5 * (f64::from(c[0][2]) + f64::from(c[2][0]));
    let c12 = 0.5 * (f64::from(c[1][2]) + f64::from(c[2][1]));

    // 1. Mean trace
    let m = (c00 + c11 + c22) / 3.0;

    // 2. Shifted matrix B = C - m * I, normalized by max magnitude so small/large scales remain accurate.
    let b00 = c00 - m;
    let b11 = c11 - m;
    let b22 = c22 - m;
    let scale = [b00, b11, b22, c01, c02, c12]
        .into_iter()
        .fold(0.0_f64, |acc, v| acc.max(v.abs()));

    if !scale.is_finite() || scale <= 1e-30 * m.abs().max(1.0) {
        return canonical(m as f32);
    }

    let inv_s = 1.0 / scale;
    let s = [
        [b00 * inv_s, c01 * inv_s, c02 * inv_s],
        [c01 * inv_s, b11 * inv_s, c12 * inv_s],
        [c02 * inv_s, c12 * inv_s, b22 * inv_s],
    ];

    // 3. Normalized invariants of traceless symmetric S = (C - m*I) / scale
    let p_sq = (s[0][0] * s[0][0]
        + s[1][1] * s[1][1]
        + s[2][2] * s[2][2]
        + 2.0 * (s[0][1] * s[0][1] + s[0][2] * s[0][2] + s[1][2] * s[1][2]))
        / 6.0;
    if !p_sq.is_finite() || p_sq <= 1e-30 {
        return canonical(m as f32);
    }
    let p = p_sq.sqrt();
    let det_s = s[0][0] * (s[1][1] * s[2][2] - s[1][2] * s[1][2])
        - s[0][1] * (s[0][1] * s[2][2] - s[0][2] * s[1][2])
        + s[0][2] * (s[0][1] * s[1][2] - s[0][2] * s[1][1]);
    let phi_arg = (0.5 * det_s / (p_sq * p)).clamp(-1.0, 1.0);
    let phi = phi_arg.acos() / 3.0;

    // 4. Normalized eigenvalues of S (trace = 0) sorted descending: h0 >= h1 >= h2
    let two_pi_over_3 = std::f64::consts::FRAC_PI_3 * 2.0;
    let h_a = 2.0 * p * phi.cos();
    let h_c = 2.0 * p * (phi + two_pi_over_3).cos();
    let h_b = -(h_a + h_c);
    let mut h_vals = [h_a, h_b, h_c];
    h_vals.sort_by(|a, b| b.total_cmp(a));
    let [h0, h1, h2] = h_vals;

    // 5. Solve well-separated extreme eigenvalue(s) first so repeated eigenvalues produce an exact
    //    orthonormal eigenbasis for their 2D eigenspace rather than collapsing onto a fallback axis.
    let gap_hi = (h0 - h1).abs();
    let gap_lo = (h1 - h2).abs();
    let spread = (h0 - h2).abs().max(1e-12);
    let dup_eps = 1e-7 * spread;

    let (e0, e1, e2) = if gap_hi >= gap_lo {
        let v0 = solve_eigenvector_f64(s, h0).unwrap_or([1.0, 0.0, 0.0]);
        if gap_lo <= dup_eps {
            let v1 = orthogonal_unit_f64(v0);
            let v2 = normalize_f64(cross_f64(v0, v1)).unwrap_or_else(|| orthogonal_unit_f64(v0));
            (v0, v1, v2)
        } else {
            let raw_v2 = solve_eigenvector_f64(s, h2).unwrap_or_else(|| orthogonal_unit_f64(v0));
            let v2 = normalize_f64(sub_f64(raw_v2, scale_f64(v0, dot_f64(raw_v2, v0))))
                .unwrap_or_else(|| orthogonal_unit_f64(v0));
            let v1 = normalize_f64(cross_f64(v2, v0)).unwrap_or_else(|| orthogonal_unit_f64(v0));
            (v0, v1, v2)
        }
    } else {
        let v2 = solve_eigenvector_f64(s, h2).unwrap_or([0.0, 0.0, 1.0]);
        if gap_hi <= dup_eps {
            let v0 = orthogonal_unit_f64(v2);
            let v1 = normalize_f64(cross_f64(v2, v0)).unwrap_or_else(|| orthogonal_unit_f64(v2));
            (v0, v1, v2)
        } else {
            let raw_v0 = solve_eigenvector_f64(s, h0).unwrap_or_else(|| orthogonal_unit_f64(v2));
            let v0 = normalize_f64(sub_f64(raw_v0, scale_f64(v2, dot_f64(raw_v0, v2))))
                .unwrap_or_else(|| orthogonal_unit_f64(v2));
            let v1 = normalize_f64(cross_f64(v2, v0)).unwrap_or_else(|| orthogonal_unit_f64(v2));
            (v0, v1, v2)
        }
    };

    let to_vec3 = |v: [f64; 3]| Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32);
    EigenDecomposition3 {
        eigenvalues: [
            (m + scale * h0) as f32,
            (m + scale * h1) as f32,
            (m + scale * h2) as f32,
        ],
        eigenvectors: [to_vec3(e0), to_vec3(e1), to_vec3(e2)],
    }
}

#[inline]
fn dot_f64(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross_f64(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn sub_f64(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn scale_f64(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn normalize_f64(v: [f64; 3]) -> Option<[f64; 3]> {
    let len = dot_f64(v, v).sqrt();
    if len.is_finite() && len > 1e-15 {
        Some([v[0] / len, v[1] / len, v[2] / len])
    } else {
        None
    }
}

/// Returns a deterministic unit vector orthogonal to unit vector `v`.
#[inline]
fn orthogonal_unit_f64(v: [f64; 3]) -> [f64; 3] {
    let ax = v[0].abs();
    let ay = v[1].abs();
    let az = v[2].abs();
    let axis = if ax <= ay && ax <= az {
        [1.0, 0.0, 0.0]
    } else if ay <= az {
        [0.0, 1.0, 0.0]
    } else {
        [0.0, 0.0, 1.0]
    };
    normalize_f64(cross_f64(v, axis)).unwrap_or([0.0, 1.0, 0.0])
}

/// Solves `(S - h * I) * v = 0` for a unit eigenvector `v` of normalized symmetric `S`.
fn solve_eigenvector_f64(s: [[f64; 3]; 3], h: f64) -> Option<[f64; 3]> {
    let r0 = [s[0][0] - h, s[0][1], s[0][2]];
    let r1 = [s[1][0], s[1][1] - h, s[1][2]];
    let r2 = [s[2][0], s[2][1], s[2][2] - h];

    let c01 = cross_f64(r0, r1);
    let c02 = cross_f64(r0, r2);
    let c12 = cross_f64(r1, r2);

    let l01 = dot_f64(c01, c01);
    let l02 = dot_f64(c02, c02);
    let l12 = dot_f64(c12, c12);

    let (best_c, best_l) = if l01 >= l02 && l01 >= l12 {
        (c01, l01)
    } else if l02 >= l12 {
        (c02, l02)
    } else {
        (c12, l12)
    };

    if best_l > 1e-24 {
        return normalize_f64(best_c);
    }

    // Rank-1 fallback (multiplicity-2 eigenvalue): any unit vector orthogonal to the largest row.
    let rows = [r0, r1, r2];
    let mut best_row = r0;
    let mut best_row_l = 0.0_f64;
    for r in rows {
        let l = dot_f64(r, r);
        if l > best_row_l {
            best_row = r;
            best_row_l = l;
        }
    }
    normalize_f64(best_row).map(orthogonal_unit_f64)
}

#[cfg(test)]
mod math_guard_tests {
    use super::*;

    fn mat_mul_vec(c: [[f32; 3]; 3], v: Vec3) -> Vec3 {
        Vec3::new(
            c[0][0] * v.x + c[0][1] * v.y + c[0][2] * v.z,
            c[1][0] * v.x + c[1][1] * v.y + c[1][2] * v.z,
            c[2][0] * v.x + c[2][1] * v.y + c[2][2] * v.z,
        )
    }

    fn assert_valid_eigensystem(label: &str, c: [[f32; 3]; 3], tol: f32) {
        let dec = eigen_symmetric_3x3(c);
        for (i, (&val, &vec)) in dec
            .eigenvalues
            .iter()
            .zip(dec.eigenvectors.iter())
            .enumerate()
        {
            assert!(
                val.is_finite(),
                "{label}: eigenvalue[{i}] not finite: {val}"
            );
            assert!(
                vec.x.is_finite() && vec.y.is_finite() && vec.z.is_finite(),
                "{label}: eigenvector[{i}] not finite: {vec:?}"
            );
            assert!(
                (vec.length() - 1.0).abs() < 1e-4,
                "{label}: eigenvector[{i}] not unit length: len={}",
                vec.length()
            );
            let cv = mat_mul_vec(c, vec);
            let lv = vec * val;
            let err = (cv - lv).length();
            assert!(
                err <= tol,
                "{label}: C*e[{i}] != lambda[{i}]*e[{i}] (err={err}, lambda={val}, e={vec:?}, Cv={cv:?})"
            );
        }
        assert!(
            dec.eigenvalues[0] >= dec.eigenvalues[1] - tol
                && dec.eigenvalues[1] >= dec.eigenvalues[2] - tol,
            "{label}: eigenvalues not descending: {:?}",
            dec.eigenvalues
        );
        let [e0, e1, e2] = dec.eigenvectors;
        assert!(
            e0.dot(e1).abs() < 1e-4 && e0.dot(e2).abs() < 1e-4 && e1.dot(e2).abs() < 1e-4,
            "{label}: eigenvectors not mutually orthogonal: e0={e0:?}, e1={e1:?}, e2={e2:?}"
        );
        let det = e0.cross(e1).dot(e2);
        assert!(
            (det - 1.0).abs() < 1e-4,
            "{label}: eigenvectors not right-handed orthonormal (det={det}): {e0:?}, {e1:?}, {e2:?}"
        );
    }

    #[test]
    fn eigen_symmetric_handles_repeated_rotated_small_scale_and_non_finite() {
        // Prolate upright biped covariance: repeated smaller eigenvalues with Y as principal axis.
        let prolate_y = [[1.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 1.0]];
        assert_valid_eigensystem("prolate_y", prolate_y, 1e-4);

        // Oblate covariance: repeated largest eigenvalues (e1 used to get lambda=1 eigenvector!).
        let oblate_x = [[1.0, 0.0, 0.0], [0.0, 5.0, 0.0], [0.0, 0.0, 5.0]];
        assert_valid_eigensystem("oblate_x", oblate_x, 1e-4);

        let oblate_y = [[5.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 5.0]];
        assert_valid_eigensystem("oblate_y", oblate_y, 1e-4);

        // Rotated repeated-eigenvalue matrix R * diag(5, 5, 1) * R^T.
        let q = Quat::from_axis_angle(Vec3::new(1.0, 2.0, 3.0), 0.75);
        let r_cols = [
            q.rotate_vec3(Vec3::RIGHT),
            q.rotate_vec3(Vec3::UP),
            q.rotate_vec3(Vec3::FORWARD),
        ];
        let build_sym = |d: [f32; 3]| -> [[f32; 3]; 3] {
            let mut m = [[0.0f32; 3]; 3];
            for (row, m_row) in m.iter_mut().enumerate() {
                for (col, cell) in m_row.iter_mut().enumerate() {
                    let mut sum = 0.0;
                    for (k, &dk) in d.iter().enumerate() {
                        let a = r_cols[k].to_array()[row];
                        let b = r_cols[k].to_array()[col];
                        sum += dk * a * b;
                    }
                    *cell = sum;
                }
            }
            m
        };
        assert_valid_eigensystem("rotated_oblate", build_sym([5.0, 5.0, 1.0]), 1e-3);
        assert_valid_eigensystem("rotated_prolate", build_sym([5.0, 1.0, 1.0]), 1e-3);
        assert_valid_eigensystem("rotated_distinct", build_sym([7.0, 3.0, -2.0]), 1e-3);

        // Tiny-scale (millimeter mesh) covariance where raw p < 1e-12 previously collapsed to identity.
        let tiny = build_sym([3e-7, 2e-7, 1e-7]);
        let dec_tiny = eigen_symmetric_3x3(tiny);
        assert!(
            (dec_tiny.eigenvalues[0] - 3e-7).abs() < 1e-9
                && (dec_tiny.eigenvalues[2] - 1e-7).abs() < 1e-9,
            "tiny-scale eigenvalues collapsed: {:?}",
            dec_tiny.eigenvalues
        );
        assert_valid_eigensystem("tiny_scale", tiny, 1e-8);

        // Non-finite matrix must never return NaN/Inf.
        let bad = [[f32::NAN, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 2.0]];
        let dec_bad = eigen_symmetric_3x3(bad);
        assert!(dec_bad.eigenvalues.iter().all(|v| v.is_finite()));
        assert!(dec_bad
            .eigenvectors
            .iter()
            .all(|v| v.x.is_finite() && v.y.is_finite() && v.z.is_finite()));
    }

    #[test]
    fn vec3_and_quat_normalize_and_rotations_guard_overflow_and_non_finite() {
        let big_v = Vec3::new(1e20, 0.0, 0.0).normalize();
        assert!(
            (big_v.x - 1.0).abs() < 1e-5 && big_v.y == 0.0 && big_v.z == 0.0,
            "large Vec3::normalize lost direction: {big_v:?}"
        );
        let nan_v = Vec3::new(f32::NAN, 1.0, 0.0).normalize();
        assert_eq!(nan_v, Vec3::UP);

        let big_q = Quat::new(1e20, 0.0, 0.0, 0.0).normalize();
        assert!(
            (big_q.x - 1.0).abs() < 1e-5 && big_q.w == 0.0,
            "large Quat::normalize lost direction: {big_q:?}"
        );
        let nan_q = Quat::from_axis_angle(Vec3::UP, f32::NAN);
        assert_eq!(nan_q, Quat::IDENTITY);

        let slerp_nan_t = Quat::slerp(
            Quat::IDENTITY,
            Quat::from_axis_angle(Vec3::UP, 1.0),
            f32::NAN,
        );
        assert!(
            slerp_nan_t.x.is_finite()
                && slerp_nan_t.y.is_finite()
                && slerp_nan_t.z.is_finite()
                && slerp_nan_t.w.is_finite(),
            "slerp propagated NaN t: {slerp_nan_t:?}"
        );
    }
}
