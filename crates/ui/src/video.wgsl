struct Params {
    // y offset, y scale, chroma scale, 1.0 when chroma is interleaved
    range: vec4f,
    // R from V, G from U, G from V, B from U
    matrix: vec4f,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var tex_y: texture_2d<f32>;
@group(0) @binding(3) var tex_u: texture_2d<f32>;
@group(0) @binding(4) var tex_v: texture_2d<f32>;

struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> Vertex {
    let uv = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
    return Vertex(vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), 0.0, 1.0), uv);
}

@fragment
fn fs_main(in: Vertex) -> @location(0) vec4f {
    let y = (textureSample(tex_y, samp, in.uv).r - params.range.x) * params.range.y;
    let first = textureSample(tex_u, samp, in.uv).rg;
    let second = textureSample(tex_v, samp, in.uv).r;
    let uv = (vec2f(first.r, mix(second, first.g, params.range.w)) - 128.0 / 255.0) * params.range.z;
    let m = params.matrix;
    let rgb = vec3f(y + m.x * uv.y, y - m.y * uv.x - m.z * uv.y, y + m.w * uv.x);
    return vec4f(clamp(rgb, vec3f(0.0), vec3f(1.0)), 1.0);
}
