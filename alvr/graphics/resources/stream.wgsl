struct Immediate {
    reprojection_transform: mat4x4f,
    view_idx: u32,
    passthrough_mode: u32, // 0: Blend, 1: RGB chroma key, 2: HSV chroma key
    blend_alpha: f32,
    _align: u32,
    ck_channel0: vec4f,
    ck_channel1: vec4f,
    ck_channel2: vec4f,
}
var<immediate> imm: Immediate;

const DIV12: f32 = 1.0 / 12.92;
const DIV1: f32 = 1.0 / 1.055;
const THRESHOLD: f32 = 0.04045;
const GAMMA: vec3f = vec3f(2.4);

override ENABLE_SRGB_CORRECTION: bool;
override ENCODING_GAMMA: f32;
override HDR_PQ_GAMUT: u32 = 0u;
override SDR10_DITHER: bool = false;

fn srgb_to_linear(c: vec3f) -> vec3f {
    return select(pow((c + vec3f(0.055)) * DIV1, GAMMA), c * DIV12, c <= vec3f(THRESHOLD));
}

fn dither_hash(seed: u32) -> f32 {
    let state = seed * 747796405u + 2891336453u;
    let word = ((state >> ((state >> 28u) + 4u)) ^ state) * 277803737u;
    return f32(((word >> 22u) ^ word) >> 8u) * (1.0 / 16777216.0);
}

fn dither_srgb8(linear: vec3f, pixel: vec2u) -> vec3f {
    let c = clamp(linear, vec3f(0.0), vec3f(1.0));
    // The measured OES black floor is one RGB10 code, which rounds to zero in SDR8.
    if all(c <= vec3f(DIV12 * (1.0 / 1023.0))) {
        return c;
    }
    let srgb = select(1.055 * pow(c, vec3f(1.0 / 2.4)) - vec3f(0.055), 12.92 * c, c <= vec3f(0.0031308));
    let seed = pixel.x + pixel.y * 65536u;
    let noise = (dither_hash(seed) - dither_hash(seed ^ 0x9e3779b9u)) / 255.0;
    let shifted = clamp(srgb + vec3f(noise), vec3f(0.0), vec3f(1.0));
    return srgb_to_linear(select(vec3f(0.0), shifted, srgb > vec3f(0.0)));
}

fn pq_to_display_linear(pq: vec3f) -> vec3f {
    let v = pow(clamp(pq, vec3f(0.0), vec3f(1.0)), vec3f(1.0 / 78.84375));
    // OpenXR color-space selection changes primaries, not the EOTF. Match PC scRGB's 80 nit white.
    let linear = 125.0 * pow(
        max(v - vec3f(0.8359375), vec3f(0.0)) / (18.8515625 - 18.6875 * v),
        vec3f(1.0 / 0.1593017578125),
    );
    if HDR_PQ_GAMUT == 2u { // P3 D65
        return mat3x3f(
            vec3f(1.34357825, -0.06529745, 0.00282179),
            vec3f(-0.28217967, 1.07578792, -0.01959849),
            vec3f(-0.06139858, -0.01049046, 1.01677671),
        ) * linear;
    }
    if HDR_PQ_GAMUT == 3u { // Quest, with Bradford D65 → D75 adaptation
        return mat3x3f(
            vec3f(1.22339188, -0.10904871, 0.00471848),
            vec3f(-0.18217300, 1.08552159, -0.02369197),
            vec3f(-0.04121888, 0.02352713, 1.01897348),
        ) * linear;
    }
    if HDR_PQ_GAMUT == 4u { // Rec.709
        return mat3x3f(
            vec3f(1.66049100, -0.12455047, -0.01815076),
            vec3f(-0.58764114, 1.13289990, -0.10057890),
            vec3f(-0.07284986, -0.00834942, 1.11872966),
        ) * linear;
    }
    return linear;
}

override ENABLE_UPSCALING: bool = false;
override UPSCALE_USE_EDGE_DIRECTION: bool = true;
override UPSCALE_EDGE_THRESHOLD: f32 = 4.0/255.0;
override UPSCALE_EDGE_SHARPNESS: f32 = 2.0;

