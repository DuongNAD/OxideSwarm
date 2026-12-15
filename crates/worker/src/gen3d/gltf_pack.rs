//! Compliant Khronos glTF 2.0 Binary (.glb) packager (Feature F9).

use super::types::{BakedMaterial, RawMesh};
use serde_json::json;

pub const GLB_MAGIC: u32 = 0x46546C67; // "glTF"
pub const GLB_VERSION: u32 = 2;
pub const CHUNK_TYPE_JSON: u32 = 0x4E4F534A; // "JSON"
pub const CHUNK_TYPE_BIN: u32 = 0x004E4942; // "BIN\0"

pub const TARGET_ARRAY_BUFFER: u32 = 34962;
pub const TARGET_ELEMENT_ARRAY_BUFFER: u32 = 34963;

pub const COMPONENT_TYPE_UNSIGNED_SHORT: u32 = 5123;
pub const COMPONENT_TYPE_UNSIGNED_INT: u32 = 5125;
pub const COMPONENT_TYPE_FLOAT: u32 = 5126;

/// Packages a `RawMesh` and optional `BakedMaterial` into a compliant glTF 2.0 Binary (.glb) byte buffer.
pub fn pack_glb(mesh: &RawMesh, material: Option<&BakedMaterial>) -> Result<Vec<u8>, String> {
    pack_glb_cancellable(mesh, material, &|| false)
}

