import package::render::mesh_types::Mesh;

struct RowBindingUpdate {
    first_row: u32,
    row_count: u32,
    metadata_index: u32,
    material_slot: u32,
}

struct Dispatch {
    first_update: u32,
}

@group(0) @binding(0) var<storage, read_write> models: array<Mesh>;
@group(0) @binding(1) var<storage, read> updates: array<RowBindingUpdate>;
var<immediate> dispatch: Dispatch;

@compute @workgroup_size(64)
fn update_bindings(
    @builtin(workgroup_id) group: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
) {
    let update = updates[dispatch.first_update + group.x];
    for (var offset = lane; offset < update.row_count; offset += 64u) {
        let row = update.first_row + offset;
        models[row].metadata_index = update.metadata_index;
        let lightmap_slot = models[row].material_and_lightmap_bind_group_slot & 0xffff0000u;
        models[row].material_and_lightmap_bind_group_slot = lightmap_slot | (update.material_slot & 0xffffu);
    }
}
