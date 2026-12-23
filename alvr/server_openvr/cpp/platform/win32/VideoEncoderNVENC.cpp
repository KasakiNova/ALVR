#include "VideoEncoderNVENC.h"
#include "NvCodecUtils.h"

#include "alvr_server/Logger.h"
#include "alvr_server/Utils.h"
#include "alvr_server/Settings.h"
#include "d3d-render-utils/RenderUtils.h"
#ifdef ALVR_SLICE_STREAM_GPL
#include <algorithm>
#endif

static_assert([] {
    Settings settings {};
    settings.m_codec = ALVR_CODEC_HEVC;
    settings.m_use10bitEncoder = true;
    if (UsesHdrPq(settings)) {
        return false; // SDR Main 10 does not use PQ.
    }
    settings.m_enableHdr = true;
    if (!UsesHdrPq(settings)) {
        return false;
    }
    settings.m_codec = ALVR_CODEC_H264;
    return !UsesHdrPq(settings);
}());

VideoEncoderNVENC::VideoEncoderNVENC(std::shared_ptr<CD3DRender> pD3DRender, int width, int height)
    : m_pD3DRender(pD3DRender)
    , m_codec(Settings_Instance()->m_codec)
    , m_refreshRate(Settings_Instance()->m_refreshRate)
    , m_renderWidth(width)
    , m_renderHeight(height)
    , m_bitrateInMBits(30) { }

VideoEncoderNVENC::~VideoEncoderNVENC() { }

static bool SupportsSdr10Bit(NvEncoder& encoder) {
    return encoder.SupportsInputFormat(NV_ENC_CODEC_HEVC_GUID, NV_ENC_BUFFER_FORMAT_ABGR10)
        && encoder.GetCapabilityValue(NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_SUPPORT_10BIT_ENCODE);
}

extern "C" bool ProbeNvencSdr10Bit(unsigned int adapterIndex) {
    try {
        Microsoft::WRL::ComPtr<ID3D11Device> device;
        device.Attach(d3d_render_utils::CreateDevice(adapterIndex));
        NvEncoderD3D11 probe(device.Get(), 128, 128, NV_ENC_BUFFER_FORMAT_ABGR10, 0);
        if (SupportsSdr10Bit(probe)) return true;
        Warn("NVENC HEVC SDR: ABGR10 or 10-bit HEVC capability absent; keeping legacy 8->10 input.");
    } catch (const Exception& e) {
        Warn("NVENC HEVC SDR: adapter probe failed; keeping legacy 8->10 input: %s", e.what());
    } catch (const std::exception& e) {
        Warn("NVENC HEVC SDR: NVENC probe failed; keeping legacy 8->10 input: %s", e.what());
    }
    return false;
}

