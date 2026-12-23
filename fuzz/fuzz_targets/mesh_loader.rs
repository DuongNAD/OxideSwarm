//! The AutoRig mesh loader: the GLB or OBJ bytes of a task's `input_mesh`.

#![no_main]

use libfuzzer_sys::fuzz_target;
use rusty_grid_worker::autorig::{detect_mesh_format, load_mesh_from_bytes, MeshFormat};

fuzz_target!(|data: &[u8]| {
    let format = detect_mesh_format(data);
    if format == Ok(MeshFormat::Glb) {
        assert!(data.starts_with(b"glTF"));
    }
    let Ok(mesh) = load_mesh_from_bytes(data) else {
        return;
    };
    assert!(matches!(format, Ok(MeshFormat::Glb | MeshFormat::Obj)));

    // Memory stays in proportion to the input.
    let n = mesh.positions.len();
    assert!(n <= data.len(), "{n} vertices of {} bytes", data.len());
    assert!(mesh.indices.len() <= 3 * data.len());

    // Whole triangles over vertices that exist.
    assert_eq!(mesh.indices.len() % 3, 0);
    assert!(mesh.indices.iter().all(|&i| (i as usize) < n));

    assert!(mesh.positions.iter().flatten().all(|v| v.is_finite()));
    assert!(mesh.normals.is_empty() || mesh.normals.len() == n);
    assert!(mesh.normals.iter().flatten().all(|v| v.is_finite()));
    assert!(mesh.uvs.is_empty() || mesh.uvs.len() == n);
    assert!(mesh.uvs.iter().flatten().all(|v| v.is_finite()));
});
