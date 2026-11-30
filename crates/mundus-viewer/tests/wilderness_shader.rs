//! Exercise renderer shaders without opening a device or a window.
use std::{collections::HashMap, fs, path::Path};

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

fn shaders() -> (ShaderCache<String, ()>, HashMap<String, AssetId<Shader>>) {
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
    let mut ids = HashMap::new();
    for (i, (path, text)) in files.into_iter().enumerate() {
        let id = AssetId::Uuid {
            uuid: Uuid::from_u128(i as u128 + 1),
        };
        ids.insert(path.clone(), id);
        cache.set_shader(id, Shader::from_wesl(text, path));
    }
    (cache, ids)
}

fn validate(label: &str, source: &str) -> naga::Module {
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|e| panic!("{label}: {}", e.emit_to_string(source)));
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .unwrap_or_else(|e| panic!("{label}: {}", e.emit_to_string(source)));
    module
}

#[test]
fn atmosphere_diffuse_sh_stages_link_and_validate_without_a_device() {
    let (mut cache, ids) = shaders();
    let id = ids["embedded://bevy_pbr/light_probe/diffuse_sh.wesl"];
    let source = cache.get(0, id, &[]).expect("linked atmosphere diffuse SH");
    let module = validate("atmosphere diffuse SH", &source);
    assert_eq!(module.entry_points.len(), 3);
    for (name, size) in [
        ("project", [64, 1, 1]),
        ("reduce", [64, 1, 1]),
        ("reconstruct", [8, 8, 1]),
    ] {
        let stage = module
            .entry_points
            .iter()
            .find(|ep| ep.name == name)
            .unwrap();
        assert_eq!(stage.stage, naga::ShaderStage::Compute);
        assert_eq!(stage.workgroup_size, size);
    }
}

#[test]
fn morph_motion_prepass_composes_for_storage_and_uniform_history() {
    let (mut cache, ids) = shaders();
    let id = ids["embedded://bevy_pbr/prepass/prepass.wesl"];
    for (pipeline, uniform) in [false, true].into_iter().enumerate() {
        let label = if uniform { "uniform" } else { "storage" };
        let mut defs: Vec<_> = [
            "MORPH_TARGETS",
            "HAS_PREVIOUS_MORPH",
            "MOTION_VECTOR_PREPASS",
            "MOTION_VECTOR_PREPASS_OR_DEFERRED_PREPASS",
            "PREPASS_FRAGMENT",
        ]
        .into_iter()
        .map(ShaderDefVal::from)
        .collect();
        if uniform {
            defs.extend([
                "SKINS_USE_UNIFORM_BUFFERS".into(),
                ShaderDefVal::UInt("PER_OBJECT_BUFFER_BATCH_SIZE".into(), 64),
            ]);
        }
        let source = cache
            .get(pipeline, id, &defs)
            .unwrap_or_else(|error| panic!("{label} morph prepass: {error}"));
        let module = validate(label, &source);
        assert_eq!(module.entry_points.len(), 2);
        let morph_binding = |slot| {
            module.global_variables.iter().find_map(|(_, variable)| {
                let binding = variable.binding.as_ref()?;
                (binding.group == 2 && binding.binding == slot).then_some(variable.space)
            })
        };
        let weight_space = if uniform {
            naga::AddressSpace::Uniform
        } else {
            naga::AddressSpace::Storage {
                access: naga::StorageAccess::LOAD,
            }
        };
        assert_eq!(morph_binding(2), Some(weight_space));
        assert_eq!(morph_binding(7), Some(weight_space));
        assert_eq!(morph_binding(8), (!uniform).then_some(weight_space));
    }
}

#[test]
fn static_gpu_scene_cull_links_with_compact_dispatch_and_optional_statistics() {
    let (mut cache, ids) = shaders();
    let id = ids["embedded://bevy_pbr/render/mesh/deferred_static/static_gpu_scene.wesl"];
    for (pipeline, statistics) in [false, true].into_iter().enumerate() {
        let defs: Vec<ShaderDefVal> = statistics
            .then(|| "STATIC_SCENE_STATISTICS".into())
            .into_iter()
            .collect();
        let source = cache
            .get(pipeline, id, &defs)
            .expect("linked static culling shader");
        let module = validate("static GPU scene culling", &source);
        let [entry] = module.entry_points.as_slice() else {
            panic!("expected one cull dispatch");
        };
        assert_eq!(entry.name, "cull");
        assert_eq!(entry.stage, naga::ShaderStage::Compute);
        assert_eq!(entry.workgroup_size, [64, 1, 1]);
        let counts = module
            .global_variables
            .iter()
            .find_map(|(_, variable)| {
                let binding = variable.binding.as_ref()?;
                (binding.group == 0 && binding.binding == 4).then_some(variable.ty)
            })
            .expect("expected the counts and active job storage binding");
        let naga::TypeInner::Struct { members, .. } = &module.types[counts].inner else {
            panic!("expected a count header and active job slots");
        };
        let active = members.last().expect("expected the active job slots");
        assert_eq!(active.offset, 20);
        assert!(matches!(
            &module.types[active.ty].inner,
            naga::TypeInner::Array {
                size: naga::ArraySize::Dynamic,
                stride: 4,
                ..
            }
        ));
    }
}

fn terrain_material_shader_constants() -> impl Iterator<Item = ShaderDefVal> {
    [
        ("MATERIAL_BIND_GROUP", 3),
        ("PER_OBJECT_BUFFER_BATCH_SIZE", 64),
        ("MAX_DIRECTIONAL_LIGHTS", 10),
        ("MAX_RECT_LIGHTS", 10),
        ("MAX_CASCADES_PER_LIGHT", 4),
        ("SCREEN_SPACE_SPECULAR_TRANSMISSION_BLUR_TAPS", 4),
    ]
    .into_iter()
    .map(|(key, value)| ShaderDefVal::UInt(key.into(), value))
}

