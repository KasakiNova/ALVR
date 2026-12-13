#include "VideoEncoderVPL.h"
#include "alvr_server/Logger.h"
#include "alvr_server/Utils.h"
#include "alvr_server/Settings.h"
#ifdef ALVR_SLICE_STREAM_GPL
#include <algorithm>
#endif

#define VPLVERSION(major, minor) (major << 16 | minor)
#define MAJOR_API_VERSION_REQUIRED 2
#define MINOR_API_VERSION_REQUIRED 9
#define WAIT_100_MILLISECONDS 100
#define ALIGN16(value) (((value + 15) >> 4) << 4)
#define ERROR_THROW(msg, ...)                                                                      \
    {                                                                                              \
        Error("VPL: " msg "\n", __VA_ARGS__);                                                      \
        throw MakeException("VPL: " msg, __VA_ARGS__);                                             \
    }

#define VPL_LOG(fn, msg, ...) fn("VPL: " msg "\n", __VA_ARGS__)
#define VPL_DEBUG(msg, ...) VPL_LOG(Debug, msg, __VA_ARGS__)
#define VPL_WARN(msg, ...) VPL_LOG(Warn, msg, __VA_ARGS__)
#define VPL_INFO(msg, ...) VPL_LOG(Info, msg, __VA_ARGS__)