override ENABLE_FFE: bool = false;
override ENABLE_NONLINEAR_FOVEATION: bool = false;

@group(0) @binding(0) var stream_texture: texture_2d<f32>;
@group(0) @binding(1) var stream_sampler: sampler;

struct FoveationEyeUniforms {
    c1_c2: vec4f,
    lo_hi_bound: vec4f,
    a_left_b_left: vec4f,
    a_right_b_right: vec4f,
    c_right: vec4f,
}
struct FoveationUniforms {
    view_ratio_edge_ratio: vec4f,
    eyes: array<FoveationEyeUniforms, 2>,
}
@group(0) @binding(2) var<uniform> foveation: FoveationUniforms;

struct VertexOutput {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}

@vertex
fn vertex_main(@builtin(vertex_index) vertex_index: u32) -> VertexOutput {
    var result: VertexOutput;

    result.uv = vec2f(f32(vertex_index & 1), f32(vertex_index >> 1));
    result.position = imm.reprojection_transform * vec4f(result.uv.x - 0.5, 0.5 - result.uv.y, 0.0, 1.0);

    return result;
}

fn ffr_left_edge(uv: f32, a: f32, b: f32) -> f32 {
    return (-b + sqrt(b * b + 4.0 * a * uv)) / (2.0 * a);
}

fn ffr_right_edge(uv: f32, a: f32, b: f32, c: f32) -> f32 {
    return (-b + sqrt(b * b - 4.0 * (c - a * uv))) / (2.0 * a);
}