/// Packages a `RawMesh` and optional `BakedMaterial` into `.glb` with cooperative cancellation.
pub fn pack_glb_cancellable(
    mesh: &RawMesh,
    material: Option<&BakedMaterial>,
    should_stop: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    if should_stop() {
        return Err("Cancelled".to_string());
    }
    if mesh.positions.is_empty() || mesh.indices.is_empty() {
        return Err("Cannot pack empty mesh into glTF".to_string());
    }
    if !mesh.indices.len().is_multiple_of(3) {
        return Err(format!(
            "glTF triangle indices length ({}) must be a multiple of 3",
            mesh.indices.len()
        ));
    }
    if !mesh.normals.is_empty() && mesh.normals.len() != mesh.positions.len() {
        return Err(format!(
            "glTF normals count ({}) must match positions count ({})",
            mesh.normals.len(),
            mesh.positions.len()
        ));
    }
    if !mesh.uvs.is_empty() && mesh.uvs.len() != mesh.positions.len() {
        return Err(format!(
            "glTF uvs count ({}) must match positions count ({})",
            mesh.uvs.len(),
            mesh.positions.len()
        ));
    }
    for (idx, p) in mesh.positions.iter().enumerate() {
        if !(p[0].is_finite() && p[1].is_finite() && p[2].is_finite()) {
            return Err(format!(
                "Cannot pack non-finite vertex position at index {idx}"
            ));
        }
    }
    for (idx, n) in mesh.normals.iter().enumerate() {
        if !(n[0].is_finite() && n[1].is_finite() && n[2].is_finite()) {
            return Err(format!(
                "Cannot pack non-finite vertex normal at index {idx}"
            ));
        }
    }
    for (idx, uv) in mesh.uvs.iter().enumerate() {
        if !(uv[0].is_finite() && uv[1].is_finite()) {
            return Err(format!("Cannot pack non-finite vertex uv at index {idx}"));
        }
    }
    let pos_count = mesh.positions.len();
    for &idx in &mesh.indices {
        if (idx as usize) >= pos_count {
            return Err(format!(
                "glTF vertex index {idx} out of range (positions={pos_count})"
            ));
        }
    }
    if let Some(mat) = material {
        if !mat.base_color_factor.iter().all(|c| c.is_finite())
            || !mat.metallic_factor.is_finite()
            || !mat.roughness_factor.is_finite()
        {
            return Err("Cannot pack material with non-finite PBR factors".to_string());
        }
    }

    let mut bin_data = Vec::new();
    let mut buffer_views = Vec::new();
    let mut accessors = Vec::new();

    let (min_pos, max_pos) = mesh.compute_aabb();

    // 1. POSITION BufferView & Accessor (0)
    let pos_offset = bin_data.len();
    let pos_len = mesh.positions.len() * 12;
    for (idx, p) in mesh.positions.iter().enumerate() {
        if idx % 8192 == 0 && should_stop() {
            return Err("Cancelled".to_string());
        }
        bin_data.extend_from_slice(&p[0].to_le_bytes());
        bin_data.extend_from_slice(&p[1].to_le_bytes());
        bin_data.extend_from_slice(&p[2].to_le_bytes());
    }
    pad_to_4(&mut bin_data);
    buffer_views.push(json!({
        "buffer": 0,
        "byteOffset": pos_offset,
        "byteLength": pos_len,
        "target": TARGET_ARRAY_BUFFER
    }));
    accessors.push(json!({
        "bufferView": 0,
        "byteOffset": 0,
        "componentType": COMPONENT_TYPE_FLOAT,
        "count": mesh.positions.len(),
        "type": "VEC3",
        "min": min_pos,
        "max": max_pos
    }));

    // 2. NORMAL BufferView & Accessor (1)
    let has_normals = !mesh.normals.is_empty();
    let normal_accessor_idx = if has_normals {
        let norm_offset = bin_data.len();
        let norm_len = mesh.normals.len() * 12;
        for (idx, n) in mesh.normals.iter().enumerate() {
            if idx % 8192 == 0 && should_stop() {
                return Err("Cancelled".to_string());
            }
            bin_data.extend_from_slice(&n[0].to_le_bytes());
            bin_data.extend_from_slice(&n[1].to_le_bytes());
            bin_data.extend_from_slice(&n[2].to_le_bytes());
        }
        pad_to_4(&mut bin_data);
        let bv_idx = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": norm_offset,
            "byteLength": norm_len,
            "target": TARGET_ARRAY_BUFFER
        }));
        let acc_idx = accessors.len();
        accessors.push(json!({
            "bufferView": bv_idx,
            "byteOffset": 0,
            "componentType": COMPONENT_TYPE_FLOAT,
            "count": mesh.normals.len(),
            "type": "VEC3"
        }));
        Some(acc_idx)
    } else {
        None
    };

    // 3. TEXCOORD_0 BufferView & Accessor (2)
    let has_uvs = !mesh.uvs.is_empty();
    let uv_accessor_idx = if has_uvs {
        let uv_offset = bin_data.len();
        let uv_len = mesh.uvs.len() * 8;
        for (idx, uv) in mesh.uvs.iter().enumerate() {
            if idx % 8192 == 0 && should_stop() {
                return Err("Cancelled".to_string());
            }
            bin_data.extend_from_slice(&uv[0].to_le_bytes());
            bin_data.extend_from_slice(&uv[1].to_le_bytes());
        }
        pad_to_4(&mut bin_data);
        let bv_idx = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": uv_offset,
            "byteLength": uv_len,
            "target": TARGET_ARRAY_BUFFER
        }));
        let acc_idx = accessors.len();
        accessors.push(json!({
            "bufferView": bv_idx,
            "byteOffset": 0,
            "componentType": COMPONENT_TYPE_FLOAT,
            "count": mesh.uvs.len(),
            "type": "VEC2"
        }));
        Some(acc_idx)
    } else {
        None
    };

    // 4. INDICES BufferView & Accessor (3)
    if should_stop() {
        return Err("Cancelled".to_string());
    }
    let idx_offset = bin_data.len();
    let use_u16 = mesh.positions.len() <= 65535;
    let (idx_len, comp_type) = if use_u16 {
        for (i, &idx) in mesh.indices.iter().enumerate() {
            if i % 8192 == 0 && should_stop() {
                return Err("Cancelled".to_string());
            }
            bin_data.extend_from_slice(&(idx as u16).to_le_bytes());
        }
        (mesh.indices.len() * 2, COMPONENT_TYPE_UNSIGNED_SHORT)
    } else {
        for (i, &idx) in mesh.indices.iter().enumerate() {
            if i % 8192 == 0 && should_stop() {
                return Err("Cancelled".to_string());
            }
            bin_data.extend_from_slice(&idx.to_le_bytes());
        }
        (mesh.indices.len() * 4, COMPONENT_TYPE_UNSIGNED_INT)
    };
    pad_to_4(&mut bin_data);
    let idx_bv = buffer_views.len();
    buffer_views.push(json!({
        "buffer": 0,
        "byteOffset": idx_offset,
        "byteLength": idx_len,
        "target": TARGET_ELEMENT_ARRAY_BUFFER
    }));
    let idx_acc = accessors.len();
    accessors.push(json!({
        "bufferView": idx_bv,
        "byteOffset": 0,
        "componentType": comp_type,
        "count": mesh.indices.len(),
        "type": "SCALAR"
    }));

    // 5. Embedded Material & PNG Texture
    let mut materials = Vec::new();
    let mut textures = Vec::new();
    let mut images = Vec::new();
    let mut samplers = Vec::new();

    if let Some(mat) = material {
        if !mat.base_color_png.is_empty() {
            let img_offset = bin_data.len();
            let img_len = mat.base_color_png.len();
            bin_data.extend_from_slice(&mat.base_color_png);
            pad_to_4(&mut bin_data);

            let img_view_idx = buffer_views.len();
            buffer_views.push(json!({
                "buffer": 0,
                "byteOffset": img_offset,
                "byteLength": img_len
            }));

            images.push(json!({
                "bufferView": img_view_idx,
                "mimeType": "image/png"
            }));

            samplers.push(json!({
                "magFilter": 9729, // LINEAR
                "minFilter": 9987, // LINEAR_MIPMAP_LINEAR
                "wrapS": 10497,    // REPEAT
                "wrapT": 10497     // REPEAT
            }));

            textures.push(json!({
                "sampler": 0,
                "source": 0
            }));

            materials.push(json!({
                "name": "PbrBaseMaterial",
                "pbrMetallicRoughness": {
                    "baseColorTexture": { "index": 0 },
                    "baseColorFactor": mat.base_color_factor,
                    "metallicFactor": mat.metallic_factor,
                    "roughnessFactor": mat.roughness_factor
                },
                "doubleSided": false
            }));
        } else {
            materials.push(json!({
                "name": "PbrBaseMaterial",
                "pbrMetallicRoughness": {
                    "baseColorFactor": mat.base_color_factor,
                    "metallicFactor": mat.metallic_factor,
                    "roughnessFactor": mat.roughness_factor
                },
                "doubleSided": false
            }));
        }
    } else {
        // Fallback standard material if no texture provided
        materials.push(json!({
            "name": "DefaultMaterial",
            "pbrMetallicRoughness": {
                "baseColorFactor": [0.8, 0.8, 0.85, 1.0],
                "metallicFactor": 0.1,
                "roughnessFactor": 0.5
            },
            "doubleSided": false
        }));
    }

    // Assemble glTF JSON Object
    let mut attributes = json!({
        "POSITION": 0
    });
    if let Some(norm_idx) = normal_accessor_idx {
        attributes
            .as_object_mut()
            .unwrap()
            .insert("NORMAL".to_string(), json!(norm_idx));
    }
    if let Some(uv_idx) = uv_accessor_idx {
        attributes
            .as_object_mut()
            .unwrap()
            .insert("TEXCOORD_0".to_string(), json!(uv_idx));
    }

    let primitive = json!({
        "attributes": attributes,
        "indices": idx_acc,
        "material": 0,
        "mode": 4 // TRIANGLES
    });

    let mut gltf_json = json!({
        "asset": {
            "version": "2.0",
            "generator": "OxideSwarm Direct glTF 2.0 Binary Packager"
        },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "name": "GeneratedMeshNode", "mesh": 0 }],
        "meshes": [{
            "name": "GeneratedMesh",
            "primitives": [primitive]
        }],
        "accessors": accessors,
        "bufferViews": buffer_views,
        "materials": materials,
        "buffers": [{ "byteLength": bin_data.len() }]
    });

    if !textures.is_empty() {
        gltf_json
            .as_object_mut()
            .unwrap()
            .insert("textures".to_string(), json!(textures));
        gltf_json
            .as_object_mut()
            .unwrap()
            .insert("images".to_string(), json!(images));
        gltf_json
            .as_object_mut()
            .unwrap()
            .insert("samplers".to_string(), json!(samplers));
    }

    let mut json_bytes = serde_json::to_vec(&gltf_json)
        .map_err(|e| format!("Failed to serialize glTF JSON: {e}"))?;

    // Pad JSON Chunk with space characters (0x20) to a 4-byte boundary
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(0x20);
    }

    // Calculate Total Container Length:
    // 12 (Header) + 8 (Chunk 0 Header) + json_len + 8 (Chunk 1 Header) + bin_len
    let total_len = 12usize
        .checked_add(8)
        .and_then(|v| v.checked_add(json_bytes.len()))
        .and_then(|v| v.checked_add(8))
        .and_then(|v| v.checked_add(bin_data.len()))
        .ok_or_else(|| "GLB container total length overflows usize".to_string())?;
    let total_len_u32 = u32::try_from(total_len)
        .map_err(|_| "GLB container exceeds 4 GiB u32 header limit".to_string())?;
    let json_len_u32 = u32::try_from(json_bytes.len())
        .map_err(|_| "GLB JSON chunk exceeds u32 limit".to_string())?;
    let bin_len_u32 =
        u32::try_from(bin_data.len()).map_err(|_| "GLB BIN chunk exceeds u32 limit".to_string())?;

    let mut glb = Vec::with_capacity(total_len);

    // 1. Header (12 bytes)
    glb.extend_from_slice(&GLB_MAGIC.to_le_bytes());
    glb.extend_from_slice(&GLB_VERSION.to_le_bytes());
    glb.extend_from_slice(&total_len_u32.to_le_bytes());

    // 2. Chunk 0: JSON
    glb.extend_from_slice(&json_len_u32.to_le_bytes());
    glb.extend_from_slice(&CHUNK_TYPE_JSON.to_le_bytes());
    glb.extend_from_slice(&json_bytes);

    // 3. Chunk 1: BIN
    glb.extend_from_slice(&bin_len_u32.to_le_bytes());
    glb.extend_from_slice(&CHUNK_TYPE_BIN.to_le_bytes());
    glb.extend_from_slice(&bin_data);

    Ok(glb)
}