void VideoEncoderNVENC::Initialize() {
    //
    // Initialize Encoder
    //

    NV_ENC_BUFFER_FORMAT format
        = Settings_Instance()->m_enableHdr ? NV_ENC_BUFFER_FORMAT_NV12 : NV_ENC_BUFFER_FORMAT_ABGR;

    if (Settings_Instance()->m_use10bitEncoder) {
        if (m_codec == ALVR_CODEC_H264) {
            if (Settings_Instance()->m_enableHdr) {
                Error(
                    "NVENC H.264 does not support 10-bit HDR (P010) input; refusing NV12/P010 "
                    "surface mismatch.\n"
                );
                throw MakeException(
                    "NVENC H.264 does not support 10-bit HDR encoding (P010 texture mismatch)."
                );
            }
            Warn("NVENC H.264 does not support 10-bit encoding; using 8-bit.\n");
        } else if (Settings_Instance()->m_enableHdr) {
            format = NV_ENC_BUFFER_FORMAT_YUV420_10BIT;
        } else if (m_codec == ALVR_CODEC_HEVC && Settings_Instance()->m_sdr10bit) {
            format = NV_ENC_BUFFER_FORMAT_ABGR10;
        }
    }
    m_bufferFormat = format;

    Debug(
        "Initializing CNvEncoder. Width=%d Height=%d Format=%d\n",
        m_renderWidth,
        m_renderHeight,
        format
    );

    try {
        m_NvNecoder = std::make_shared<NvEncoderD3D11>(
            m_pD3DRender->GetDevice(), m_renderWidth, m_renderHeight, format, 0
        );
        if (format == NV_ENC_BUFFER_FORMAT_ABGR10 && !SupportsSdr10Bit(*m_NvNecoder)) {
            throw MakeException("Negotiated SDR10 ABGR10 is not supported on the streaming device.");
        }
    } catch (const NVENCException& e) {
        if (e.getErrorCode() == NV_ENC_ERR_INVALID_VERSION
            || e.getErrorCode() == NV_ENC_ERR_UNSUPPORTED_DEVICE) {
            Error(
                "NVENC 13.0 initialization failed (Code=%d): %s. NVENC 13.0 requires NVIDIA "
                "driver 570.0 or higher.\n",
                e.getErrorCode(),
                e.what()
            );
            throw MakeException(
                "NVENC 13.0 requires NVIDIA driver 570.0 or higher. (Code=%d %hs)",
                e.getErrorCode(),
                e.what()
            );
        }
        throw MakeException(
            "NvEnc NvEncoderD3D11 failed. Code=%d %hs\n", e.getErrorCode(), e.what()
        );
    }

    NV_ENC_INITIALIZE_PARAMS initializeParams = { NV_ENC_INITIALIZE_PARAMS_VER };
    NV_ENC_CONFIG encodeConfig = { NV_ENC_CONFIG_VER };
    initializeParams.encodeConfig = &encodeConfig;

    FillEncodeConfig(
        initializeParams,
        m_refreshRate,
        m_renderWidth,
        m_renderHeight,
        m_bitrateInMBits * 1'000'000L,
        true
    );
#ifdef ALVR_SLICE_STREAM_GPL
    if (m_sliceRingSlots > 1) {
        m_NvNecoder->SetMinSliceRingBuffers(m_sliceRingSlots);
    }
#endif
    try {
        m_NvNecoder->CreateEncoder(&initializeParams);
        if (format == NV_ENC_BUFFER_FORMAT_ABGR10) {
            Info("sdr_10bit_input=ABGR10(10->10), profile=Main10, vui=BT.709/sRGB/full");
        }
    } catch (const NVENCException& e) {
        if (e.getErrorCode() == NV_ENC_ERR_INVALID_VERSION
            || e.getErrorCode() == NV_ENC_ERR_UNSUPPORTED_DEVICE) {
            Error(
                "NVENC 13.0 CreateEncoder failed (Code=%d): %s. NVENC 13.0 requires NVIDIA driver "
                "570.0 or higher.\n",
                e.getErrorCode(),
                e.what()
            );
            throw MakeException(
                "NVENC 13.0 requires NVIDIA driver 570.0 or higher. (Code=%d %hs)",
                e.getErrorCode(),
                e.what()
            );
        }
        if (e.getErrorCode() == NV_ENC_ERR_INVALID_PARAM) {
            Error(
                "NvEnc CreateEncoder failed with NV_ENC_ERR_INVALID_PARAM (codec=%d): %s\n",
                m_codec,
                e.what()
            );
            throw MakeException(
                "NvEnc CreateEncoder failed (NV_ENC_ERR_INVALID_PARAM, codec=%d). Check GPU "
                "codec/driver support and NVENC settings. %hs",
                m_codec,
                e.what()
            );
        }
        throw MakeException("NvEnc CreateEncoder failed. Code=%d %hs", e.getErrorCode(), e.what());
    }

#ifdef ALVR_SLICE_STREAM_GPL
    if (m_sliceRingSlots > 1) {
        // Pre-clear registered NVENC input textures once so right/bottom macroblock alignment
        // padding strips never carry uninitialized VRAM contents.
        const uint32_t bufCount = m_NvNecoder->GetEncoderBufferCount();
        for (uint32_t s = 0; s < bufCount; ++s) {
            ID3D11Texture2D* tex
                = reinterpret_cast<ID3D11Texture2D*>(m_NvNecoder->GetInputFramePtr(s));
            if (!tex) {
                continue;
            }
            D3D11_TEXTURE2D_DESC desc = {};
            tex->GetDesc(&desc);
            if ((desc.BindFlags & D3D11_BIND_RENDER_TARGET) != 0 && desc.Format != DXGI_FORMAT_NV12
                && desc.Format != DXGI_FORMAT_P010) {
                Microsoft::WRL::ComPtr<ID3D11RenderTargetView> rtv;
                if (SUCCEEDED(m_pD3DRender->GetDevice()->CreateRenderTargetView(
                        tex, nullptr, rtv.GetAddressOf()
                    ))) {
                    const float black[4] = { 0.0f, 0.0f, 0.0f, 1.0f };
                    m_pD3DRender->GetContext()->ClearRenderTargetView(rtv.Get(), black);
                }
            }
        }
    }
    if (!m_NvNecoder->IsAsyncEncodeEnabled()) {
        Warn(
            "[slice-stream] NVENC async encode mode unavailable (%dx%d); slice waits may serialize.",
            m_renderWidth,
            m_renderHeight
        );
    }
#endif

    Debug("CNvEncoder is successfully initialized.\n");
}

void VideoEncoderNVENC::Shutdown() {
    std::vector<std::vector<uint8_t>> vPacket;
    if (m_NvNecoder)
        m_NvNecoder->EndEncode(vPacket);

    for (std::vector<uint8_t>& packet : vPacket) {
        if (fpOut) {
            fpOut.write(reinterpret_cast<char*>(packet.data()), packet.size());
        }
    }
    if (m_NvNecoder) {
        m_NvNecoder->DestroyEncoder();
        m_NvNecoder.reset();
    }

    Debug("CNvEncoder::Shutdown\n");

    if (fpOut) {
        fpOut.close();
    }
}

