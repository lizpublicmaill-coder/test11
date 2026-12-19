@group(0) @binding(0) var input_tex: texture_2d<f32>;
@group(0) @binding(1) var output_tex: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(2) var<uniform> params: vec4<f32>; // brightness, contrast, saturation, unused

@compute @workgroup_size(16, 16)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dims = textureDimensions(input_tex);
    if (gid.x >= dims.x || gid.y >= dims.y) { return; }
    
    let color = textureLoad(input_tex, vec2<i32>(gid.xy), 0);
    
    // Brightness
    var rgb = color.rgb + vec3<f32>(params.x);
    
    // Contrast
    rgb = (rgb - vec3<f32>(0.5)) * (1.0 + params.y) + vec3<f32>(0.5);
    
    // Saturation
    let luma = dot(rgb, vec3<f32>(0.299, 0.587, 0.114));
    rgb = mix(vec3<f32>(luma), rgb, 1.0 + params.z);
    
    textureStore(output_tex, vec2<i32>(gid.xy), vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), color.a));
}