#[inline(always)]
#[allow(unknown_lints, clippy::manual_is_multiple_of)]
fn pad_to_4(buf: &mut Vec<u8>) {
    while buf.len() % 4 != 0 {
        buf.push(0);
    }
}

#[cfg(test)]
mod gltf_pack_hardening_tests {
    use super::*;

    fn unit_triangle() -> RawMesh {
        RawMesh::new(
            vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            vec![0, 1, 2],
        )
    }

    fn parse_glb_json(glb: &[u8]) -> serde_json::Value {
        assert!(glb.len() >= 20);
        let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let json_str = std::str::from_utf8(&glb[20..20 + json_len]).unwrap();
        serde_json::from_str(json_str).unwrap()
    }

    #[test]
    fn empty_material_png_still_emits_valid_material_zero() {
        let mesh = unit_triangle();
        let mat = BakedMaterial {
            base_color_png: Vec::new(),
            base_color_factor: [0.25, 0.5, 0.75, 1.0],
            metallic_factor: 0.2,
            roughness_factor: 0.8,
            ..BakedMaterial::default()
        };
        let glb = pack_glb(&mesh, Some(&mat)).expect("untextured BakedMaterial should pack");
        let gltf = parse_glb_json(&glb);
        let mats = gltf["materials"].as_array().expect("materials array");
        assert_eq!(mats.len(), 1, "material index 0 must exist in materials");
        assert!(gltf.get("textures").is_none());
        assert_eq!(
            mats[0]["pbrMetallicRoughness"]["baseColorFactor"],
            json!([0.25, 0.5, 0.75, 1.0])
        );
    }

