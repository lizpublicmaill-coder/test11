@group(0) @binding(0) var input_tex: texture_2d<f32>;
@group(0) @binding(1) var output_tex: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(2) var<uniform> params: vec4<f32>; // intensity, unused, unused, unused

@compute @workgroup_size(16, 16)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dims = textureDimensions(input_tex);
    if (gid.x >= dims.x || gid.y >= dims.y) { return; }
    
    let uv = vec2<f32>(f32(gid.x), f32(gid.y)) / vec2<f32>(dims);
    let offset = (uv - vec2<f32>(0.5)) * params.x;
    
    let r = textureSampleLevel(input_tex, nearestSampler, uv + offset, 0.0).r;
    let g = textureSampleLevel(input_tex, nearestSampler, uv, 0.0).g;
    let b = textureSampleLevel(input_tex, nearestSampler, uv - offset, 0.0).b;
    
    textureStore(output_tex, vec2<i32>(gid.xy), vec4<f32>(r, g, b, 1.0));
}

var nearestSampler: sampler;