@fragment
fn fragment_main(@location(0) uv: vec2f, @builtin(position) pos: vec4f) -> @location(0) vec4f {
    var corrected_uv = uv;
    // tell upscaler to target a lower resolution for the edges
    var upscale_source_resolution = 1.0;
    if ENABLE_NONLINEAR_FOVEATION {
        let scale = foveation.view_ratio_edge_ratio.xy;
        let eye = foveation.eyes[imm.view_idx];
        // Nonlinear mode reuses the first two per-eye vectors for curve coefficients and center.
        let curvature = eye.c1_c2.xy;
        let offset = eye.c1_c2.zw;
        let center = eye.lo_hi_bound.xy;
        if imm.view_idx == 1 {
            corrected_uv.x = 1.0 - corrected_uv.x;
        }
        if ENABLE_UPSCALING {
            let footprint = nonlinear_foveation_step(corrected_uv, curvature, scale, center);
            upscale_source_resolution = footprint.x * footprint.y;
        }
        corrected_uv = nonlinear_foveation_uv(corrected_uv, scale, curvature, offset, center);
        if imm.view_idx == 1 {
            corrected_uv.x = 1.0 - corrected_uv.x;
        }
    } else if ENABLE_FFE {
        let view_size_ratio = foveation.view_ratio_edge_ratio.xy;
        let edge_ratio = foveation.view_ratio_edge_ratio.zw;
        let eye = foveation.eyes[imm.view_idx];

        let c1 = eye.c1_c2.xy;
        let c2 = eye.c1_c2.zw;
        let lo_bound = eye.lo_hi_bound.xy;
        let hi_bound = eye.lo_hi_bound.zw;

        let a_left = eye.a_left_b_left.xy;
        let b_left = eye.a_left_b_left.zw;

        let a_right = eye.a_right_b_right.xy;
        let b_right = eye.a_right_b_right.zw;
        let c_right = eye.c_right.xy;

        if imm.view_idx == 1 {
            corrected_uv.x = 1.0 - corrected_uv.x;
        }

        let center = (corrected_uv - c1) * edge_ratio / c2;

        if corrected_uv.x < lo_bound.x {
            corrected_uv.x = ffr_left_edge(corrected_uv.x, a_left.x, b_left.x);
            upscale_source_resolution = upscale_source_resolution * edge_ratio.x;
        } else if corrected_uv.x > hi_bound.x {
            corrected_uv.x = ffr_right_edge(corrected_uv.x, a_right.x, b_right.x, c_right.x);
            upscale_source_resolution = upscale_source_resolution * edge_ratio.x;
        } else {
            corrected_uv.x = center.x;
        }

        if corrected_uv.y < lo_bound.y {
            corrected_uv.y = ffr_left_edge(corrected_uv.y, a_left.y, b_left.y);
            upscale_source_resolution = upscale_source_resolution * edge_ratio.y;
        } else if corrected_uv.y > hi_bound.y {
            corrected_uv.y = ffr_right_edge(corrected_uv.y, a_right.y, b_right.y, c_right.y);
            upscale_source_resolution = upscale_source_resolution * edge_ratio.y;
        } else {
            corrected_uv.y = center.y;
        }

        corrected_uv = corrected_uv * view_size_ratio;

        if imm.view_idx == 1 {
            corrected_uv.x = 1.0 - corrected_uv.x;
        }
    }

    var color: vec3f;
    if ENABLE_UPSCALING {
        color = sgsr(vec4f(corrected_uv.x, corrected_uv.y, 0.0, 0.0), upscale_source_resolution).xyz;
    } else {
        color = textureSample(stream_texture, stream_sampler, corrected_uv).rgb;
    }

    if HDR_PQ_GAMUT != 0u {
        color = pq_to_display_linear(color);
    }

    if ENABLE_SRGB_CORRECTION {
        let condition = vec3f(f32(color.r < THRESHOLD), f32(color.g < THRESHOLD), f32(color.b < THRESHOLD));
        let lowValues = color * DIV12;
        let highValues = pow((color + vec3f(0.055)) * DIV1, GAMMA);
        color = condition * lowValues + (1.0 - condition) * highValues;
    }

    if ENCODING_GAMMA != 0.0 {
        let enc_condition = vec3f(f32(color.r < 0.0), f32(color.g < 0.0), f32(color.b < 0.0));
        let enc_lowValues = color;
        let enc_highValues = pow(color, vec3f(ENCODING_GAMMA));
        color = enc_condition * enc_lowValues + (1.0 - enc_condition) * enc_highValues;
    }

    var alpha = imm.blend_alpha; // Default to Blend passthrough mode
    if imm.passthrough_mode != 0 { // Chroma key
        var current = color;
        if imm.passthrough_mode == 2 { // HSV mode
            current = rgb_to_hsv(color);
        }
        let mask = chroma_key_mask(current);

        // Note: because of this calculation, we require premultiplied alpha option in the XR layer
        color = max(color * mask, vec3f(0.0));
        alpha = mask;
    }

    if SDR10_DITHER {
        color = dither_srgb8(color, vec2u(pos.xy));
    }
    return vec4f(color, alpha);
}

fn chroma_key_mask(color: vec3f) -> f32 {
    let start_max = vec3f(imm.ck_channel0.x, imm.ck_channel1.x, imm.ck_channel2.x);
    let start_min = vec3f(imm.ck_channel0.y, imm.ck_channel1.y, imm.ck_channel2.y);
    let end_min = vec3f(imm.ck_channel0.z, imm.ck_channel1.z, imm.ck_channel2.z);
    let end_max = vec3f(imm.ck_channel0.w, imm.ck_channel1.w, imm.ck_channel2.w);

    let start_mask = smoothstep(start_min.yz, start_max.yz, color.yz);
    let end_mask = smoothstep(end_min.yz, end_max.yz, color.yz);
    let sv_mask = max(start_mask, end_mask);
    // create t1 < t2 < t3, based on the rotated hue starting with start_max.x representing 0.
    let t3 = end_max.x - start_max.x;
    // check hue range
    if t3 > 1.0 {
        return max(sv_mask.x, sv_mask.y);
    }
    let x = fract(color.x - start_max.x);
    var t1 = fract(start_min.x - start_max.x);
    var t2 = fract(end_min.x - start_max.x);

    return max(max(smoothstep(t1, 0.0, x), smoothstep(t2, t3, x)), max(sv_mask.x, sv_mask.y));
}