#[test]
fn wilderness_clipmap_and_near_overlay_link_the_same_biplanar_math() {
    let (mut cache, ids) = shaders();
    let overlay_defs: Vec<_> = [
        "WILDERNESS_SHADE",
        "VERTEX_POSITIONS",
        "VERTEX_OUTPUT_INSTANCE_INDEX",
        "SHADOW_FILTER_METHOD_HARDWARE_2X2",
    ]
    .into_iter()
    .map(ShaderDefVal::from)
    .chain(terrain_material_shader_constants())
    .collect();
    for (pipeline, (shader, defs)) in [
        ("vt_composite.wesl", &[] as &[ShaderDefVal]),
        ("terrain.wesl", overlay_defs.as_slice()),
    ]
    .into_iter()
    .enumerate()
    {
        let id = ids[&format!("embedded://bevy_wilderness/{shader}")];
        let source = cache
            .get(pipeline, id, defs)
            .unwrap_or_else(|error| panic!("{shader}: {error}"));
        let module = validate(shader, &source);
        assert_eq!(module.entry_points.len(), 2);
        for name in ["projection_basis", "projection_weights", "whiteout"] {
            assert!(module.functions.iter().any(|(_, function)| {
                function
                    .name
                    .as_deref()
                    .is_some_and(|symbol| symbol.ends_with(name))
            }));
        }
    }
}

#[test]
fn wilderness_forward_shadow_and_motion_normals_compile_without_a_device() {
    let (mut cache, ids) = shaders();
    let terrain = ids["embedded://bevy_wilderness/terrain.wesl"];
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
        let defs: Vec<ShaderDefVal> = base
            .into_iter()
            .chain(features.iter().copied())
            .map(Into::into)
            .chain(terrain_material_shader_constants())
            .collect();
        let source = cache
            .get(pipeline, terrain, &defs)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let module = validate(name, &source);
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

#[test]
fn grass_compute_and_draw_passes_use_the_same_instance_stride() {
    let (mut cache, ids) = shaders();
    let base = [
        "MESH_PIPELINE",
        "VERTEX_OUTPUT_INSTANCE_INDEX",
        "VIEW_PROJECTION_PERSPECTIVE",
        "SHADOW_FILTER_METHOD_HARDWARE_2X2",
        "GRASS_SHAPE",
        "GRASS_VARIATION",
        "GRASS_SHEEN",
        "GRASS_GROUND_TINT",
    ];
    let stages: &[(&str, &[&str], &[&str])] = &[
        (
            "generate",
            &[],
            &["cull", "size_dispatch", "generate", "write_draw_args"],
        ),
        (
            "grass",
            &["DEPTH_PREPASS", "GRASS_TOON"],
            &["vertex", "fragment"],
        ),
        (
            "grass_prepass",
            &["PREPASS_PIPELINE", "DEPTH_PREPASS"],
            &["vertex"],
        ),
        (
            "grass_prepass",
            &[
                "PREPASS_PIPELINE",
                "NORMAL_PREPASS",
                "NORMAL_PREPASS_OR_DEFERRED_PREPASS",
                "MOTION_VECTOR_PREPASS",
                "MOTION_VECTOR_PREPASS_OR_DEFERRED_PREPASS",
                "PREPASS_FRAGMENT",
            ],
            &["vertex", "fragment"],
        ),
        (
            "grass_prepass",
            &[
                "PREPASS_PIPELINE",
                "DEFERRED_PREPASS",
                "NORMAL_PREPASS_OR_DEFERRED_PREPASS",
                "MOTION_VECTOR_PREPASS_OR_DEFERRED_PREPASS",
                "PREPASS_FRAGMENT",
            ],
            &["vertex", "fragment"],
        ),
        ("grass_shadow", &[], &["vertex"]),
    ];
    for (pipeline, &(shader, features, entries)) in stages.iter().enumerate() {
        let mut defs: Vec<ShaderDefVal> = base
            .into_iter()
            .chain(features.iter().copied())
            .map(Into::into)
            .collect();
        for (key, value) in [
            ("MATERIAL_BIND_GROUP", 3),
            ("MAX_DIRECTIONAL_LIGHTS", 10),
            ("MAX_RECT_LIGHTS", 10),
            ("MAX_CASCADES_PER_LIGHT", 4),
        ] {
            defs.push(ShaderDefVal::UInt(key.into(), value));
        }
        defs.push(ShaderDefVal::Int(
            "SCREEN_SPACE_SPECULAR_TRANSMISSION_BLUR_TAPS".into(),
            4,
        ));
        let name = format!("embedded://bevy_grass/shaders/{shader}.wesl");
        let source = cache
            .get(pipeline, ids[&name], &defs)
            .unwrap_or_else(|e| panic!("{shader} {features:?}: {e}"));
        let module = validate(shader, &source);
        assert!(
            entries
                .iter()
                .all(|name| module.entry_points.iter().any(|ep| ep.name == *name)),
            "{shader}: missing expected entry points {entries:?}",
        );
        let stride = module.types.iter().find_map(|(_, ty)| {
            let naga::TypeInner::Array { base, stride, .. } = ty.inner else {
                return None;
            };
            module.types[base]
                .name
                .as_deref()
                .is_some_and(|name| name.ends_with("PackedBlade"))
                .then_some(stride)
        });
        assert_eq!(stride, Some(20), "{shader}: grass instance stride");
    }
}