void VideoEncoderNVENC::Transmit(
    ID3D11Texture2D* pTexture, uint64_t presentationTime, uint64_t targetTimestampNs, bool insertIDR
) {
    if (!m_NvNecoder) {
        return;
    }
    auto params = GetDynamicEncoderParams();
    if (params.updated) {
        m_bitrateInMBits = params.bitrate_bps / 1'000'000;
        NV_ENC_INITIALIZE_PARAMS initializeParams = { NV_ENC_INITIALIZE_PARAMS_VER };
        NV_ENC_CONFIG encodeConfig = { NV_ENC_CONFIG_VER };
        initializeParams.encodeConfig = &encodeConfig;
        FillEncodeConfig(
            initializeParams,
            params.framerate,
            m_renderWidth,
            m_renderHeight,
            m_bitrateInMBits * 1'000'000L
        );
        NV_ENC_RECONFIGURE_PARAMS reconfigureParams = { NV_ENC_RECONFIGURE_PARAMS_VER };
        reconfigureParams.reInitEncodeParams = initializeParams;
        m_NvNecoder->Reconfigure(&reconfigureParams);
    }

    std::vector<std::vector<uint8_t>> vPacket;

    NV_ENC_PIC_PARAMS picParams = {};
    if (insertIDR) {
        Debug("Inserting IDR frame.\n");
        picParams.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR;
    }
    bool direct;
    try {
        direct = m_NvNecoder->TryEncodeDirect(pTexture, vPacket, &picParams);
    } catch (const NVENCException& e) {
        Error("Direct NVENC input failed: %s", e.what());
        m_NvNecoder->DestroyEncoder();
        m_NvNecoder.reset();
        ReportEncoderFailure();
        return;
    }
    if (!direct) {
        auto input = static_cast<ID3D11Texture2D*>(m_NvNecoder->GetNextInputFrame()->inputPtr);
        m_pD3DRender->GetContext()->CopyResource(input, pTexture);
        m_NvNecoder->EncodeFrame(vPacket, &picParams);
    }

    for (std::vector<uint8_t>& packet : vPacket) {
        uint8_t* buf = packet.data();
        int len = (int)packet.size();

        // NVENC's AV1 encoding includes a bunch of IVF wrapping,
        // so we need to strip it down to just the OBUs
        if (m_codec == ALVR_CODEC_AV1) {
            const uint8_t ivf_magic[4] = { 0x44, 0x4B, 0x49, 0x46 };
            if (len >= 4 && !memcmp(buf, ivf_magic, 4)) {
                buf += 32;
                len -= 32;
            }
            if (len <= 12) {
                continue;
            }
            buf += 12; // skip past the IVF packet size header thing
            len -= 12;
        }

        if (len <= 0) {
            continue;
        }

        if (fpOut) {
            fpOut.write(reinterpret_cast<char*>(buf), len);
        }

        ParseFrameNals(m_codec, buf, len, targetTimestampNs, insertIDR);
    }
}

#ifdef ALVR_SLICE_STREAM_GPL
namespace {

bool AreCopyCompatibleDxgiFormats(DXGI_FORMAT a, DXGI_FORMAT b) {
    if (a == b) {
        return true;
    }
    auto is_rgba8_family = [](DXGI_FORMAT fmt) {
        return fmt == DXGI_FORMAT_R8G8B8A8_UNORM || fmt == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
            || fmt == DXGI_FORMAT_R8G8B8A8_TYPELESS;
    };
    auto is_bgra8_family = [](DXGI_FORMAT fmt) {
        return fmt == DXGI_FORMAT_B8G8R8A8_UNORM || fmt == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
            || fmt == DXGI_FORMAT_B8G8R8A8_TYPELESS;
    };
    return (is_rgba8_family(a) && is_rgba8_family(b))
        || (is_bgra8_family(a) && is_bgra8_family(b));
}

} // namespace

ID3D11Texture2D*
VideoEncoderNVENC::AcquireDirectSliceInputTexture(uint32_t slotIndex, DXGI_FORMAT srcFormat) {
    if (!m_NvNecoder || m_sliceRingSlots < 2 || !m_NvNecoder->IsZeroOutputDelay()
        || m_NvNecoder->GetEncoderBufferCount() < m_sliceRingSlots) {
        return nullptr;
    }

    ID3D11Texture2D* tex
        = reinterpret_cast<ID3D11Texture2D*>(m_NvNecoder->GetInputFramePtr(slotIndex));
    if (!tex) {
        return nullptr;
    }

    D3D11_TEXTURE2D_DESC desc = {};
    tex->GetDesc(&desc);
    if (!AreCopyCompatibleDxgiFormats(desc.Format, srcFormat)
        || desc.Width != static_cast<UINT>(m_renderWidth)
        || desc.Height != static_cast<UINT>(m_renderHeight)) {
        return nullptr;
    }
    return tex;
}

void VideoEncoderNVENC::EmitSlicePackets(
    std::vector<std::vector<uint8_t>>& vPacket, const alvr_slice_stream::SliceEncodeRequest& req,
    const std::vector<uint64_t>* frameIndices
) {
    const uint64_t done_us = GetTimestampUs();
    const alvr_slice_stream::SliceEncodeStamp direct {
        req.frame_index, req.target_timestamp_ns, req.submit_time_us, req.insert_idr
    };
    for (size_t i = 0; i < vPacket.size(); ++i) {
        const auto* stamp = frameIndices ? m_sliceStamps.Find((*frameIndices)[i]) : &direct;
        if (!stamp) {
            Error("[slice-stream] NVENC output has no matching frame index");
            continue;
        }
        const uint32_t offset_us = (done_us >= stamp->submit_time_us)
            ? static_cast<uint32_t>(done_us - stamp->submit_time_us)
            : 0u;
        auto& packet = vPacket[i];
        uint8_t* buf = packet.data();
        int len = static_cast<int>(packet.size());

        if (m_codec == ALVR_CODEC_AV1) {
            const uint8_t ivf_magic[4] = { 0x44, 0x4B, 0x49, 0x46 };
            if (len >= 4 && !memcmp(buf, ivf_magic, 4)) {
                buf += 32;
                len -= 32;
            }
            if (len <= 12) {
                continue;
            }
            buf += 12;
            len -= 12;
        }

        if (len <= 0) {
            continue;
        }

        ParseSliceFrameNals(
            req.slice_id,
            req.slice_count,
            stamp->frame_index,
            req.encoded_width,
            req.encoded_height,
            m_codec,
            buf,
            len,
            stamp->target_timestamp_ns,
            stamp->insert_idr,
            offset_us
        );
    }
}

