//! Core geometry, mesh, and material types for the 3D generation engine.

/// Basic 3D triangle mesh representation with optional normals, UVs, and vertex colors.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawMesh {
    /// 3D vertex positions [x, y, z] in model space.
    pub positions: Vec<[f32; 3]>,
    /// Per-vertex surface normal unit vectors [nx, ny, nz].
    pub normals: Vec<[f32; 3]>,
    /// Per-vertex 2D texture coordinates [u, v] in range 0.0..=1.0.
    pub uvs: Vec<[f32; 2]>,
    /// Triangle face vertex indices. Length is always a multiple of 3.
    pub indices: Vec<u32>,
    /// Optional per-vertex RGBA colors (0.0..=1.0).
    pub colors: Option<Vec<[f32; 4]>>,
}

impl RawMesh {
    pub fn new(positions: Vec<[f32; 3]>, indices: Vec<u32>) -> Self {
        Self {
            positions,
            normals: Vec::new(),
            uvs: Vec::new(),
            indices,
            colors: None,
        }
    }

    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    pub fn vertex_count(&self) -> usize {
        self.positions.len()
    }

    /// Computes the exact axis-aligned bounding box `[min, max]`, ignoring non-finite vertex
    /// coordinates and falling back to `0.0` on any axis without finite samples so glTF 2.0
    /// `POSITION` accessor bounds and skinning height calculations stay finite.
    pub fn compute_aabb(&self) -> ([f32; 3], [f32; 3]) {
        if self.positions.is_empty() {
            return ([0.0, 0.0, 0.0], [0.0, 0.0, 0.0]);
        }
        let mut min = [f32::INFINITY; 3];
        let mut max = [f32::NEG_INFINITY; 3];
        let mut seen = [false; 3];
        for p in &self.positions {
            for i in 0..3 {
                let v = p[i];
                if !v.is_finite() {
                    continue;
                }
                if !seen[i] {
                    min[i] = v;
                    max[i] = v;
                    seen[i] = true;
                } else {
                    if v < min[i] {
                        min[i] = v;
                    }
                    if v > max[i] {
                        max[i] = v;
                    }
                }
            }
        }
        for i in 0..3 {
            if !seen[i] {
                min[i] = 0.0;
                max[i] = 0.0;
            }
        }
        (min, max)
    }
}

/// Baked PBR texture map and material properties.
#[derive(Debug, Clone)]
pub struct BakedMaterial {
    /// Texture width in pixels (e.g. 512, 1024, 2048).
    pub width: u32,
    /// Texture height in pixels.
    pub height: u32,
    /// Raw PNG-encoded image bytes of the Albedo base color map.
    pub base_color_png: Vec<u8>,
    /// PBR roughness factor (0.0 = mirror, 1.0 = diffuse). Default 0.6.
    pub roughness_factor: f32,
    /// PBR metallic factor (0.0 = dielectric, 1.0 = pure metal). Default 0.1.
    pub metallic_factor: f32,
    /// Base color multiplier [R, G, B, A].
    pub base_color_factor: [f32; 4],
}

impl Default for BakedMaterial {
    fn default() -> Self {
        Self {
            width: 1024,
            height: 1024,
            base_color_png: Vec::new(),
            roughness_factor: 0.6,
            metallic_factor: 0.1,
            base_color_factor: [1.0, 1.0, 1.0, 1.0],
        }
    }
}

/// Telemetry and execution statistics for 3D mesh generation.
#[derive(Debug, Clone, PartialEq)]
pub struct GenerationStats {
    pub vertex_count: usize,
    pub triangle_count: usize,
    pub execution_time_ms: u64,
    pub aabb_min: [f32; 3],
    pub aabb_max: [f32; 3],
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_aabb_ignores_non_finite_positions_and_defaults_empty_axes_to_zero() {
        let mesh = RawMesh::new(
            vec![
                [f32::NAN, f32::INFINITY, -2.5],
                [f32::NAN, f32::NEG_INFINITY, 4.25],
            ],
            Vec::new(),
        );
        let (min, max) = mesh.compute_aabb();
        assert!(
            min.iter().all(|v| v.is_finite()) && max.iter().all(|v| v.is_finite()),
            "AABB bounds must stay glTF-finite, got min={min:?} max={max:?}"
        );
        assert_eq!(min, [0.0, 0.0, -2.5]);
        assert_eq!(max, [0.0, 0.0, 4.25]);
    }

    #[test]
    fn compute_aabb_computes_exact_finite_bounds_across_mixed_samples() {
        let mesh = RawMesh::new(
            vec![
                [f32::NEG_INFINITY, 1.0, f32::NAN],
                [-3.0, f32::INFINITY, 2.0],
                [5.0, -1.5, f32::NEG_INFINITY],
            ],
            Vec::new(),
        );
        let (min, max) = mesh.compute_aabb();
        assert_eq!(min, [-3.0, -1.5, 2.0]);
        assert_eq!(max, [5.0, 1.0, 2.0]);
        assert_eq!(RawMesh::default().compute_aabb(), ([0.0; 3], [0.0; 3]));
    }
}
