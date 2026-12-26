/*
* Copyright 2017-2022 NVIDIA Corporation.  All rights reserved.
*
* Please refer to the NVIDIA end user license agreement (EULA) associated
* with this source code for terms and conditions that govern your use of
* this software. Any use, reproduction, disclosure, or distribution of
* this software and related documentation outside the terms of the EULA
* is strictly prohibited.
*
*/


#ifndef _WIN32
#include <dlfcn.h>
#endif
#include "NvEncoderD3D11.h"

#ifndef MAKEFOURCC
#define MAKEFOURCC(a,b,c,d) (((unsigned int)a) | (((unsigned int)b)<< 8) | (((unsigned int)c)<<16) | (((unsigned int)d)<<24) )
#endif

DXGI_FORMAT GetD3D11Format(NV_ENC_BUFFER_FORMAT eBufferFormat)
{
    switch (eBufferFormat)
    {
    case NV_ENC_BUFFER_FORMAT_NV12:
        return DXGI_FORMAT_NV12;
    case NV_ENC_BUFFER_FORMAT_ARGB:
        return DXGI_FORMAT_B8G8R8A8_UNORM;
	case NV_ENC_BUFFER_FORMAT_ABGR:
		return DXGI_FORMAT_R8G8B8A8_UNORM;
    case NV_ENC_BUFFER_FORMAT_ABGR10:
        return DXGI_FORMAT_R10G10B10A2_UNORM;
    case NV_ENC_BUFFER_FORMAT_YUV420_10BIT:
        return DXGI_FORMAT_P010;
    default:
        return DXGI_FORMAT_UNKNOWN;
    }
}

NvEncoderD3D11::NvEncoderD3D11(ID3D11Device* pD3D11Device, uint32_t nWidth, uint32_t nHeight,
    NV_ENC_BUFFER_FORMAT eBufferFormat,  uint32_t nExtraOutputDelay, bool bMotionEstimationOnly, bool bOutputInVideoMemory) :
    NvEncoder(NV_ENC_DEVICE_TYPE_DIRECTX, pD3D11Device, nWidth, nHeight, eBufferFormat, nExtraOutputDelay, bMotionEstimationOnly, bOutputInVideoMemory)
{
    if (!pD3D11Device)
    {
        NVENC_THROW_ERROR("Bad d3d11device ptr", NV_ENC_ERR_INVALID_PTR);
        return;
    }

    if (GetD3D11Format(GetPixelFormat()) == DXGI_FORMAT_UNKNOWN)
    {
        NVENC_THROW_ERROR("Unsupported Buffer format", NV_ENC_ERR_INVALID_PARAM);
    }

    if (!m_hEncoder)
    {
        NVENC_THROW_ERROR("Encoder Initialization failed", NV_ENC_ERR_INVALID_DEVICE);
    }

    m_pD3D11Device = pD3D11Device;
    m_pD3D11Device->AddRef();
    m_pD3D11Device->GetImmediateContext(&m_pD3D11DeviceContext);
}

NvEncoderD3D11::~NvEncoderD3D11() 
{
    ReleaseD3D11Resources();
}

bool NvEncoderD3D11::TryEncodeDirect(ID3D11Texture2D* texture,
                                    std::vector<std::vector<uint8_t>>& packets,
                                    NV_ENC_PIC_PARAMS* picParams)
{
    // Present waits for Transmit to finish before writing the staging texture again.
    if (m_directDisabled || m_nEncoderBuffer != 1 || m_nOutputDelay != 0)
        return false;

    if (m_iGot != m_iToSend || m_vMappedInputBuffers[0])
    {
        m_directInputMapped = true; // Abort without waiting again on a stale submission.
        NVENC_THROW_ERROR("Previous input is still mapped", NV_ENC_ERR_GENERIC);
    }

    D3D11_TEXTURE2D_DESC desc{};
    texture->GetDesc(&desc);
    m_directDisabled = true;
    if ((m_directTexture && m_directTexture.Get() != texture)
        || desc.Width != GetEncodeWidth() || desc.Height != GetEncodeHeight())
        return false;

    if (!m_directResource)
    {
        Microsoft::WRL::ComPtr<ID3D11Device> device;
        texture->GetDevice(&device);
        const bool rgba8 = GetPixelFormat() == NV_ENC_BUFFER_FORMAT_ABGR
            && (desc.Format == DXGI_FORMAT_R8G8B8A8_UNORM || desc.Format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB);
        const bool rgba10 = GetPixelFormat() == NV_ENC_BUFFER_FORMAT_ABGR10
            && desc.Format == DXGI_FORMAT_R10G10B10A2_UNORM;
        const bool hevcPlanar = m_initializeParams.encodeGUID == NV_ENC_CODEC_HEVC_GUID
            && ((GetPixelFormat() == NV_ENC_BUFFER_FORMAT_NV12 && desc.Format == DXGI_FORMAT_NV12)
                || (GetPixelFormat() == NV_ENC_BUFFER_FORMAT_YUV420_10BIT && desc.Format == DXGI_FORMAT_P010));
        if (device.Get() != m_pD3D11Device || (!rgba8 && !rgba10 && !hevcPlanar)
            || desc.MipLevels != 1 || desc.ArraySize != 1 || desc.SampleDesc.Count != 1
            || desc.Usage != D3D11_USAGE_DEFAULT)
            return false;

        m_pD3D11DeviceContext->OMSetRenderTargets(0, nullptr, nullptr);
        try
        {
            m_directResource = RegisterResource(texture, NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX,
                                                desc.Width, desc.Height, 0, GetPixelFormat());
        }
        catch (const NVENCException&)
        {
            return false;
        }
        m_directTexture = texture;
    }
    else
    {
        m_pD3D11DeviceContext->OMSetRenderTargets(0, nullptr, nullptr);
    }
    NV_ENC_MAP_INPUT_RESOURCE map = { NV_ENC_MAP_INPUT_RESOURCE_VER };
    map.registeredResource = m_directResource;
    if (m_nvenc.nvEncMapInputResource(m_hEncoder, &map) != NV_ENC_SUCCESS)
        return false;

    m_vMappedInputBuffers[0] = map.mappedResource;
    m_directInputMapped = true;
    const bool compatible = map.mappedBufferFmt == GetPixelFormat();
    if (compatible)
    {
        EncodeFrame(packets, picParams);
        m_directDisabled = false;
    }
    else
    {
        NVENC_API_CALL(m_nvenc.nvEncUnmapInputResource(m_hEncoder, map.mappedResource));
        m_vMappedInputBuffers[0] = nullptr;
    }
    m_directInputMapped = false;
    return compatible;
}

