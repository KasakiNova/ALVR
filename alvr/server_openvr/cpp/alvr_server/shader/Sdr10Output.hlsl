#include "Sdr10Transfer.hlsli"

Texture2D<float4> sourceTexture : register(t0);

float4 main(float4 pos : SV_Position) : SV_Target {
    return PackSdr10(sourceTexture.Load(int3(int2(pos.xy), 0)).rgb);
}