fn rgb_to_hsv(rgb: vec3f) -> vec3f {
    let cmax = max(rgb.r, max(rgb.g, rgb.b));
    let cmin = min(rgb.r, min(rgb.g, rgb.b));
    let delta = cmax - cmin;

    var h = 0.0;
    var s = 0.0;
    let v = cmax;

    if cmax > cmin {
        s = delta / cmax;

        if rgb.r == cmax {
            h = (rgb.g - rgb.b) / delta;
        } else if rgb.g == cmax {
            h = 2.0 + (rgb.b - rgb.r) / delta;
        } else {
            h = 4.0 + (rgb.r - rgb.g) / delta;
        }
        h = fract(h / 6.0);
    }

    return vec3f(h, s, v);
}

//============================================================================================================
//
//
//                  Copyright (c) 2023, Qualcomm Innovation Center, Inc. All rights reserved.
//                              SPDX-License-Identifier: BSD-3-Clause
//
//============================================================================================================

fn fastLanczos2(x: f32) -> f32
{
    var wA: f32 = x - 4.0;
    let wB: f32 = x * wA - wA;
    wA *= wA;
    return wB * wA;
}

fn weightY(dx: f32, dy: f32, c: f32, data: vec3f) -> vec2f {
    let stdA: f32 = data.x;
    let dir: vec2f = data.yz;
    let edgeDis: f32 = ((dx * dir.y) + (dy * dir.x));
    let x: f32 = (((dx * dx) + (dy * dy)) + ((edgeDis * edgeDis) * ((clamp(((c * c) * stdA), 0.0, 1.0) * 0.7) + -1.0)));
    let w: f32 = fastLanczos2(x);
    return vec2f(w, w * c);
}

fn weightYned(dx: f32, dy: f32, c: f32, data: f32) -> vec2f {
    let stdA: f32 = data;
    let x: f32 = ((dx * dx) + (dy * dy)) * 0.55 + clamp(abs(c) * stdA, 0.0, 1.0);
    let w: f32 = fastLanczos2(x);
    return vec2f(w, w * c);
}

fn edgeDirection(left: vec4f, right: vec4f) -> vec2f
{
    var dir: vec2f;
    let RxLz: f32 = (right.x + (-left.z));
    let RwLy: f32 = (right.w + (-left.y));
    var delta: vec2f;
    delta.x = (RxLz + RwLy);
    delta.y = (RxLz + (-RwLy));
    let lengthInv: f32 = inverseSqrt((delta.x * delta.x + 3.075740e-05) + (delta.y * delta.y));
    dir.x = (delta.x * lengthInv);
    dir.y = (delta.y * lengthInv);
    return dir;
}

