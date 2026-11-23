import bevy_pbr::render::{
  pbr_types,
  pbr_functions::alpha_discard,
  pbr_fragment::pbr_input_from_standard_material,
};

@if(PREPASS_PIPELINE)
import bevy_pbr::{
  prepass::io::{VertexOutput, FragmentOutput},
  deferred::functions::deferred_output,
};
@else
import bevy_pbr::render::{
  forward_io::{VertexOutput, FragmentOutput},
  pbr_functions::{apply_pbr_lighting, main_pass_post_lighting_processing},
  pbr_types::STANDARD_MATERIAL_FLAGS_UNLIT_BIT,
};

@if(DEPTH_PREPASS && !PREPASS_PIPELINE && !WEBGL2)
import bevy_pbr::{
  prepass::utils::prepass_depth,
  render::view_transformations::{frag_coord_to_ndc, position_ndc_to_view, position_world_to_view},
};

@if(VISIBILITY_RANGE_DITHER)
import bevy_pbr::render::pbr_functions::visibility_range_dither;

@if(MESHLET_MESH_MATERIAL_PASS)
import bevy_pbr::meshlet::visibility_buffer_resolve::resolve_vertex_output;

@if(MATERIAL_OIT_ENABLED)
import bevy_core_pipeline::oit::draw::oit_draw;

import package::shaders::water_bindings;
import package::shaders::water_functions as water_fn;
@if(WATER_SCREEN_REFLECTION && !PREPASS_PIPELINE)
import package::shaders::water_reflection::reflected_radiance;

@if(PLANAR_TAP_RECEIPT)
import package::shaders::water_reflection::{
  PlanarTapOutput, start_planar_tap_receipt, finish_planar_tap_receipt,
};
@if(PLANAR_TAP_RECEIPT) alias WaterFragmentOutput = PlanarTapOutput;
@if(!PLANAR_TAP_RECEIPT) alias WaterFragmentOutput = FragmentOutput;

@if(SUN_FOG_WATER && AUTHORED_WATER_SURFACE && !PREPASS_PIPELINE)
import bevy_pbr::render::mesh_view_bindings::{sun_fog_water_prefix, view};