#define VERIFY(expr, msg)                                                                          \
    if (!(expr))                                                                                   \
    ERROR_THROW("%s. %s", msg, #expr)
#define VPL_VERIFY(expr)                                                                           \
    {                                                                                              \
        mfxStatus res = expr;                                                                      \
        if (res != MFX_ERR_NONE)                                                                   \
            ERROR_THROW("\"%s\" failed with %d", #expr, res);                                      \
    }

VideoEncoderVPL::VideoEncoderVPL(std::shared_ptr<CD3DRender> pD3DRender, int width, int height)
    : m_pD3DRender(pD3DRender)
    , m_renderWidth(width)
    , m_renderHeight(height)
    , m_bitrateInMBits(30) {
    VPL_DEBUG("constructed");
}

VideoEncoderVPL::~VideoEncoderVPL() { VPL_DEBUG("destructed"); }

void VideoEncoderVPL::Initialize() {
    VPL_DEBUG("initialize");

    ChooseParams();
    InitTransferTex();
    InitVpl();
    InitVplEncode();

    // Prepare output bitstream
    m_vplBitstream.MaxLength = m_renderWidth * m_renderHeight * 8;
    m_vplBitstream.Data = (mfxU8*)calloc(m_vplBitstream.MaxLength, sizeof(mfxU8));
}

void VideoEncoderVPL::Shutdown() {
    VPL_DEBUG("shutdown");

    if (m_vplSession) {
        MFXVideoENCODE_Close(m_vplSession);
        MFXClose(m_vplSession);
        m_vplSession = nullptr;
    }

    if (m_vplBitstream.Data) {
        free(m_vplBitstream.Data);
        m_vplBitstream.Data = nullptr;
    }

    if (m_vplLoader) {
        MFXUnload(m_vplLoader);
        m_vplLoader = nullptr;
    }
}

void VideoEncoderVPL::Transmit(
    ID3D11Texture2D* pTexture, uint64_t presentationTime, uint64_t targetTimestampNs, bool insertIDR
) {
    // VPL_DEBUG("transmit");

    auto dynParams = GetDynamicEncoderParams();
    if (dynParams.updated) {
        m_vplEncodeParams.mfx.TargetKbps = dynParams.bitrate_bps / 1000;
        MFXVideoENCODE_Reset(m_vplSession, &m_vplEncodeParams);
    }

    struct SurfaceGuard {
        mfxFrameSurface1* surface = nullptr;
        ~SurfaceGuard() {
            if (surface) {
                surface->FrameInterface->Release(surface);
            }
        }
    };

    SurfaceGuard encSurface { VplImportTexture(pTexture) };
    if (!encSurface.surface) {
        return;
    }

    mfxEncodeCtrl encodeCtrl = {};
    encodeCtrl.FrameType = insertIDR ? MFX_FRAMETYPE_IDR : 0;

    mfxStatus sts = MFX_ERR_NONE;
    mfxSyncPoint syncp = nullptr;
    constexpr int MAX_BUSY_RETRIES = 100;
    int busyRetries = 0;

    do {
        sts = MFXVideoENCODE_EncodeFrameAsync(
            m_vplSession, &encodeCtrl, encSurface.surface, &m_vplBitstream, &syncp
        );
        if (sts == MFX_WRN_DEVICE_BUSY) {
            VPL_DEBUG("device busy");
            if (++busyRetries >= MAX_BUSY_RETRIES) {
                VPL_WARN("device busy timeout, dropping frame");
                return;
            }
            Sleep(1);
        }
    } while (sts == MFX_WRN_DEVICE_BUSY);

    if (sts == MFX_ERR_MORE_DATA) {
        return;
    } else if (sts == MFX_ERR_NOT_ENOUGH_BUFFER) {
        ERROR_THROW("not enough buffer");
    } else if (sts == MFX_ERR_DEVICE_LOST) {
        ERROR_THROW("device lost");
    } else if (sts < MFX_ERR_NONE) {
        ERROR_THROW("unknown encoding status %d", sts);
    }

    if (syncp) {
        // Encode output is not available on CPU until sync operation completes
        do {
            sts = MFXVideoCORE_SyncOperation(m_vplSession, syncp, WAIT_100_MILLISECONDS);
        } while (sts == MFX_WRN_IN_EXECUTION);

        if (sts == MFX_ERR_NONE) {
            ParseFrameNals(
                m_codec,
                reinterpret_cast<uint8_t*>(m_vplBitstream.Data + m_vplBitstream.DataOffset),
                m_vplBitstream.DataLength,
                targetTimestampNs,
                insertIDR
            );
            m_vplBitstream.DataOffset = 0;
            m_vplBitstream.DataLength = 0;
        } else {
            VPL_WARN("SyncOperation returned status %d", sts);
        }
    }
}

#ifdef ALVR_SLICE_STREAM_GPL
void VideoEncoderVPL::TransmitSlice(
    ID3D11Texture2D* pTexture, const alvr_slice_stream::SliceEncodeRequest& req
) {
    if (req.reconfigure_bitrate && req.target_bps > 0) {
        m_vplEncodeParams.mfx.TargetKbps = static_cast<mfxU16>(
            std::clamp<uint64_t>(req.target_bps / 1000ULL, 1ULL, 65535ULL)
        );
        MFXVideoENCODE_Reset(m_vplSession, &m_vplEncodeParams);
    }

    struct SurfaceGuard {
        mfxFrameSurface1* surface = nullptr;
        ~SurfaceGuard() {
            if (surface) {
                surface->FrameInterface->Release(surface);
            }
        }
    };

    mfxFrameSurface1* rawSurface = nullptr;
    {
        std::unique_lock<std::mutex> lock;
        if (req.d3d_submit_mutex) {
            lock = std::unique_lock<std::mutex>(*req.d3d_submit_mutex);
        }
        rawSurface = VplImportTexture(pTexture);
    }

    SurfaceGuard encSurface { rawSurface };
    if (!encSurface.surface) {
        return;
    }
    encSurface.surface->Data.TimeStamp = req.frame_index;
    m_sliceStamps.Store(req);

    mfxEncodeCtrl encodeCtrl = {};
    encodeCtrl.FrameType = req.insert_idr ? MFX_FRAMETYPE_IDR : 0;

    mfxStatus sts = MFX_ERR_NONE;
    mfxSyncPoint syncp = nullptr;
    constexpr int MAX_BUSY_RETRIES = 100;
    int busyRetries = 0;

    do {
        sts = MFXVideoENCODE_EncodeFrameAsync(
            m_vplSession, &encodeCtrl, encSurface.surface, &m_vplBitstream, &syncp
        );
        if (sts == MFX_WRN_DEVICE_BUSY) {
            if (++busyRetries >= MAX_BUSY_RETRIES) {
                VPL_WARN("device busy timeout, dropping slice frame");
                return;
            }
            Sleep(1);
        }
    } while (sts == MFX_WRN_DEVICE_BUSY);

    if (sts == MFX_ERR_MORE_DATA) {
        return;
    } else if (sts == MFX_ERR_NOT_ENOUGH_BUFFER) {
        ERROR_THROW("not enough buffer");
    } else if (sts == MFX_ERR_DEVICE_LOST) {
        ERROR_THROW("device lost");
    } else if (sts < MFX_ERR_NONE) {
        ERROR_THROW("unknown encoding status %d", sts);
    }

    if (syncp) {
        do {
            sts = MFXVideoCORE_SyncOperation(m_vplSession, syncp, WAIT_100_MILLISECONDS);
        } while (sts == MFX_WRN_IN_EXECUTION);

        if (sts == MFX_ERR_NONE) {
            const auto* stamp = m_sliceStamps.Find(m_vplBitstream.TimeStamp);
            if (!stamp) {
                m_vplBitstream.DataOffset = 0;
                m_vplBitstream.DataLength = 0;
                VPL_WARN("slice output has no matching frame index");
                return;
            }
            const uint64_t done_us = GetTimestampUs();
            const uint32_t offset_us = (done_us >= stamp->submit_time_us)
                ? static_cast<uint32_t>(done_us - stamp->submit_time_us)
                : 0u;
            ParseSliceFrameNals(
                req.slice_id,
                req.slice_count,
                stamp->frame_index,
                req.encoded_width,
                req.encoded_height,
                m_codec,
                reinterpret_cast<uint8_t*>(m_vplBitstream.Data + m_vplBitstream.DataOffset),
                static_cast<int>(m_vplBitstream.DataLength),
                stamp->target_timestamp_ns,
                stamp->insert_idr,
                offset_us
            );
            m_vplBitstream.DataOffset = 0;
            m_vplBitstream.DataLength = 0;
        } else {
            VPL_WARN("SyncOperation returned status %d", sts);
        }
    }
}
#endif

void VideoEncoderVPL::InitTransferTex() {
    D3D11_TEXTURE2D_DESC transferTexDesc = { UINT(m_renderWidth),
                                             UINT(m_renderHeight),
                                             1,
                                             1,
                                             m_dxColorFormat,
                                             { 1, 0 },
                                             D3D11_USAGE_DEFAULT,
                                             D3D11_BIND_SHADER_RESOURCE,
                                             0,
                                             D3D11_RESOURCE_MISC_SHARED };

    HRESULT hr
        = m_pD3DRender->GetDevice()->CreateTexture2D(&transferTexDesc, nullptr, &m_transferTex);
    if (FAILED(hr))
        ERROR_THROW("failed to create transfer texture HR=%p %ls", hr, GetErrorStr(hr).c_str());
}

void VideoEncoderVPL::InitVpl() {
    m_vplLoader = MFXLoad();
    VERIFY(m_vplLoader != nullptr, "MFXLoad failed -- is implementation in path?");

    CheckVPLConfig();

    VPL_VERIFY(MFXCreateSession(m_vplLoader, 0, &m_vplSession));
    VPL_VERIFY(
        MFXVideoCORE_SetHandle(m_vplSession, MFX_HANDLE_D3D11_DEVICE, m_pD3DRender->GetDevice())
    );

    LogImplementationInfo();

    // Get interface for ImportFrameSurface
    VPL_VERIFY(MFXGetMemoryInterface(m_vplSession, &m_vplMemoryInterface));
    VERIFY(m_vplMemoryInterface != nullptr, "MFXGetMemoryInterface failed");
}

void VideoEncoderVPL::InitVplEncode() {
    m_vplEncodeParams = {};
    m_vplEncodeParams.IOPattern = MFX_IOPATTERN_IN_VIDEO_MEMORY;
    m_vplEncodeParams.mfx.LowPower = MFX_CODINGOPTION_ON;
    m_vplEncodeParams.AsyncDepth = 1;
    m_vplEncodeParams.mfx.GopRefDist = 1; // Disable B-frames for zero-reorder low latency
    m_vplEncodeParams.mfx.CodecId = m_vplCodec;
    m_vplEncodeParams.mfx.CodecProfile = m_vplCodecProfile;
    m_vplEncodeParams.mfx.TargetUsage = m_vplQualityPreset;
    m_vplEncodeParams.mfx.TargetKbps = m_bitrateInMBits * 1000;
    m_vplEncodeParams.mfx.RateControlMethod = m_vplRateControlMode;
    m_vplEncodeParams.mfx.FrameInfo.FrameRateExtN = m_refreshRate;
    m_vplEncodeParams.mfx.FrameInfo.FrameRateExtD = 1;
    m_vplEncodeParams.mfx.FrameInfo.FourCC = m_vplColorFormat;
    m_vplEncodeParams.mfx.FrameInfo.ChromaFormat = m_vplChromaFormat;
    m_vplEncodeParams.mfx.FrameInfo.CropW = m_renderWidth;
    m_vplEncodeParams.mfx.FrameInfo.CropH = m_renderHeight;
    m_vplEncodeParams.mfx.FrameInfo.Width = ALIGN16(m_renderWidth);
    m_vplEncodeParams.mfx.FrameInfo.Height = ALIGN16(m_renderHeight);

    m_vplExtCodingOption = {};
    m_vplExtCodingOption.Header.BufferId = MFX_EXTBUFF_CODING_OPTION;
    m_vplExtCodingOption.Header.BufferSz = sizeof(m_vplExtCodingOption);
    m_vplExtCodingOption.MaxDecFrameBuffering = 1;

    m_vplExtCodingOption2 = {};
    m_vplExtCodingOption2.Header.BufferId = MFX_EXTBUFF_CODING_OPTION2;
    m_vplExtCodingOption2.Header.BufferSz = sizeof(m_vplExtCodingOption2);
    m_vplExtCodingOption2.LookAheadDepth = 0;

    m_vplExtCodingOption3 = {};
    m_vplExtCodingOption3.Header.BufferId = MFX_EXTBUFF_CODING_OPTION3;
    m_vplExtCodingOption3.Header.BufferSz = sizeof(m_vplExtCodingOption3);
    m_vplExtCodingOption3.LowDelayBRC = MFX_CODINGOPTION_ON;

    // Probe each extension buffer independently so drivers/codecs (e.g. AV1 or older iGPUs)
    // that reject a specific ext buffer fall back cleanly instead of failing Init.
    m_vplExtBuffers.clear();
    auto probeExtBuffer = [&](mfxExtBuffer* extBuf, const char* name) {
        mfxExtCodingOption savedOpt1 = m_vplExtCodingOption;
        mfxExtCodingOption2 savedOpt2 = m_vplExtCodingOption2;
        mfxExtCodingOption3 savedOpt3 = m_vplExtCodingOption3;

        m_vplExtBuffers.push_back(extBuf);
        mfxVideoParam probeParams = m_vplEncodeParams;
        probeParams.ExtParam = m_vplExtBuffers.data();
        probeParams.NumExtParam = static_cast<mfxU16>(m_vplExtBuffers.size());

        mfxStatus probeSts = MFXVideoENCODE_Query(m_vplSession, &probeParams, &probeParams);
        if (probeSts < MFX_ERR_NONE) {
            VPL_WARN("ext buffer %s unsupported (%d), omitting", name, probeSts);
            m_vplExtBuffers.pop_back();
            m_vplExtCodingOption = savedOpt1;
            m_vplExtCodingOption2 = savedOpt2;
            m_vplExtCodingOption3 = savedOpt3;
        }
    };

    probeExtBuffer(&m_vplExtCodingOption.Header, "CodingOption");
    probeExtBuffer(&m_vplExtCodingOption2.Header, "CodingOption2");
    probeExtBuffer(&m_vplExtCodingOption3.Header, "CodingOption3");

#ifdef ALVR_SLICE_STREAM_GPL
    m_vplExtVideoSignalInfo = {};
    m_vplExtVideoSignalInfo.Header.BufferId = MFX_EXTBUFF_VIDEO_SIGNAL_INFO;
    m_vplExtVideoSignalInfo.Header.BufferSz = sizeof(m_vplExtVideoSignalInfo);
    m_vplExtVideoSignalInfo.VideoFormat = 5; // Unspecified
    m_vplExtVideoSignalInfo.VideoFullRange = 1;
    m_vplExtVideoSignalInfo.ColourDescriptionPresent = 1;
    if (Settings_Instance()->m_enableHdr) {
        m_vplExtVideoSignalInfo.ColourPrimaries = 9; // BT.2020
        m_vplExtVideoSignalInfo.TransferCharacteristics = UsesHdrPq(*Settings_Instance()) ? 16 : 13;
        m_vplExtVideoSignalInfo.MatrixCoefficients = 9; // BT.2020 NCL
    } else {
        m_vplExtVideoSignalInfo.ColourPrimaries = 1; // BT.709
        m_vplExtVideoSignalInfo.TransferCharacteristics = 13; // sRGB
        m_vplExtVideoSignalInfo.MatrixCoefficients = 1; // BT.709
    }
    probeExtBuffer(&m_vplExtVideoSignalInfo.Header, "VideoSignalInfo");
#endif

    if (!m_vplExtBuffers.empty()) {
        m_vplEncodeParams.ExtParam = m_vplExtBuffers.data();
        m_vplEncodeParams.NumExtParam = static_cast<mfxU16>(m_vplExtBuffers.size());
    }

    mfxStatus sts = MFXVideoENCODE_Query(m_vplSession, &m_vplEncodeParams, &m_vplEncodeParams);
    switch (sts) {
    case MFX_WRN_INCOMPATIBLE_VIDEO_PARAM:
        VPL_WARN("incompatible video params, auto-correcting");
        break;

    case MFX_WRN_PARTIAL_ACCELERATION:
        VPL_WARN("partial acceleration");
        break;

    case MFX_ERR_UNSUPPORTED:
        ERROR_THROW("query unsupported");
    }

    // Initialize ENCODE
    VPL_VERIFY(MFXVideoENCODE_Init(m_vplSession, &m_vplEncodeParams));
}

mfxFrameSurface1* VideoEncoderVPL::TryImportSurface(
    ID3D11Texture2D* texture, mfxU32 surfaceFlags, mfxStatus* outStatus
) {
    mfxSurfaceD3D11Tex2D extSurfD3D11 = {};
    extSurfD3D11.SurfaceInterface.Header.SurfaceType = MFX_SURFACE_TYPE_D3D11_TEX2D;
    extSurfD3D11.SurfaceInterface.Header.SurfaceFlags = surfaceFlags;
    extSurfD3D11.SurfaceInterface.Header.StructSize = sizeof(mfxSurfaceD3D11Tex2D);
    extSurfD3D11.texture2D = texture;

    mfxFrameSurface1* encSurface = nullptr;
    mfxStatus sts = m_vplMemoryInterface->ImportFrameSurface(
        m_vplMemoryInterface,
        MFX_SURFACE_COMPONENT_ENCODE,
        &extSurfD3D11.SurfaceInterface.Header,
        &encSurface
    );
    if (outStatus) {
        *outStatus = sts;
    }
    return (sts == MFX_ERR_NONE) ? encSurface : nullptr;
}

mfxFrameSurface1* VideoEncoderVPL::VplImportTexture(ID3D11Texture2D* texture) {
    mfxStatus sts = MFX_ERR_NONE;
    mfxFrameSurface1* encSurface = nullptr;

    if (m_importMode == ImportMode::Probe) {
        D3D11_TEXTURE2D_DESC desc = {};
        texture->GetDesc(&desc);
        bool formatMatches = (desc.Format == m_dxColorFormat);

        if (formatMatches) {
            encSurface = TryImportSurface(texture, MFX_SURFACE_FLAG_IMPORT_SHARED, &sts);
            if (encSurface) {
                m_importMode = ImportMode::DirectShared;
                VPL_DEBUG("using zero-copy direct shared D3D11 surface import");
                return encSurface;
            }
        }

        m_pD3DRender->GetContext()->CopyResource(m_transferTex.p, texture);
        encSurface = TryImportSurface(m_transferTex.p, MFX_SURFACE_FLAG_IMPORT_SHARED, &sts);
        if (encSurface) {
            m_importMode = ImportMode::TransferShared;
            VPL_DEBUG("using single-copy transfer shared D3D11 surface import");
            return encSurface;
        }

        if (formatMatches) {
            encSurface = TryImportSurface(texture, MFX_SURFACE_FLAG_IMPORT_COPY, &sts);
            if (encSurface) {
                m_importMode = ImportMode::DirectCopy;
                VPL_DEBUG("using single-copy direct D3D11 surface import");
                return encSurface;
            }
        }

        encSurface = TryImportSurface(m_transferTex.p, MFX_SURFACE_FLAG_IMPORT_COPY, &sts);
        if (encSurface) {
            m_importMode = ImportMode::TransferCopy;
            VPL_DEBUG("using fallback transfer copy D3D11 surface import");
            return encSurface;
        }

        ERROR_THROW("ImportFrameSurface failed with %d", sts);
    }

    switch (m_importMode) {
    case ImportMode::DirectShared:
        encSurface = TryImportSurface(texture, MFX_SURFACE_FLAG_IMPORT_SHARED, &sts);
        break;
    case ImportMode::TransferShared:
        m_pD3DRender->GetContext()->CopyResource(m_transferTex.p, texture);
        encSurface = TryImportSurface(m_transferTex.p, MFX_SURFACE_FLAG_IMPORT_SHARED, &sts);
        break;
    case ImportMode::DirectCopy:
        encSurface = TryImportSurface(texture, MFX_SURFACE_FLAG_IMPORT_COPY, &sts);
        break;
    case ImportMode::TransferCopy:
    default:
        m_pD3DRender->GetContext()->CopyResource(m_transferTex.p, texture);
        encSurface = TryImportSurface(m_transferTex.p, MFX_SURFACE_FLAG_IMPORT_COPY, &sts);
        break;
    }

    VPL_VERIFY(sts);
    return encSurface;
}

void VideoEncoderVPL::ChooseParams() {
    const Settings* s = Settings_Instance();

    m_refreshRate = s->m_refreshRate;
    m_codec = s->m_codec;

    // h264 encoding is currently broken due to an encoding
    // error when forcing the idr frame type:
    //
    // mfxEncodeCtrl encodeCtrl = {};
    // encodeCtrl.FrameType = MFX_FRAMETYPE_IDR;
    //
    // Results in error -15 (MFX_ERR_INVALID_VIDEO_PARAM)
    // when encoding a frame.
    if (m_codec == ALVR_CODEC_H264) {
        VPL_WARN("h264 codec currently unsupported, forcing HEVC");
        m_codec = ALVR_CODEC_HEVC;
    }

    if (s->m_enableHdr) {
        if (s->m_use10bitEncoder) {
            m_dxColorFormat = DXGI_FORMAT_P010;
            m_vplColorFormat = MFX_FOURCC_P010;
            m_vplChromaFormat = MFX_CHROMAFORMAT_YUV420;
        } else {
            m_dxColorFormat = DXGI_FORMAT_NV12;
            m_vplColorFormat = MFX_FOURCC_NV12;
            m_vplChromaFormat = MFX_CHROMAFORMAT_YUV420;
        }
    } else {
        m_dxColorFormat = DXGI_FORMAT_R8G8B8A8_UNORM;
        m_vplColorFormat = MFX_FOURCC_BGR4;
        m_vplChromaFormat = MFX_CHROMAFORMAT_YUV444;
    }

    switch (m_codec) {
    case ALVR_CODEC_H264:
        m_vplCodec = MFX_CODEC_AVC;
        break;
    case ALVR_CODEC_HEVC:
        m_vplCodec = MFX_CODEC_HEVC;
        break;
    case ALVR_CODEC_AV1:
        m_vplCodec = MFX_CODEC_AV1;
        break;
    default:
        ERROR_THROW("unsupported video encoding %d", s->m_codec);
    }

    m_vplCodecProfile = MFX_PROFILE_UNKNOWN;
    if (m_codec == ALVR_CODEC_H264) {
        switch (s->m_h264Profile) {
        case ALVR_H264_PROFILE_BASELINE:
            m_vplCodecProfile = MFX_PROFILE_AVC_BASELINE;
            break;
        case ALVR_H264_PROFILE_MAIN:
            m_vplCodecProfile = MFX_PROFILE_AVC_MAIN;
            break;
        case ALVR_H264_PROFILE_HIGH:
            m_vplCodecProfile = MFX_PROFILE_AVC_HIGH;
            break;
        default:
            ERROR_THROW("unsupported h264 profile %d", s->m_h264Profile);
        }
    }

    if (s->m_use10bitEncoder) {
        switch (m_codec) {
        case ALVR_CODEC_H264:
            m_vplCodecProfile = MFX_PROFILE_AVC_HIGH10;
            break;
        case ALVR_CODEC_HEVC:
            m_vplCodecProfile = MFX_PROFILE_HEVC_MAIN10;
            break;
        }
    }

    switch (s->m_encoderQualityPreset) {
    case ALVR_QUALITY:
        m_vplQualityPreset = MFX_TARGETUSAGE_BEST_QUALITY;
        break;
    case ALVR_BALANCED:
        m_vplQualityPreset = MFX_TARGETUSAGE_BALANCED;
        break;
    case ALVR_SPEED:
        m_vplQualityPreset = MFX_TARGETUSAGE_BEST_SPEED;
        break;
    default:
        ERROR_THROW("invalid encoder quality preset");
    }

    switch (s->m_rateControlMode) {
    case ALVR_CBR:
        m_vplRateControlMode = MFX_RATECONTROL_CBR;
        break;
    case ALVR_VBR:
        m_vplRateControlMode = MFX_RATECONTROL_VBR;
        break;
    default:
        ERROR_THROW("invalid rate control mode");
    }
}

void VideoEncoderVPL::CheckVPLConfig() {
    mfxConfig cfg[5];
    mfxVariant cfgVal[5];

    // Implementation used must be the hardware implementation
    cfg[0] = MFXCreateConfig(m_vplLoader);
    VERIFY(cfg[0] != NULL, "MFXCreateConfig failed");
    cfgVal[0].Type = MFX_VARIANT_TYPE_U32;
    cfgVal[0].Data.U32 = MFX_IMPL_TYPE_HARDWARE;
    VPL_VERIFY(MFXSetConfigFilterProperty(cfg[0], (mfxU8*)"mfxImplDescription.Impl", cfgVal[0]));

    // Implementation used must provide API version 2.9 or newer
    cfg[1] = MFXCreateConfig(m_vplLoader);
    VERIFY(NULL != cfg[1], "MFXCreateConfig failed")
    cfgVal[1].Type = MFX_VARIANT_TYPE_U32;
    cfgVal[1].Data.U32 = VPLVERSION(2, 9);
    VPL_VERIFY(MFXSetConfigFilterProperty(
        cfg[1], (mfxU8*)"mfxImplDescription.ApiVersion.Version", cfgVal[1]
    ));

    // Implementation used must be D3D11 acceleration mode
    cfg[2] = MFXCreateConfig(m_vplLoader);
    VERIFY(NULL != cfg[2], "MFXCreateConfig failed")
    cfgVal[2].Type = MFX_VARIANT_TYPE_U32;
    cfgVal[2].Data.U32 = MFX_ACCEL_MODE_VIA_D3D11;
    VPL_VERIFY(
        MFXSetConfigFilterProperty(cfg[2], (mfxU8*)"mfxImplDescription.AccelerationMode", cfgVal[2])
    );

    // Implementation used must be D3D11 surface sharing mode (either shared or copy import;
    // VplImportTexture prefers zero-copy IMPORT_SHARED and falls back to IMPORT_COPY).
    cfg[3] = MFXCreateConfig(m_vplLoader);
    VERIFY(NULL != cfg[3], "MFXCreateConfig failed")
    cfgVal[3].Type = MFX_VARIANT_TYPE_U32;
    cfgVal[3].Data.U32 = MFX_SURFACE_TYPE_D3D11_TEX2D;
    VPL_VERIFY(MFXSetConfigFilterProperty(
        cfg[3], (mfxU8*)"mfxSurfaceTypesSupported.surftype.SurfaceType", cfgVal[3]
    ));

    cfgVal[3].Data.U32 = MFX_SURFACE_COMPONENT_ENCODE;
    VPL_VERIFY(MFXSetConfigFilterProperty(
        cfg[3], (mfxU8*)"mfxSurfaceTypesSupported.surftype.surfcomp.SurfaceComponent", cfgVal[3]
    ));

    // Implementation must provide correct codec
    cfg[4] = MFXCreateConfig(m_vplLoader);
    VERIFY(NULL != cfg[4], "MFXCreateConfig failed")
    cfgVal[4].Type = MFX_VARIANT_TYPE_U32;
    cfgVal[4].Data.U32 = m_vplCodec;
    VPL_VERIFY(MFXSetConfigFilterProperty(
        cfg[4], (mfxU8*)"mfxImplDescription.mfxEncoderDescription.encoder.CodecID", cfgVal[4]
    ));
}

void VideoEncoderVPL::LogImplementationInfo() {
    mfxImplDescription* idesc = nullptr;
    mfxStatus sts;
    // Loads info about implementation at specified list location
    sts = MFXEnumImplementations(m_vplLoader, 0, MFX_IMPLCAPS_IMPLDESCSTRUCTURE, (mfxHDL*)&idesc);
    if (!idesc || (sts != MFX_ERR_NONE))
        return;

    const char* accel_mode;
    switch (idesc->AccelerationMode) {
    case MFX_ACCEL_MODE_NA:
        accel_mode = "na";
        break;
    case MFX_ACCEL_MODE_VIA_D3D9:
        accel_mode = "d3d9";
        break;
    case MFX_ACCEL_MODE_VIA_D3D11:
        accel_mode = "d3d11";
        break;
    case MFX_ACCEL_MODE_VIA_VAAPI:
        accel_mode = "vaapi";
        break;
    case MFX_ACCEL_MODE_VIA_VAAPI_DRM_MODESET:
        accel_mode = "vaapi_drm_modeset";
        break;
    case MFX_ACCEL_MODE_VIA_VAAPI_GLX:
        accel_mode = "vaapi_glx";
        break;
    case MFX_ACCEL_MODE_VIA_VAAPI_X11:
        accel_mode = "vaapi_x11";
        break;
    case MFX_ACCEL_MODE_VIA_VAAPI_WAYLAND:
        accel_mode = "vaapi_wayland";
        break;
    case MFX_ACCEL_MODE_VIA_HDDLUNITE:
        accel_mode = "hddlunite";
        break;
    default:
        accel_mode = "unknown";
        break;
    }

    VPL_INFO(
        "using api version %hu.%hu on device %s",
        idesc->ApiVersion.Major,
        idesc->ApiVersion.Minor,
        idesc->Dev.DeviceID
    );
    VPL_DEBUG("api version: %hu.%hu", idesc->ApiVersion.Major, idesc->ApiVersion.Minor);
    VPL_DEBUG("impl type: hw");
    VPL_DEBUG("accel mode: %s", accel_mode);
    VPL_DEBUG("device id: %s", idesc->Dev.DeviceID);
    MFXDispReleaseImplDescription(m_vplLoader, idesc);

#if (MFX_VERSION >= 2004)
    // Show implementation path, added in 2.4 API
    mfxHDL implPath = nullptr;
    sts = MFXEnumImplementations(m_vplLoader, 0, MFX_IMPLCAPS_IMPLPATH, &implPath);
    if (!implPath || (sts != MFX_ERR_NONE))
        return;

    VPL_DEBUG("path: %s", reinterpret_cast<mfxChar*>(implPath));
    MFXDispReleaseImplDescription(m_vplLoader, implPath);
#endif
}