void VideoEncoderNVENC::TransmitDirectSliceInput(const alvr_slice_stream::SliceEncodeRequest& req) {
    if (req.reconfigure_bitrate && req.target_bps > 0) {
        const int fps = std::max(1, static_cast<int>(req.framerate));
        m_bitrateInMBits = std::max(1, static_cast<int>(req.target_bps / 1'000'000ULL));
        NV_ENC_INITIALIZE_PARAMS initializeParams = { NV_ENC_INITIALIZE_PARAMS_VER };
        NV_ENC_CONFIG encodeConfig = { NV_ENC_CONFIG_VER };
        initializeParams.encodeConfig = &encodeConfig;
        FillEncodeConfig(initializeParams, fps, m_renderWidth, m_renderHeight, req.target_bps);
        NV_ENC_RECONFIGURE_PARAMS reconfigureParams = { NV_ENC_RECONFIGURE_PARAMS_VER };
        reconfigureParams.reInitEncodeParams = initializeParams;
        std::unique_lock<std::mutex> lock;
        if (req.d3d_submit_mutex) {
            lock = std::unique_lock<std::mutex>(*req.d3d_submit_mutex);
        }
        m_NvNecoder->Reconfigure(&reconfigureParams);
    }

    std::vector<std::vector<uint8_t>> vPacket;
    NV_ENC_PIC_PARAMS picParams = {};
    if (req.insert_idr) {
        picParams.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR;
    }

    m_NvNecoder->EncodeFrameSplitSlot(vPacket, &picParams, req.d3d_submit_mutex, req.slot_index);
    EmitSlicePackets(vPacket, req);
}

void VideoEncoderNVENC::TransmitSlice(
    ID3D11Texture2D* pTexture, const alvr_slice_stream::SliceEncodeRequest& req
) {
    if (req.reconfigure_bitrate && req.target_bps > 0) {
        const int fps = std::max(1, static_cast<int>(req.framerate));
        m_bitrateInMBits = std::max(1, static_cast<int>(req.target_bps / 1'000'000ULL));
        NV_ENC_INITIALIZE_PARAMS initializeParams = { NV_ENC_INITIALIZE_PARAMS_VER };
        NV_ENC_CONFIG encodeConfig = { NV_ENC_CONFIG_VER };
        initializeParams.encodeConfig = &encodeConfig;
        FillEncodeConfig(
            initializeParams, fps, m_renderWidth, m_renderHeight, req.target_bps
        );
        NV_ENC_RECONFIGURE_PARAMS reconfigureParams = { NV_ENC_RECONFIGURE_PARAMS_VER };
        reconfigureParams.reInitEncodeParams = initializeParams;
        std::unique_lock<std::mutex> lock;
        if (req.d3d_submit_mutex) {
            lock = std::unique_lock<std::mutex>(*req.d3d_submit_mutex);
        }
        m_NvNecoder->Reconfigure(&reconfigureParams);
    }

    std::vector<std::vector<uint8_t>> vPacket;
    const NvEncInputFrame* encoderInputFrame = m_NvNecoder->GetNextInputFrame();
    ID3D11Texture2D* pInputTexture
        = reinterpret_cast<ID3D11Texture2D*>(encoderInputFrame->inputPtr);

    {
        std::unique_lock<std::mutex> lock;
        if (req.d3d_submit_mutex) {
            lock = std::unique_lock<std::mutex>(*req.d3d_submit_mutex);
        }
        m_pD3DRender->GetContext()->CopyResource(pInputTexture, pTexture);
    }

    NV_ENC_PIC_PARAMS picParams = {};
    if (req.insert_idr) {
        picParams.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR;
    }

    if (m_NvNecoder->IsZeroOutputDelay()) {
        m_NvNecoder->EncodeFrameSplit(vPacket, &picParams, req.d3d_submit_mutex);
        EmitSlicePackets(vPacket, req);
    } else {
        picParams.inputTimeStamp = req.frame_index;
        m_sliceStamps.Store(req);
        m_NvNecoder->EncodeFrameSplit(vPacket, &picParams, req.d3d_submit_mutex, &m_delayedFrameIndices);
        EmitSlicePackets(vPacket, req, &m_delayedFrameIndices);
    }
}
#endif