@fragment
fn fragment(
@if(MESHLET_MESH_MATERIAL_PASS)
  @builtin(position) frag_coord: vec4<f32>,
@if(!MESHLET_MESH_MATERIAL_PASS)
  p_in: VertexOutput,
@if(!MESHLET_MESH_MATERIAL_PASS)
  @builtin(front_facing) is_front: bool,
) -> WaterFragmentOutput {
@if(MESHLET_MESH_MATERIAL_PASS)
  let p_in = resolve_vertex_output(frag_coord);
@if(MESHLET_MESH_MATERIAL_PASS)
  let is_front = true;

  var in = p_in;
  var world_position: vec4<f32> = in.world_position;
@if(VERTEX_UVS_A)
  let w_pos = water_fn::uv_to_coord(in.uv);
  // Meshes without UVs: wave coords are world-space XZ (same as the water tiles).
@else
  let w_pos = world_position.xz;
  // Calculate normal.
  let height = water_fn::get_wave_height(w_pos);
@if(AUTHORED_WATER_SURFACE) {
  // Perturb the authored normal by the wave height gradient on the surface.
  let normal = normalize(in.world_normal);
  let position_dx = dpdx(world_position.xyz);
  let position_dy = dpdy(world_position.xyz);
  let x = cross(position_dy, normal);
  let y = cross(normal, position_dx);
  let determinant = dot(position_dx, x);
  let gradient = dpdx(height) * x + dpdy(height) * y;
  let perturbed = abs(determinant) * normal - sign(determinant) * gradient;
  if dot(perturbed, perturbed) > 0.0 {
    in.world_normal = normalize(perturbed);
  }
}
@else if constants::QUALITY > 2 {
    let delta = 0.5;
    let height_dx = water_fn::get_wave_height(w_pos + vec2<f32>(delta, 0.0));
    let height_dz = water_fn::get_wave_height(w_pos + vec2<f32>(0.0, delta));
    in.world_normal = normalize(vec3<f32>(height - height_dx, delta, height - height_dz));
  } else {
    let pos = world_position.xyz + (in.world_normal * height);
    let pos_dx = dpdx(pos);
    let pos_dy = dpdy(pos);
    in.world_normal = normalize(cross(pos_dy, pos_dx));
  }

  // If we're in the crossfade section of a visibility range, conditionally
  // discard the fragment according to the visibility pattern.
@if(VISIBILITY_RANGE_DITHER)
  visibility_range_dither(in.position, in.visibility_range_dither);

  // generate a PbrInput struct from the StandardMaterial bindings
  var pbr_input = pbr_input_from_standard_material(in, is_front);

  let deep_color = water_bindings::material.deep_color;
  var water_color = deep_color;
@if(DEPTH_PREPASS && !PREPASS_PIPELINE && !WEBGL2) {
  let water_clarity = water_bindings::material.clarity;
  let shallow_color = water_bindings::material.shallow_color;
  let edge_scale = water_bindings::material.edge_scale;
  let edge_color = water_bindings::material.edge_color;

  let depth = prepass_depth(in.position, 0u);
  if depth > 0.0 {
    // Oblique near planes make view depth depend on the pixel's X and Y.
    let ndc = frag_coord_to_ndc(in.position);
    let z_depth = position_ndc_to_view(vec3(ndc.xy, depth)).z;
    let z_fragment = position_world_to_view(world_position.xyz).z;
    let depth_diff = max(0.0, z_fragment - z_depth);
    let beers_law = exp(-depth_diff * water_clarity);
    let depth_color = vec4<f32>(mix(deep_color.xyz, shallow_color.xyz, beers_law), 1.0 - beers_law);
    water_color = mix(edge_color, depth_color, smoothstep(0.0, edge_scale, depth_diff));
  }
}
  pbr_input.material.base_color *= water_color;

  // alpha discard
  pbr_input.material.base_color = alpha_discard(
    pbr_input.material.flags,
    pbr_input.material.alpha_cutoff,
    pbr_input.material.base_color
  );

@if(PLANAR_TAP_RECEIPT) {
  start_planar_tap_receipt();
  if (pbr_input.material.flags & STANDARD_MATERIAL_FLAGS_UNLIT_BIT) == 0u {
    let _radiance = reflected_radiance(pbr_input.world_position.xyz, pbr_input.N,
      pbr_input.V, pbr_input.material.perceptual_roughness);
  }
  return finish_planar_tap_receipt();
}
@else {
  // write the gbuffer, lighting pass id, and optionally normal and motion_vector textures
@if(PREPASS_PIPELINE)
  let out = deferred_output(in, pbr_input);
  // in forward mode, we calculate the lit color immediately, and then apply some post-lighting effects here.
  // in deferred mode the lit color and these effects will be calculated in the deferred lighting shader
@if(!PREPASS_PIPELINE)
  var out: FragmentOutput;
@if(!PREPASS_PIPELINE)
  if (pbr_input.material.flags & STANDARD_MATERIAL_FLAGS_UNLIT_BIT) == 0u {
    @if(WATER_SCREEN_REFLECTION)
    pbr_input.screen_radiance = reflected_radiance(pbr_input.world_position.xyz, pbr_input.N, pbr_input.V, pbr_input.material.perceptual_roughness);
    out.color = apply_pbr_lighting(pbr_input);
  } else {
    out.color = pbr_input.material.base_color;
  }

@if(SUN_FOG_WATER && AUTHORED_WATER_SURFACE && !PREPASS_PIPELINE) {
  // The opaque view already contains its own fog. Fog the water source
  // radiance to its surface before applying the material's ordinary alpha.
  let local_pixel = vec2<i32>(in.position.xy - view.main_pass_viewport.xy);
  let full_extent = vec2<u32>(view.main_pass_viewport.zw);
  let half_extent = (full_extent + vec2(1u)) / 2u;
  // Tiny views with the same half and quarter extent have one tile in each axis.
  let tile_width = select(4, 2, all(textureDimensions(sun_fog_water_prefix) == half_extent));
  let prefix = textureLoad(sun_fog_water_prefix, local_pixel / tile_width, 0);
  if (prefix.a >= 1.0) {
    out.color = vec4(prefix.rgb + (prefix.a - 1.0) * out.color.rgb, out.color.a);
  }
}

  // apply in-shader post processing (fog, alpha-premultiply, and also tonemapping, debanding if the camera is non-hdr)
  // note this does not include fullscreen postprocessing effects like bloom.
@if(!PREPASS_PIPELINE)
  out.color = main_pass_post_lighting_processing(pbr_input, out.color);

@if(MATERIAL_OIT_ENABLED) {
  let alpha_mode = pbr_input.material.flags & pbr_types::STANDARD_MATERIAL_FLAGS_ALPHA_MODE_RESERVED_BITS;
  if alpha_mode == pbr_types::STANDARD_MATERIAL_FLAGS_ALPHA_MODE_BLEND {
    // The fragments will only be drawn during the oit resolve pass.
    oit_draw(in.position, vec4(out.color.rgb * out.color.a, out.color.a));
    discard;
  }
  // Both `Premultiplied` and `Add` colors are premultiplied in `premultiply_alpha()`
  if alpha_mode == pbr_types::STANDARD_MATERIAL_FLAGS_ALPHA_MODE_PREMULTIPLIED
    || alpha_mode == pbr_types::STANDARD_MATERIAL_FLAGS_ALPHA_MODE_ADD {
    // The fragments will only be drawn during the oit resolve pass.
    oit_draw(in.position, out.color);
    discard;
  }
}

  return out;
}
}
