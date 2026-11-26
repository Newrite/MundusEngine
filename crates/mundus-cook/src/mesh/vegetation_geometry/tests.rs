use glam::{DVec2, Vec3};
use mundus_world::{Bounds, MeshGeometry, MeshVertex};

use super::{FoliageTexture, coverage, trim};

#[test]
fn trim_retains_the_mask_and_vertex_layout() {
    let source = quad();
    let mut rgba = vec![0; 64 * 64 * 4];
    for y in 23..41 {
        for x in 18..46 {
            if x <= 24 || x >= 40 || !(30..34).contains(&y) {
                rgba[(y * 64 + x) * 4..][..4].copy_from_slice(&[44, 105, 46, 255]);
            }
        }
    }
    let texture = FoliageTexture {
        width: 64,
        height: 64,
        rgba: &rgba,
    };
    let geometry = trim(&source, &texture, 0.5, true)
        .unwrap()
        .expect("trimmed shell");
    geometry
        .validate(&Bounds {
            min: [0.0; 3],
            max: [1.0; 3],
        })
        .unwrap();
    assert_eq!(geometry.tangents.len(), geometry.vertices.len());
    assert!(
        geometry
            .vertices
            .iter()
            .all(|v| v.position[1] > 0.2 && v.position[1] < 0.8)
    );
    assert!(!texture.visible(DVec2::splat(0.5), 0.5));
    let compared = coverage::compare(
        &source,
        &geometry,
        coverage::Mask {
            texture: &texture,
            cutoff: 0.5,
        },
        true,
    );
    assert!(compared.mean_iou > 0.99);
    assert!(compared.candidate_area < compared.reference_area * 0.4);
}

#[test]
fn filled_cards_keep_their_authored_geometry() {
    let rgba = [255; 4];
    let texture = FoliageTexture {
        width: 1,
        height: 1,
        rgba: &rgba,
    };
    assert!(trim(&quad(), &texture, 0.5, false).unwrap().is_none());
}

fn quad() -> MeshGeometry {
    let vertices = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]
        .into_iter()
        .map(|uv| MeshVertex {
            position: [uv[0], uv[1], 0.0],
            normal: Vec3::Z.to_array(),
            uv,
        })
        .collect();
    MeshGeometry {
        vertices,
        indices: vec![0, 1, 2, 0, 2, 3],
        tangents: Vec::new(),
        skin: None,
    }
}