    #[test]
    fn rejects_out_of_range_vertex_index() {
        let mesh = RawMesh::new(
            vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            vec![0, 1, 70_000],
        );
        let err = pack_glb(&mesh, None).expect_err("out-of-range index must be rejected");
        assert!(err.contains("out of range"), "unexpected err: {err}");
    }

    #[test]
    fn rejects_non_multiple_of_three_indices() {
        let mesh = RawMesh::new(
            vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            vec![0, 1],
        );
        let err = pack_glb(&mesh, None).expect_err("truncated triangle indices must fail");
        assert!(err.contains("multiple of 3"), "unexpected err: {err}");
    }

    #[test]
    fn rejects_mismatched_attribute_counts() {
        let mut mesh = unit_triangle();
        mesh.normals = vec![[0.0, 0.0, 1.0]];
        let err = pack_glb(&mesh, None).expect_err("mismatched normal count must fail");
        assert!(err.contains("normals"), "unexpected err: {err}");

        let mut mesh = unit_triangle();
        mesh.uvs = vec![[0.0, 0.0]];
        let err = pack_glb(&mesh, None).expect_err("mismatched uv count must fail");
        assert!(err.contains("uvs"), "unexpected err: {err}");
    }

    #[test]
    fn rejects_non_finite_geometry_and_material_factors() {
        let mesh = RawMesh::new(
            vec![[f32::NAN, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            vec![0, 1, 2],
        );
        let err = pack_glb(&mesh, None).expect_err("NaN position must fail");
        assert!(err.contains("non-finite"), "unexpected err: {err}");

        let mesh = unit_triangle();
        let mat = BakedMaterial {
            roughness_factor: f32::NAN,
            ..BakedMaterial::default()
        };
        let err = pack_glb(&mesh, Some(&mat)).expect_err("NaN roughness must fail");
        assert!(err.contains("non-finite"), "unexpected err: {err}");
    }
}