void VideoEncoderNVENC::FillEncodeConfig(
    NV_ENC_INITIALIZE_PARAMS& initializeParams,
    int refreshRate,
    int renderWidth,
    int renderHeight,
    uint64_t bitrate_bps,
    bool logFeatureSelection
) {
    auto& encodeConfig = *initializeParams.encodeConfig;

    GUID encoderGUID;
    switch (m_codec) {
    case ALVR_CODEC_H264:
        encoderGUID = NV_ENC_CODEC_H264_GUID;
        break;
    case ALVR_CODEC_HEVC:
        encoderGUID = NV_ENC_CODEC_HEVC_GUID;
        break;
    case ALVR_CODEC_AV1:
        encoderGUID = NV_ENC_CODEC_AV1_GUID;
        break;
    }

    GUID qualityPreset;
    // See recommended NVENC settings for low-latency encoding.
    // https://docs.nvidia.com/video-technologies/video-codec-sdk/nvenc-video-encoder-api-prog-guide/#recommended-nvenc-settings
    switch (Settings_Instance()->m_nvencQualityPreset) {
    case 7:
        qualityPreset = NV_ENC_PRESET_P7_GUID;
        break;
    case 6:
        qualityPreset = NV_ENC_PRESET_P6_GUID;
        break;
    case 5:
        qualityPreset = NV_ENC_PRESET_P5_GUID;
        break;
    case 4:
        qualityPreset = NV_ENC_PRESET_P4_GUID;
        break;
    case 3:
        qualityPreset = NV_ENC_PRESET_P3_GUID;
        break;
    case 2:
        qualityPreset = NV_ENC_PRESET_P2_GUID;
        break;
    case 1:
    default:
        qualityPreset = NV_ENC_PRESET_P1_GUID;
        break;
    }

    NV_ENC_TUNING_INFO tuningPreset
        = static_cast<NV_ENC_TUNING_INFO>(Settings_Instance()->m_nvencTuningPreset);

    m_NvNecoder->CreateDefaultEncoderParams(
        &initializeParams, encoderGUID, qualityPreset, tuningPreset
    );

    initializeParams.encodeWidth = initializeParams.darWidth = renderWidth;
    initializeParams.encodeHeight = initializeParams.darHeight = renderHeight;
    initializeParams.frameRateNum = refreshRate;
    initializeParams.frameRateDen = 1;

    if (Settings_Instance()->m_nvencRefreshRate != -1) {
        initializeParams.frameRateNum = Settings_Instance()->m_nvencRefreshRate;
    }

    initializeParams.enableWeightedPrediction
        = Settings_Instance()->m_nvencEnableWeightedPrediction;

    // 16 is recommended when using reference frame invalidation. But it has caused bad visual
    // quality. Now, use 0 (use default).
    uint32_t maxNumRefFrames = 0;
    uint32_t gopLength = NVENC_INFINITE_GOPLENGTH;

    if (Settings_Instance()->m_nvencMaxNumRefFrames != -1) {
        maxNumRefFrames = Settings_Instance()->m_nvencMaxNumRefFrames;
    }
    if (Settings_Instance()->m_nvencGopLength != -1) {
        gopLength = Settings_Instance()->m_nvencGopLength;
    }

    const NV_ENC_BIT_DEPTH surfaceInputBitDepth
        = (m_bufferFormat == NV_ENC_BUFFER_FORMAT_YUV420_10BIT
           || m_bufferFormat == NV_ENC_BUFFER_FORMAT_YUV444_10BIT
           || m_bufferFormat == NV_ENC_BUFFER_FORMAT_ABGR10
           || m_bufferFormat == NV_ENC_BUFFER_FORMAT_ARGB10
           || m_bufferFormat == NV_ENC_BUFFER_FORMAT_P210)
        ? NV_ENC_BIT_DEPTH_10
        : NV_ENC_BIT_DEPTH_8;

    switch (m_codec) {
    case ALVR_CODEC_H264: {
        auto& config = encodeConfig.encodeCodecConfig.h264Config;
        config.repeatSPSPPS = 1;
        config.enableIntraRefresh = Settings_Instance()->m_nvencEnableIntraRefresh;
        config.inputBitDepth = NV_ENC_BIT_DEPTH_8;
        config.outputBitDepth = NV_ENC_BIT_DEPTH_8;

        if (Settings_Instance()->m_nvencIntraRefreshPeriod != -1) {
            config.intraRefreshPeriod = Settings_Instance()->m_nvencIntraRefreshPeriod;
        }
        if (Settings_Instance()->m_nvencIntraRefreshCount != -1) {
            config.intraRefreshCnt = Settings_Instance()->m_nvencIntraRefreshCount;
        }

        switch (Settings_Instance()->m_entropyCoding) {
        case ALVR_CABAC:
            config.entropyCodingMode = NV_ENC_H264_ENTROPY_CODING_MODE_CABAC;
            break;
        case ALVR_CAVLC:
            config.entropyCodingMode = NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC;
            break;
        }

        config.maxNumRefFrames = maxNumRefFrames;
        config.idrPeriod = gopLength;

        if (Settings_Instance()->m_fillerData) {
            config.enableFillerDataInsertion = Settings_Instance()->m_rateControlMode == ALVR_CBR;
        }

        config.h264VUIParameters.videoSignalTypePresentFlag = 1;
        config.h264VUIParameters.videoFormat = NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
        config.h264VUIParameters.videoFullRangeFlag = 1;
        config.h264VUIParameters.colourDescriptionPresentFlag = 1;
        if (Settings_Instance()->m_enableHdr) {
            config.h264VUIParameters.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT2020;
            config.h264VUIParameters.transferCharacteristics
                = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SRGB;
            config.h264VUIParameters.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT2020_NCL;
        } else {
            config.h264VUIParameters.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
            config.h264VUIParameters.transferCharacteristics
                = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SRGB;
            config.h264VUIParameters.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT709;
        }
    } break;
    case ALVR_CODEC_HEVC: {
        auto& config = encodeConfig.encodeCodecConfig.hevcConfig;
        config.repeatSPSPPS = 1;
        config.enableIntraRefresh = Settings_Instance()->m_nvencEnableIntraRefresh;

        if (Settings_Instance()->m_nvencIntraRefreshPeriod != -1) {
            config.intraRefreshPeriod = Settings_Instance()->m_nvencIntraRefreshPeriod;
        }
        if (Settings_Instance()->m_nvencIntraRefreshCount != -1) {
            config.intraRefreshCnt = Settings_Instance()->m_nvencIntraRefreshCount;
        }

        config.maxNumRefFramesInDPB = maxNumRefFrames;
        config.idrPeriod = gopLength;

        config.inputBitDepth = surfaceInputBitDepth;
        config.outputBitDepth
            = Settings_Instance()->m_use10bitEncoder ? NV_ENC_BIT_DEPTH_10 : NV_ENC_BIT_DEPTH_8;
        if (config.outputBitDepth == NV_ENC_BIT_DEPTH_10) {
            encodeConfig.profileGUID = NV_ENC_HEVC_PROFILE_MAIN10_GUID;
        }
        if (logFeatureSelection && UsesHdrPq(*Settings_Instance())) {
            Info("NVENC HEVC HDR: P010 input, Main 10, BT.2020 NCL / ST.2084 / full range.\n");
        }
        if (logFeatureSelection && config.inputBitDepth == NV_ENC_BIT_DEPTH_8
            && config.outputBitDepth == NV_ENC_BIT_DEPTH_10) {
            Info(
                "NVENC HEVC: using 8-bit surface input passthrough to 10-bit output "
                "(inputBitDepth=8, outputBitDepth=10).\n"
            );
        }

        if (Settings_Instance()->m_fillerData) {
            config.enableFillerDataInsertion = Settings_Instance()->m_rateControlMode == ALVR_CBR;
        }

        config.hevcVUIParameters.videoSignalTypePresentFlag = 1;
        config.hevcVUIParameters.videoFormat = NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
        config.hevcVUIParameters.videoFullRangeFlag = 1;
        config.hevcVUIParameters.colourDescriptionPresentFlag = 1;
        if (Settings_Instance()->m_enableHdr) {
            config.hevcVUIParameters.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT2020;
            config.hevcVUIParameters.transferCharacteristics = UsesHdrPq(*Settings_Instance())
                ? NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SMPTE2084
                : NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SRGB;
            config.hevcVUIParameters.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT2020_NCL;
        } else {
            config.hevcVUIParameters.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
            config.hevcVUIParameters.transferCharacteristics
                = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SRGB;
            config.hevcVUIParameters.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT709;
        }
    } break;
    case ALVR_CODEC_AV1: {
        auto& config = encodeConfig.encodeCodecConfig.av1Config;
        config.repeatSeqHdr = 1;
        config.enableIntraRefresh = Settings_Instance()->m_nvencEnableIntraRefresh;

        if (Settings_Instance()->m_nvencIntraRefreshPeriod != -1) {
            config.intraRefreshPeriod = Settings_Instance()->m_nvencIntraRefreshPeriod;
        }
        if (Settings_Instance()->m_nvencIntraRefreshCount != -1) {
            config.intraRefreshCnt = Settings_Instance()->m_nvencIntraRefreshCount;
        }

        config.maxNumRefFramesInDPB = maxNumRefFrames;
        config.idrPeriod = gopLength;

        config.inputBitDepth = surfaceInputBitDepth;
        config.outputBitDepth
            = Settings_Instance()->m_use10bitEncoder ? NV_ENC_BIT_DEPTH_10 : NV_ENC_BIT_DEPTH_8;
        if (logFeatureSelection && config.inputBitDepth == NV_ENC_BIT_DEPTH_8
            && config.outputBitDepth == NV_ENC_BIT_DEPTH_10) {
            Info(
                "NVENC AV1: using 8-bit surface input passthrough to 10-bit output "
                "(inputBitDepth=8, outputBitDepth=10).\n"
            );
        }

        if (Settings_Instance()->m_fillerData) {
            config.enableBitstreamPadding = Settings_Instance()->m_rateControlMode == ALVR_CBR;
        }

        config.chromaFormatIDC = 1; // 4:2:0, 4:4:4 currently not supported
        config.colorRange = 1;
        if (Settings_Instance()->m_enableHdr) {
            config.colorPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT2020;
            config.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SRGB;
            config.matrixCoefficients = NV_ENC_VUI_MATRIX_COEFFS_BT2020_NCL;
        } else {
            config.colorPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
            config.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SRGB;
            config.matrixCoefficients = NV_ENC_VUI_MATRIX_COEFFS_BT709;
        }
    } break;
    }

    // Disable automatic IDR insertion by NVENC. We need to manually insert IDR when packet is
    // dropped if don't use reference frame invalidation.
    encodeConfig.gopLength = gopLength;
    encodeConfig.frameIntervalP = 1;

    if (Settings_Instance()->m_nvencPFrameStrategy != -1) {
        encodeConfig.frameIntervalP = Settings_Instance()->m_nvencPFrameStrategy;
    }

    switch (Settings_Instance()->m_rateControlMode) {
    case ALVR_CBR:
        encodeConfig.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CBR;
        break;
    case ALVR_VBR:
        encodeConfig.rcParams.rateControlMode = NV_ENC_PARAMS_RC_VBR;
        break;
    }
    encodeConfig.rcParams.multiPass
        = static_cast<NV_ENC_MULTI_PASS>(Settings_Instance()->m_nvencMultiPass);
    encodeConfig.rcParams.lowDelayKeyFrameScale = 1;
#ifdef ALVR_SLICE_STREAM_GPL
    if (m_sliceRingSlots > 1) {
        // Guarantee zero lookahead / zero frame-reorder queue delay in sliced mode.
        encodeConfig.rcParams.enableLookahead = 0;
        encodeConfig.rcParams.lookaheadDepth = 0;
    }
#endif

    if (Settings_Instance()->m_nvencLowDelayKeyFrameScale != -1) {
        encodeConfig.rcParams.lowDelayKeyFrameScale
            = Settings_Instance()->m_nvencLowDelayKeyFrameScale;
    }

    uint32_t maxFrameSize = static_cast<uint32_t>(bitrate_bps / refreshRate);
    Debug("VideoEncoderNVENC: maxFrameSize=%d bits\n", maxFrameSize);
    encodeConfig.rcParams.vbvBufferSize = maxFrameSize * 1.1;
    encodeConfig.rcParams.vbvInitialDelay = maxFrameSize * 1.1;
    encodeConfig.rcParams.maxBitRate = static_cast<uint32_t>(bitrate_bps);
    encodeConfig.rcParams.averageBitRate = static_cast<uint32_t>(bitrate_bps);
    if (Settings_Instance()->m_nvencAdaptiveQuantizationMode == SpatialAQ) {
        encodeConfig.rcParams.enableAQ = 1;
    } else if (Settings_Instance()->m_nvencAdaptiveQuantizationMode == TemporalAQ) {
        encodeConfig.rcParams.enableTemporalAQ = 1;
    }

    if (Settings_Instance()->m_nvencRateControlMode != -1) {
        const auto rcMode = Settings_Instance()->m_nvencRateControlMode;
        if (rcMode == NV_ENC_PARAMS_RC_CONSTQP || rcMode == NV_ENC_PARAMS_RC_VBR
            || rcMode == NV_ENC_PARAMS_RC_CBR) {
            encodeConfig.rcParams.rateControlMode = static_cast<NV_ENC_PARAMS_RC_MODE>(rcMode);
        } else if (logFeatureSelection) {
            Warn(
                "NVENC rate control override %lld is unsupported in NVENC 13.0 (valid: "
                "0=CONSTQP, 1=VBR, 2=CBR); keeping rateControlMode=%d.\n",
                rcMode,
                static_cast<int>(encodeConfig.rcParams.rateControlMode)
            );
        }
    }
    if (Settings_Instance()->m_nvencRcBufferSize != -1) {
        encodeConfig.rcParams.vbvBufferSize = Settings_Instance()->m_nvencRcBufferSize;
    }
    if (Settings_Instance()->m_nvencRcInitialDelay != -1) {
        encodeConfig.rcParams.vbvInitialDelay = Settings_Instance()->m_nvencRcInitialDelay;
    }
    if (Settings_Instance()->m_nvencRcMaxBitrate != -1) {
        encodeConfig.rcParams.maxBitRate = Settings_Instance()->m_nvencRcMaxBitrate;
    }
    if (Settings_Instance()->m_nvencRcAverageBitrate != -1) {
        encodeConfig.rcParams.averageBitRate = Settings_Instance()->m_nvencRcAverageBitrate;
    }

    // Strategy B: Forced 2-Way Split-Frame Encoding (SFE) on multi-engine GPUs.
    uint32_t activeSliceMode = 0;
    uint32_t activeChromaFormatIDC = 1;
    switch (m_codec) {
    case ALVR_CODEC_H264:
        activeSliceMode = encodeConfig.encodeCodecConfig.h264Config.sliceMode;
        activeChromaFormatIDC = encodeConfig.encodeCodecConfig.h264Config.chromaFormatIDC;
        break;
    case ALVR_CODEC_HEVC:
        activeSliceMode = encodeConfig.encodeCodecConfig.hevcConfig.sliceMode;
        activeChromaFormatIDC = encodeConfig.encodeCodecConfig.hevcConfig.chromaFormatIDC;
        break;
    case ALVR_CODEC_AV1:
        activeSliceMode = 0;
        activeChromaFormatIDC = encodeConfig.encodeCodecConfig.av1Config.chromaFormatIDC;
        break;
    }

#ifdef ALVR_SLICE_STREAM_GPL
    const bool customSlicePoolActive
        = (m_sliceRingSlots > 1) || Settings_Instance()->m_sliceConfig.enabled;
#else
    const bool customSlicePoolActive = false;
#endif

    if (m_codec != ALVR_CODEC_HEVC && m_codec != ALVR_CODEC_AV1) {
        // Split encoding is not applicable to H.264; keep zero default (NV_ENC_SPLIT_AUTO_MODE = 0)
        // rather than sending NV_ENC_SPLIT_DISABLE_MODE (15).
        initializeParams.splitEncodeMode = NV_ENC_SPLIT_AUTO_MODE;
        if (logFeatureSelection) {
            Info(
                "NVENC Split-Frame Encoding: not applicable to codec=%d; keeping default "
                "NV_ENC_SPLIT_AUTO_MODE (0).\n",
                m_codec
            );
        }
    } else if (!Settings_Instance()->m_nvencEnableSplitFrameEncoding) {
        initializeParams.splitEncodeMode = NV_ENC_SPLIT_DISABLE_MODE;
        if (logFeatureSelection) {
            Info(
                "NVENC Split-Frame Encoding: disabled by user setting "
                "(NV_ENC_SPLIT_DISABLE_MODE).\n"
            );
        }
    } else if (customSlicePoolActive || activeSliceMode != 0) {
        initializeParams.splitEncodeMode = NV_ENC_SPLIT_DISABLE_MODE;
        if (logFeatureSelection) {
            Info(
                "NVENC Split-Frame Encoding: disabled (NV_ENC_SPLIT_DISABLE_MODE) because %s.\n",
                customSlicePoolActive ? "custom multi-session slice streaming is active"
                                      : "custom sliceMode is non-zero"
            );
        }
    } else if (activeChromaFormatIDC != 1) {
        initializeParams.splitEncodeMode = NV_ENC_SPLIT_AUTO_MODE;
        if (logFeatureSelection) {
            Info(
                "NVENC Split-Frame Encoding: fallback to NV_ENC_SPLIT_AUTO_MODE "
                "(chromaFormatIDC=%u is not YUV 4:2:0).\n",
                activeChromaFormatIDC
            );
        }
    } else if (m_codec == ALVR_CODEC_HEVC && initializeParams.enableWeightedPrediction != 0) {
        initializeParams.splitEncodeMode = NV_ENC_SPLIT_AUTO_MODE;
        if (logFeatureSelection) {
            Info(
                "NVENC Split-Frame Encoding: fallback to NV_ENC_SPLIT_AUTO_MODE "
                "(mutually exclusive with HEVC weighted prediction).\n"
            );
        }
    } else {
        int numEngines = 0;
        const bool capsOk = m_NvNecoder->TryGetCapabilityValue(
            encoderGUID, NV_ENC_CAPS_NUM_ENCODER_ENGINES, numEngines
        );
        if (!capsOk || numEngines < 2) {
            initializeParams.splitEncodeMode = NV_ENC_SPLIT_AUTO_MODE;
            if (logFeatureSelection) {
                Info(
                    "NVENC Split-Frame Encoding: fallback to NV_ENC_SPLIT_AUTO_MODE (%s, "
                    "engines=%d).\n",
                    capsOk ? "GPU has fewer than 2 NVENC engines"
                           : "NV_ENC_CAPS_NUM_ENCODER_ENGINES query failed",
                    numEngines
                );
            }
        } else {
            initializeParams.splitEncodeMode = NV_ENC_SPLIT_TWO_FORCED_MODE;
            if (logFeatureSelection) {
                Info(
                    "NVENC Split-Frame Encoding: enabled NV_ENC_SPLIT_TWO_FORCED_MODE "
                    "(engines=%d, codec=%d).\n",
                    numEngines,
                    m_codec
                );
            }
        }
    }

    // Strategy C: HEVC Unidirectional B-Frames (experimental, zero reorder delay).
    initializeParams.enableUniDirectionalB = 0;
    if (Settings_Instance()->m_nvencEnableUnidirectionalB) {
        const bool isLowLatencyTuning
            = (initializeParams.tuningInfo == NV_ENC_TUNING_INFO_LOW_LATENCY
               || initializeParams.tuningInfo == NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY);
        if (m_codec != ALVR_CODEC_HEVC) {
            if (logFeatureSelection) {
                Warn(
                    "NVENC Unidirectional B-Frames: skipped because codec=%d is not HEVC.\n",
                    m_codec
                );
            }
        } else if (!isLowLatencyTuning || encodeConfig.frameIntervalP != 1) {
            if (logFeatureSelection) {
                Warn(
                    "NVENC Unidirectional B-Frames: skipped because tuningInfo=%d must be "
                    "LOW_LATENCY/ULTRA_LOW_LATENCY and frameIntervalP=%d must be 1.\n",
                    static_cast<int>(initializeParams.tuningInfo),
                    encodeConfig.frameIntervalP
                );
            }
        } else if (encodeConfig.encodeCodecConfig.hevcConfig.enableIntraRefresh != 0) {
            if (logFeatureSelection) {
                Warn(
                    "NVENC Unidirectional B-Frames: skipped because HEVC intra refresh is "
                    "enabled.\n"
                );
            }
        } else if (initializeParams.enableWeightedPrediction != 0) {
            if (logFeatureSelection) {
                Warn(
                    "NVENC Unidirectional B-Frames: skipped because weighted prediction is "
                    "enabled.\n"
                );
            }
        } else {
            int supportUniB = 0;
            const bool capsOk = m_NvNecoder->TryGetCapabilityValue(
                NV_ENC_CODEC_HEVC_GUID, NV_ENC_CAPS_SUPPORT_UNIDIRECTIONAL_B, supportUniB
            );
            if (!capsOk || supportUniB <= 0) {
                if (logFeatureSelection) {
                    Warn(
                        "NVENC Unidirectional B-Frames: skipped because %s (value=%d).\n",
                        capsOk ? "GPU/driver reports NV_ENC_CAPS_SUPPORT_UNIDIRECTIONAL_B=0"
                               : "NV_ENC_CAPS_SUPPORT_UNIDIRECTIONAL_B query failed",
                        supportUniB
                    );
                }
            } else {
                initializeParams.enableUniDirectionalB = 1;
                if (logFeatureSelection) {
                    Info(
                        "NVENC Unidirectional B-Frames: enabled for HEVC "
                        "(tuningInfo=%d, frameIntervalP=%d).\n",
                        static_cast<int>(initializeParams.tuningInfo),
                        encodeConfig.frameIntervalP
                    );
                }
            }
        }
    }
}
