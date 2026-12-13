#include "FFR.h"

#include "alvr_server/Utils.h"
#include "alvr_server/bindings.h"

#include <algorithm>

using Microsoft::WRL::ComPtr;
using namespace d3d_render_utils;

namespace {

struct FoveationVars {
    uint32_t targetEyeWidth;
    uint32_t targetEyeHeight;
    uint32_t optimizedEyeWidth;
    uint32_t optimizedEyeHeight;

    float eyeWidthRatio;
    float eyeHeightRatio;

    float centerSizeX;
    float centerSizeY;
    float centerShiftLeftX;
    float centerShiftLeftY;
    float centerShiftRightX;
    float centerShiftRightY;
    float edgeRatioX;
    float edgeRatioY;
    uint32_t packSdr10;
    float padding;
    float curvature[2][2] = {};
};

static_assert(sizeof(FoveationVars) == 80, "FoveationVars must match the HLSL constant buffer");

FoveationVars CalculateFoveationVars() {
    const auto* settings = Settings_Instance();
    const auto& params = settings->m_foveatedEncoding;

    return { settings->m_renderWidth / 2,
             settings->m_renderHeight,
             params.encodedViewResolution[0],
             params.encodedViewResolution[1],
             params.viewRatio[0],
             params.viewRatio[1],
             params.centerSize[0],
             params.centerSize[1],
             params.centerShifts[0][0],
             params.centerShifts[0][1],
             params.centerShifts[1][0],
             params.centerShifts[1][1],
             params.edgeRatio[0],
             params.edgeRatio[1],
             Settings_Instance()->m_sdr10bit ? 1u : 0u, 0.0f };
}
}

void FFR::GetOptimizedResolution(uint32_t* width, uint32_t* height) {
    auto fovVars = CalculateFoveationVars();
    *width = fovVars.optimizedEyeWidth * 2;
    *height = fovVars.optimizedEyeHeight;
}

FFR::FFR(ID3D11Device* device)
    : mDevice(device) { }

void FFR::Initialize(ID3D11Texture2D* compositionTexture) {
    auto fovVars = CalculateFoveationVars();
    mFoveatedRenderingBuffer = CreateBuffer(mDevice.Get(), fovVars, D3D11_USAGE_DEFAULT);
    mDevice->GetImmediateContext(&mImmediateContext);

    std::vector<uint8_t> quadShaderCSO(
        QUAD_SHADER_CSO_PTR, QUAD_SHADER_CSO_PTR + QUAD_SHADER_CSO_LEN
    );
    mQuadVertexShader = CreateVertexShader(mDevice.Get(), quadShaderCSO);

    mOptimizedTexture = CreateTexture(
        mDevice.Get(),
        fovVars.optimizedEyeWidth * 2,
        fovVars.optimizedEyeHeight,
        Settings_Instance()->m_sdr10bit ? DXGI_FORMAT_R10G10B10A2_UNORM
            : Settings_Instance()->m_enableHdr ? DXGI_FORMAT_R16G16B16A16_FLOAT
                                              : DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
    );

    if (Settings_Instance()->m_enableFoveatedEncoding) {
        auto shader = COMPRESS_AXIS_ALIGNED_CSO_PTR;
        auto shaderLen = COMPRESS_AXIS_ALIGNED_CSO_LEN;
#ifdef ALVR_SLICE_STREAM_GPL
        if (Settings_Instance()->m_foveatedEncoding.nonlinear) {
            shader = NONLINEAR_FOVEATION_SHADER_PTR;
            shaderLen = NONLINEAR_FOVEATION_SHADER_LEN;
        }
#endif
        std::vector<uint8_t> compressAxisAlignedShaderCSO(shader, shader + shaderLen);
        auto compressAxisAlignedPipeline = RenderPipeline(mDevice.Get());
        compressAxisAlignedPipeline.Initialize(
            { compositionTexture },
            mQuadVertexShader.Get(),
            compressAxisAlignedShaderCSO,
            mOptimizedTexture.Get(),
            mFoveatedRenderingBuffer.Get()
        );

        mPipelines.push_back(compressAxisAlignedPipeline);
    } else {
        mOptimizedTexture = compositionTexture;
    }
}

void FFR::Render(uint64_t targetTimestampNs) {
    auto fovVars = CalculateFoveationVars();
    const auto centers = GetEyeTrackedFoveationCenters(targetTimestampNs);
    if (centers.valid) {
        fovVars.centerShiftLeftX = centers.centerShifts[0][0];
        fovVars.centerShiftLeftY = centers.centerShifts[0][1];
        fovVars.centerShiftRightX = centers.centerShifts[1][0];
        fovVars.centerShiftRightY = centers.centerShifts[1][1];
    }
#ifdef ALVR_SLICE_STREAM_GPL
    if (Settings_Instance()->m_foveatedEncoding.nonlinear) {
        auto curves = GetNonlinearFoveationCurvatures(
            fovVars.eyeWidthRatio, fovVars.eyeHeightRatio, fovVars.centerShiftLeftX,
            fovVars.centerShiftLeftY, fovVars.centerShiftRightX, fovVars.centerShiftRightY
        );
        std::copy_n(curves.left, 2, fovVars.curvature[0]);
        std::copy_n(curves.right, 2, fovVars.curvature[1]);
    }
#endif
    UpdateBuffer(mImmediateContext.Get(), mFoveatedRenderingBuffer.Get(), &fovVars);

    // Publish the same centers that were uploaded for this frame, without re-aligning them.
    ReportEncoderFoveationCenters(
        targetTimestampNs,
        fovVars.centerShiftLeftX,
        fovVars.centerShiftLeftY,
        fovVars.centerShiftRightX,
        fovVars.centerShiftRightY
    );

    for (auto& p : mPipelines) {
        p.Render();
    }
}

ID3D11Texture2D* FFR::GetOutputTexture() { return mOptimizedTexture.Get(); }
