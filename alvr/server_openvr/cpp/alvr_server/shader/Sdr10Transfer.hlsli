// SDR10's packed render target has no sRGB view. Encode only at the final write.
float4 PackSdr10(float3 linearRgb) {
    float3 c = saturate(linearRgb);
    return float4(lerp(1.055 * pow(c, 1.0 / 2.4) - 0.055, c * 12.92, c <= 0.0031308), 1.0);
}
