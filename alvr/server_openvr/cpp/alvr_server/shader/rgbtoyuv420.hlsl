cbuffer YUVParams {
	float4 offset;
	float4 yCoeff;
	float4 uCoeff;
	float4 vCoeff;

	float renderWidth;
	float renderHeight;
	float applyPq;
	float _padding1;
};

Texture2D<float4> sourceTexture;

struct PS_OUTPUT
{
	float4 plane_Y: SV_Target0;
	float4 plane_UV: SV_Target1;
};

SamplerState bilinearSampler {
	Filter = MIN_MAG_LINEAR_MIP_POINT;
	AddressU = CLAMP;
	AddressV = CLAMP;
};

float3 Rec709ScRgbToRec2020Pq(float3 linear709) {
	// scRGB 1.0 is 80 cd/m²; ST.2084 uses 10,000 cd/m² as its reference.
	const float3x3 to2020 = float3x3(
		0.6274039, 0.3292830, 0.0433131,
		0.0690973, 0.9195404, 0.0113623,
		0.0163914, 0.0880133, 0.8955953
	);
	float3 l = pow(saturate(mul(to2020, linear709) * 0.008), 0.1593017578125);
	return pow((0.8359375 + 18.8515625 * l) / (1.0 + 18.6875 * l), 78.84375);
}

PS_OUTPUT main(float2 uv : TEXCOORD0, float4 pixel : SV_Position) {
	PS_OUTPUT output;

	uint2 uvTexels = uint2(uv * float2(renderWidth, renderHeight));

	// Y @ 1x for YUV420
	float3 point1 = sourceTexture.Sample(bilinearSampler, uv).rgb;
	if (applyPq != 0.0) {
		point1 = Rec709ScRgbToRec2020Pq(point1);
	}
	float y = dot(point1, yCoeff.rgb) + offset.x;

	// UV @ 1/2x for YUV420
	float2 image_uv = float2((uvTexels.x * 2) % renderWidth / renderWidth, (uvTexels.y * 2) % renderHeight / renderHeight);
	float3 point2 = sourceTexture.Sample(bilinearSampler, image_uv).rgb;
	if (applyPq != 0.0) {
		// Only the top-left quarter writes chroma; keep edge quads intact.
		[branch] if (all(pixel.xy < ceil(float2(renderWidth, renderHeight) * 0.25) * 2.0)) {
			point2 = Rec709ScRgbToRec2020Pq(point2);
		}
	}
	float  u = dot(point2, uCoeff.rgb) + offset.y;
	float  v = dot(point2, vCoeff.rgb) + offset.z;

	float3 yuv = float3(y, u, v);
	if (applyPq != 0.0) {
		// The plane RTVs are R16/RG16_UNORM; P010 stores the 10-bit code in the high bits.
		yuv = round(saturate(yuv) * 1023.0) * (64.0 / 65535.0);
	}
	output.plane_Y = float4(yuv.x, 0, 0, 1);
	output.plane_UV = float4(yuv.yz, 0, 1);

	return output;
}

// The full-resolution second pass has no chroma target.
float4 mainY(float2 uv : TEXCOORD0, float4 pixel : SV_Position) : SV_Target0 {
	return main(uv, pixel).plane_Y;
}