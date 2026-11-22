import package::render::mesh_view_bindings::{clustered_lights, directional_shadow_textures, lights};
import package::render::mesh_view_types::{
    POINT_LIGHT_FLAGS_SHADOWS_ENABLED_BIT,
    POINT_LIGHT_FLAGS_SPOT_LIGHT_BIT,
    POINT_LIGHT_FLAGS_SPOT_LIGHT_Y_NEGATIVE,
    POINT_LIGHT_FLAGS_VOLUMETRIC_BIT,
};
import package::render::pbr_lighting::getDistanceAttenuation;
import package::render::shadow_sampling::sample_shadow_map_hardware;
import bevy_render::maths::orthonormalize;

struct SpotIncident {
    direction: vec3<f32>,
    radiance: vec3<f32>,
}

fn spot_shadow_slice(light_index: u32) -> i32 {
    if (light_index == 0xffffffffu) {
        return -1;
    }
    let light = &clustered_lights.data[light_index];
    let flags = (*light).flags;
    let required = POINT_LIGHT_FLAGS_SPOT_LIGHT_BIT | POINT_LIGHT_FLAGS_SHADOWS_ENABLED_BIT |
        POINT_LIGHT_FLAGS_VOLUMETRIC_BIT;
    if ((flags & required) != required) {
        return -1;
    }
    let slice = i32(light_index) + lights.spot_light_shadowmap_offset;
    @if(NO_ARRAY_TEXTURES_SUPPORT)
    return select(-1, slice, slice == 0);
    @else
    return select(-1, slice, slice >= 0 && slice < i32(textureNumLayers(directional_shadow_textures)));
    }

fn sample_spot(light_index: u32, shadow_slice: i32, sample_world: vec3<f32>) -> SpotIncident {
    var result: SpotIncident;
    let light = &clustered_lights.data[light_index];
    let flags = (*light).flags;
    let to_light = (*light).position_radius.xyz - sample_world;
    let distance_sq = dot(to_light, to_light);
    let inverse_range_sq = (*light).color_inverse_square_range.w;
    if (distance_sq <= 0.0 || distance_sq * inverse_range_sq >= 1.0) {
        return result;
    }
    let direction = to_light * inverseSqrt(distance_sq);
    let spot_xz = (*light).light_custom_data.xy;
    let sign_y = select(1.0, -1.0, (flags & POINT_LIGHT_FLAGS_SPOT_LIGHT_Y_NEGATIVE) != 0u);
    let spot_y = sign_y * sqrt(max(0.0, 1.0 - dot(spot_xz, spot_xz)));
    let spot_forward = vec3(spot_xz.x, spot_y, spot_xz.y);
    let cone = clamp(dot(-spot_forward, direction) * (*light).light_custom_data.z +
        (*light).light_custom_data.w, 0.0, 1.0);
    if (cone == 0.0) {
        return result;
    }

    // Use the actual per-light near plane and the shared spot shadow slice.
    // A scatter sample has no receiver surface normal.
    let light_from_sample = -to_light + (*light).shadow_depth_bias * direction;
    let shadow_position = light_from_sample * orthonormalize(-spot_forward);
    let depth = -shadow_position.z;
    if (depth < (*light).shadow_map_near_z) {
        return result;
    }
    let ndc = shadow_position.xy / (depth * (*light).spot_light_tan_angle);
    if (any(abs(ndc) > vec2(1.0))) {
        return result;
    }
    let shadow_uv = ndc * vec2(0.5, -0.5) + vec2(0.5);
    let visibility = sample_shadow_map_hardware(shadow_uv, (*light).shadow_map_near_z / depth, shadow_slice);
    let attenuation = getDistanceAttenuation(distance_sq, inverse_range_sq) * cone * cone;
    result.direction = direction;
    result.radiance = (*light).color_inverse_square_range.rgb * (attenuation * visibility);
    return result;
}
