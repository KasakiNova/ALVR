#version 300 es
#extension GL_OES_EGL_image_external_essl3 : enable

#if defined(STAGING_HDR) || defined(STAGING_SDR10)
precision highp float;
#else
precision mediump float;
#endif

uniform highp samplerExternalOES tex;

#ifdef STAGING_SDR10
const float LIMITED_MIN = 64.0 / 1023.0;
const float LIMITED_MAX = 940.0 / 1023.0;
#else
const float LIMITED_MIN = 16.0 / 255.0;
const float LIMITED_MAX = 235.0 / 255.0;
#endif

in vec2 uv;
out vec4 out_color;

void main() {
    vec3 color = texture(tex, uv).rgb;
#ifdef FIX_LIMITED_RANGE
    color = LIMITED_MIN + ((LIMITED_MAX - LIMITED_MIN) * color);
#endif
    out_color = vec4(color, 1.0);
}
