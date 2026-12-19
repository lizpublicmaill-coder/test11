@group(0) @binding(0) var input_tex: texture_2d<f32>;
@group(0) @binding(1) var output_tex: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(2) var<uniform> params: vec4<f32>; // radius, unused, unused, unused

@compute @workgroup_size(16, 16)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dims = textureDimensions(input_tex);
    if (gid.x >= dims.x || gid.y >= dims.y) { return; }
    
    let radius = i32(params.x);
    var sum = vec4<f32>(0.0);
    var count = 0.0;
    
    for (var x = -radius; x <= radius; x++) {
        for (var y = -radius; y <= radius; y++) {
            let coord = vec2<i32>(i32(gid.x) + x, i32(gid.y) + y);
            if (coord.x >= 0 && coord.x < i32(dims.x) && coord.y >= 0 && coord.y < i32(dims.y)) {
                sum += textureLoad(input_tex, coord, 0);
                count += 1.0;
            }
        }
    }
    
    textureStore(output_tex, vec2<i32>(gid.xy), sum / count);
}