void NvEncoderD3D11::AllocateInputBuffers(int32_t numInputBuffers)
{
    if (!IsHWEncoderInitialized())
    {
        NVENC_THROW_ERROR("Encoder intialization failed", NV_ENC_ERR_ENCODER_NOT_INITIALIZED);
    }

    // for MEOnly mode we need to allocate seperate set of buffers for reference frame
    int numCount = m_bMotionEstimationOnly ? 2 : 1;
    for (int count = 0; count < numCount; count++)
    {
        std::vector<void*> inputFrames;
        for (int i = 0; i < numInputBuffers; i++)
        {
            ID3D11Texture2D *pInputTextures = NULL;
            D3D11_TEXTURE2D_DESC desc;
            ZeroMemory(&desc, sizeof(D3D11_TEXTURE2D_DESC));
            desc.Width = GetMaxEncodeWidth();
            desc.Height = GetMaxEncodeHeight();
            desc.MipLevels = 1;
            desc.ArraySize = 1;
            desc.Format = GetD3D11Format(GetPixelFormat());
            desc.SampleDesc.Count = 1;
            desc.Usage = D3D11_USAGE_DEFAULT;
            desc.BindFlags = D3D11_BIND_RENDER_TARGET;
            desc.CPUAccessFlags = 0;
            if (m_pD3D11Device->CreateTexture2D(&desc, NULL, &pInputTextures) != S_OK)
            {
                NVENC_THROW_ERROR("Failed to create d3d11textures", NV_ENC_ERR_OUT_OF_MEMORY);
            }
            inputFrames.push_back(pInputTextures);
        }
        RegisterInputResources(inputFrames, NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX, 
            GetMaxEncodeWidth(), GetMaxEncodeHeight(), 0, GetPixelFormat(), count == 1 ? true : false);
    }
}

void NvEncoderD3D11::ReleaseInputBuffers()
{
    ReleaseD3D11Resources();
}

void NvEncoderD3D11::ReleaseD3D11Resources()
{
    if (!m_hEncoder)
    {
        return;
    }

    UnregisterInputResources();
    if (m_directResource)
    {
        m_nvenc.nvEncUnregisterResource(m_hEncoder, m_directResource);
        m_directResource = nullptr;
        m_directTexture.Reset();
    }

    for (uint32_t i = 0; i < m_vInputFrames.size(); ++i)
    {
        if (m_vInputFrames[i].inputPtr)
        {
            reinterpret_cast<ID3D11Texture2D*>(m_vInputFrames[i].inputPtr)->Release();
        }
    }
    m_vInputFrames.clear();

    for (uint32_t i = 0; i < m_vReferenceFrames.size(); ++i)
    {
        if (m_vReferenceFrames[i].inputPtr)
        {
            reinterpret_cast<ID3D11Texture2D*>(m_vReferenceFrames[i].inputPtr)->Release();
        }
    }
    m_vReferenceFrames.clear();

    if (m_pD3D11DeviceContext)
    {
        m_pD3D11DeviceContext->Release();
        m_pD3D11DeviceContext = nullptr;
    }

    if (m_pD3D11Device)
    {
        m_pD3D11Device->Release();
        m_pD3D11Device = nullptr;
    }
}

