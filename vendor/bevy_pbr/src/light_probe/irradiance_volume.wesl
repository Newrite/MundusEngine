import package::light_probe::{light_probe_iterator_new, light_probe_iterator_next};
import package::render::mesh_view_bindings::{
    irradiance_volumes,
    irradiance_volume,
    irradiance_volume_sampler,
    light_probes,
};
import package::render::clustered_forward::ClusterableObjectIndexRanges;

@if(LIGHTMAP) import package::render::mesh_view_types::LIGHT_PROBE_FLAG_AFFECTS_LIGHTMAPPED_MESH_DIFFUSE;

// Matches RenderLightProbeFlags::IRRADIANCE_VOLUME_COVERAGE.
const LIGHT_PROBE_FLAG_IRRADIANCE_VOLUME_COVERAGE = 4u;
const LIGHT_PROBE_FLAG_IRRADIANCE_VOLUME_INACTIVE = 8u;

@if(IRRADIANCE_VOLUMES_ARE_USABLE)

/// See:
/// https://advances.realtimerendering.com/s2006/Mitchell-ShadingInValvesSourceEngine.pdf
/// Slide 28, "Ambient Cube Basis"
fn sample_irradiance_volumes(
    world_position: vec3<f32>,
    N: vec3<f32>,
    clusterable_object_index_ranges: ptr<function, ClusterableObjectIndexRanges>,
) -> vec4<f32> {
    // Find all irradiance volumes that contain the fragment. We're going to
    // accumulate all the irradiance from them in a weighted sum.
    var iterator = light_probe_iterator_new(
        world_position,
        /*is_irradiance_volume=*/ true,
        clusterable_object_index_ranges,
    );

    var baked_weight = 0.0;
    var baked_rgb = vec3(0.0);
    var runtime_weight = 0.0;
    var runtime = vec4(0.0);

    while (true) {
        var query_result = light_probe_iterator_next(&iterator);

        // If there was no irradiance volume found, we're done.
        if (query_result.texture_index < 0) {
            break;
        }
        if ((query_result.flags & LIGHT_PROBE_FLAG_IRRADIANCE_VOLUME_INACTIVE) != 0u) {
            continue;
        }

        // If we're lightmapped, and the irradiance volume contributes no diffuse
        // light, then bail out.
        @if(LIGHTMAP)
        if ((query_result.flags & LIGHT_PROBE_FLAG_AFFECTS_LIGHTMAPPED_MESH_DIFFUSE) == 0u) {
            continue;
        }

        @if(MULTIPLE_LIGHT_PROBES_IN_ARRAY)
        let irradiance_volume_texture = irradiance_volumes[query_result.texture_index];
        @else
        let irradiance_volume_texture = irradiance_volume;

        let atlas_resolution = vec3<f32>(textureDimensions(irradiance_volume_texture));
        let resolution = vec3<f32>(textureDimensions(irradiance_volume_texture) / vec3(1u, 2u, 3u));

        // Make sure to clamp to the edges to avoid texture bleed.
        var unit_pos = (query_result.light_from_world * vec4(world_position, 1.0f)).xyz;
        let stp = clamp((unit_pos + 0.5) * resolution, vec3(0.5f), resolution - vec3(0.5f));
        let uvw = stp / atlas_resolution;

        // The bottom half of each cube slice is the negative part, so choose it if applicable on each
        // slice.
        let neg_offset = select(vec3(0.0f), vec3(0.5f), N < vec3(0.0f));

        let uvw_x = uvw + vec3(0.0f, neg_offset.x, 0.0f);
        let uvw_y = uvw + vec3(0.0f, neg_offset.y, 1.0f / 3.0f);
        let uvw_z = uvw + vec3(0.0f, neg_offset.z, 2.0f / 3.0f);

        let x = textureSampleLevel(irradiance_volume_texture, irradiance_volume_sampler, uvw_x, 0.0);
        let y = textureSampleLevel(irradiance_volume_texture, irradiance_volume_sampler, uvw_y, 0.0);
        let z = textureSampleLevel(irradiance_volume_texture, irradiance_volume_sampler, uvw_z, 0.0);

        // Use Valve's formula to sample.
        let NN = N * N;
        let sample = x * NN.x + y * NN.y + z * NN.z;
        let rgb = sample.rgb * query_result.intensity * query_result.weight;
        if ((query_result.flags & LIGHT_PROBE_FLAG_IRRADIANCE_VOLUME_COVERAGE) != 0u) {
            // A runtime producer can retire its entire signed floating-point
            // atlas after binding but before raster. Exclude that producer's
            // weight too. Valid premultiplied samples have coverage in [0,1].
            if (x.a < 0.0) {
                continue;
            }
            runtime += vec4(rgb, sample.a * query_result.weight);
            runtime_weight += query_result.weight;
        } else {
            baked_rgb += rgb;
            baked_weight += query_result.weight;
        }
    }

    // Preserve boundary falloff of runtime volumes and normalize overlapping
    // ones. A baked volume supplies the fallback wherever it contains the point.
    runtime /= max(1.0, runtime_weight);
    let coverage = saturate(runtime.a);
    if (baked_weight > 0.0) {
        return vec4(runtime.rgb + (1.0 - coverage) * (baked_rgb / baked_weight), 1.0);
    }
    return vec4(runtime.rgb, coverage);
}

@if(IRRADIANCE_VOLUMES_ARE_USABLE)
fn irradiance_volume_light(
    world_position: vec3<f32>,
    N: vec3<f32>,
    clusterable_object_index_ranges: ptr<function, ClusterableObjectIndexRanges>,
) -> vec3<f32> {
    return sample_irradiance_volumes(world_position, N, clusterable_object_index_ranges).rgb;
}
