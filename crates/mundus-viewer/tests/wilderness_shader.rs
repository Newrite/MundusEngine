//! Exercise the published Wilderness shader without opening an adapter or a window.
use std::{fs, path::Path};

use bevy::{
    asset::{AssetId, uuid::Uuid},
    shader::{Shader, ShaderCache, ShaderCacheSource, ShaderDefVal},
};
use wgpu::naga;

fn shader_sources(root: &Path, dir: &Path, package: &str, files: &mut Vec<(String, String)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            shader_sources(root, &path, package, files);
        } else if path.extension().is_some_and(|ext| ext == "wesl") {
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace(char::from(92), "/");
            files.push((
                format!("embedded://{package}/{relative}"),
                fs::read_to_string(path).unwrap(),
            ));
        }
    }
}

#[test]
fn wilderness_forward_shadow_and_motion_normals_compile_without_a_device() {
    let mut cache = ShaderCache::<String, ()>::new((), |_, source, _| match source {
        ShaderCacheSource::Wgsl(wgsl) => Ok(wgsl),
        _ => panic!("expected linked WGSL"),
    });
    let vendor = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor");
    let mut files = Vec::new();
    for package in ["bevy_render", "bevy_pbr", "bevy_wilderness", "bevy_grass"] {
        let root = vendor.join(package).join("src");
        shader_sources(&root, &root, package, &mut files);
    }
    let mut terrain = None;
    for (i, (path, text)) in files.into_iter().enumerate() {
        let id = AssetId::Uuid {
            uuid: Uuid::from_u128(i as u128 + 1),
        };
        if path == "embedded://bevy_wilderness/terrain.wesl" {
            terrain = Some(id);
        }
        cache.set_shader(id, Shader::from_wesl(text, path));
    }
    let base = [
        "WILDERNESS_STREAMED",
        "VERTEX_POSITIONS",
        "VERTEX_OUTPUT_INSTANCE_INDEX",
    ];
    let stages: &[(&str, &[&str], usize)] = &[
        (
            "forward",
            &["WILDERNESS_SHADE", "SHADOW_FILTER_METHOD_HARDWARE_2X2"],
            2,
        ),
        (
            "forward with far grass",
            &[
                "WILDERNESS_SHADE",
                "WILDERNESS_GRASS",
                "SHADOW_FILTER_METHOD_HARDWARE_2X2",
            ],
            2,
        ),
        (
            "shadow",
            &[
                "PREPASS_PIPELINE",
                "UNCLIPPED_DEPTH_ORTHO_EMULATION",
                "PREPASS_FRAGMENT",
            ],
            1,
        ),
        (
            "motion and normals",
            &[
                "PREPASS_PIPELINE",
                "PREPASS_FRAGMENT",
                "NORMAL_PREPASS",
                "NORMAL_PREPASS_OR_DEFERRED_PREPASS",
                "MOTION_VECTOR_PREPASS",
            ],
            1,
        ),
    ];
    for (pipeline, &(name, features, entries)) in stages.iter().enumerate() {
        let mut defs: Vec<ShaderDefVal> = base
            .into_iter()
            .chain(features.iter().copied())
            .map(Into::into)
            .collect();
        for (key, value) in [
            ("MATERIAL_BIND_GROUP", 3),
            ("PER_OBJECT_BUFFER_BATCH_SIZE", 64),
            ("MAX_DIRECTIONAL_LIGHTS", 10),
            ("MAX_RECT_LIGHTS", 10),
            ("MAX_CASCADES_PER_LIGHT", 4),
            ("SCREEN_SPACE_SPECULAR_TRANSMISSION_BLUR_TAPS", 4),
        ] {
            defs.push(ShaderDefVal::UInt(key.into(), value));
        }
        let source = cache
            .get(pipeline, terrain.unwrap(), &defs)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let module = naga::front::wgsl::parse_str(&source)
            .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(&source)));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .unwrap_or_else(|e| panic!("{name}: {}", e.emit_to_string(&source)));
        assert_eq!(module.entry_points.len(), entries, "{name}");
        if name == "forward with far grass" {
            for binding in [105, 106, 107] {
                assert!(
                    module.global_variables.iter().any(|(_, var)| var
                        .binding
                        .is_some_and(|b| b.group == 3 && b.binding == binding)),
                    "far grass lacks material binding {binding}",
                );
            }
        }
    }
}