fn sgsr(in_TEXCOORD0: vec4f, source_resolution_multiplier: f32) -> vec4f {
    // https://github.com/SnapdragonStudios/snapdragon-gsr/issues/2
    let dim = vec2f(textureDimensions(stream_texture)) * source_resolution_multiplier;
    let viewport_info = vec4f(1/dim.x, 1/dim.y, dim.x, dim.y);

    var color: vec4f;
    let texSample = textureSampleLevel(stream_texture, stream_sampler, in_TEXCOORD0.xy, 0.0);
    color.x = texSample.x;
    color.y = texSample.y;
    color.z = texSample.z;

    // all of these 1 values are the OperationMode
    // see https://github.com/SnapdragonStudios/snapdragon-gsr/tree/main/sgsr/v1#operation-mode
    let imgCoord: vec2f = (in_TEXCOORD0.xy * viewport_info.zw) + vec2f(-0.5, 0.5);
    let imgCoordPixel: vec2f = floor(imgCoord);
    var coord: vec2f = (imgCoordPixel * viewport_info.xy);
    let pl: vec2f = (imgCoord + (-imgCoordPixel));
    var left: vec4f = textureGather(1, stream_texture, stream_sampler, coord);

    let edgeVote: f32 = abs(left.z - left.y) + abs(color[1] - left.y) + abs(color[1] - left.z);
    if edgeVote > UPSCALE_EDGE_THRESHOLD {
        coord.x += viewport_info.x;

        var right: vec4f = textureGather(1, stream_texture, stream_sampler, coord + vec2f(viewport_info.x, 0.0));
        var upDown: vec4f;
        let texGatherA = textureGather(1, stream_texture, stream_sampler, coord + vec2f(0.0, -viewport_info.y));
        upDown.x = texGatherA.w;
        upDown.y = texGatherA.z;
        let texGatherB = textureGather(1, stream_texture, stream_sampler, coord + vec2f(0.0, viewport_info.y));
        upDown.z = texGatherB.y;
        upDown.w = texGatherB.x;

        let mean: f32 = (left.y + left.z + right.x + right.w) * 0.25;
        left = left - vec4(mean);
        right = right - vec4(mean);
        upDown = upDown - vec4(mean);
        color.w = color[1] - mean;

        let sum: f32 = (((((abs(left.x) + abs(left.y)) + abs(left.z)) + abs(left.w)) + (((abs(right.x) + abs(right.y)) + abs(right.z)) + abs(right.w))) + (((abs(upDown.x) + abs(upDown.y)) + abs(upDown.z)) + abs(upDown.w)));
        let sumMean: f32 = 1.014185e+01 / sum;
        let stdA: f32 = (sumMean * sumMean);

        var aWY: vec2f;
        if UPSCALE_USE_EDGE_DIRECTION {
            let data = vec3f(stdA, edgeDirection(left, right));
            aWY = weightY(pl.x, pl.y + 1.0, upDown.x, data);
            aWY += weightY(pl.x - 1.0, pl.y + 1.0, upDown.y, data);
            aWY += weightY(pl.x - 1.0, pl.y - 2.0, upDown.z, data);
            aWY += weightY(pl.x, pl.y - 2.0, upDown.w, data);
            aWY += weightY(pl.x + 1.0, pl.y - 1.0, left.x, data);
            aWY += weightY(pl.x, pl.y - 1.0, left.y, data);
            aWY += weightY(pl.x, pl.y, left.z, data);
            aWY += weightY(pl.x + 1.0, pl.y, left.w, data);
            aWY += weightY(pl.x - 1.0, pl.y - 1.0, right.x, data);
            aWY += weightY(pl.x - 2.0, pl.y - 1.0, right.y, data);
            aWY += weightY(pl.x - 2.0, pl.y, right.z, data);
            aWY += weightY(pl.x - 1.0, pl.y, right.w, data);
        } else {
            let data: f32 = stdA;
            aWY = weightYned(pl.x, pl.y + 1.0, upDown.x, data);
            aWY += weightYned(pl.x - 1.0, pl.y + 1.0, upDown.y, data);
            aWY += weightYned(pl.x - 1.0, pl.y - 2.0, upDown.z, data);
            aWY += weightYned(pl.x, pl.y - 2.0, upDown.w, data);
            aWY += weightYned(pl.x + 1.0, pl.y - 1.0, left.x, data);
            aWY += weightYned(pl.x, pl.y - 1.0, left.y, data);
            aWY += weightYned(pl.x, pl.y, left.z, data);
            aWY += weightYned(pl.x + 1.0, pl.y, left.w, data);
            aWY += weightYned(pl.x - 1.0, pl.y - 1.0, right.x, data);
            aWY += weightYned(pl.x - 2.0, pl.y - 1.0, right.y, data);
            aWY += weightYned(pl.x - 2.0, pl.y, right.z, data);
            aWY += weightYned(pl.x - 1.0, pl.y, right.w, data);
        }

        let finalY: f32 = aWY.y / aWY.x;
        let maxY: f32 = max(max(left.y, left.z), max(right.x, right.w));
        let minY: f32 = min(min(left.y, left.z), min(right.x, right.w));
        var deltaY: f32 = clamp(UPSCALE_EDGE_SHARPNESS * finalY, minY, maxY) - color.w;

        //smooth high contrast input
        deltaY = clamp(deltaY, -23.0 / 255.0, 23.0 / 255.0);

        color.x = clamp((color.x + deltaY), 0.0, 1.0);
        color.y = clamp((color.y + deltaY), 0.0, 1.0);
        color.z = clamp((color.z + deltaY), 0.0, 1.0);
    }

    color.w = 1.0; //assume alpha channel is not used

    return color;
}
