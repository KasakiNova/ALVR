#include "CEncoder.h"

CEncoder::CEncoder()
    : m_bExiting(false)
    , m_targetTimestampNs(0) {
    m_encodeFinished.Set();
}

CEncoder::~CEncoder() {
#ifdef ALVR_SLICE_STREAM_GPL
    if (m_slicePool) {
        m_slicePool->Shutdown();
        m_slicePool.reset();
    }
#endif
    if (m_videoEncoder) {
        m_videoEncoder->Shutdown();
        m_videoEncoder.reset();
    }
}

void CEncoder::Initialize(std::shared_ptr<CD3DRender> d3dRender) {
    m_FrameRender = std::make_shared<FrameRender>(d3dRender);
    m_FrameRender->Startup();
    uint32_t encoderWidth, encoderHeight;
    m_FrameRender->GetEncodingResolution(&encoderWidth, &encoderHeight);

#ifdef ALVR_SLICE_STREAM_GPL
    const auto& sliceCfg = Settings_Instance()->m_sliceConfig;
    if (sliceCfg.enabled && sliceCfg.slice_count > 1) {
        auto pool = std::make_unique<alvr_slice_stream::Win32SliceEncoderPool>();
        if (pool->Initialize(d3dRender, sliceCfg, encoderWidth, encoderHeight)) {
            m_slicePool = std::move(pool);
            return;
        }
        Warn("[slice-stream] Win32SliceEncoderPool unavailable; falling back to stock VideoEncoder.");
    }
#endif

    Exception vplException;
    Exception vceException;
    Exception nvencException;
#ifdef ALVR_GPL
    Exception swException;

    if (Settings_Instance()->m_forceSwEncoding) {
        try {
            Debug("Try to use VideoEncoderSW.\n");
            m_videoEncoder
                = std::make_shared<VideoEncoderSW>(d3dRender, encoderWidth, encoderHeight);
            m_videoEncoder->Initialize();
            return;
        } catch (Exception e) {
            swException = e;
        }
    }
#endif

    try {
        Debug("Try to use VideoEncoderAMF.\n");
        m_videoEncoder = std::make_shared<VideoEncoderAMF>(d3dRender, encoderWidth, encoderHeight);
        m_videoEncoder->Initialize();
        return;
    } catch (Exception e) {
        vceException = e;
    }
    try {
        Debug("Try to use VideoEncoderNVENC.\n");
        m_videoEncoder
            = std::make_shared<VideoEncoderNVENC>(d3dRender, encoderWidth, encoderHeight);
        m_videoEncoder->Initialize();
        return;
    } catch (Exception e) {
        nvencException = e;
    }
    try {
        Debug("Try to use VideoEncoderVPL.\n");
        m_videoEncoder = std::make_shared<VideoEncoderVPL>(d3dRender, encoderWidth, encoderHeight);
        m_videoEncoder->Initialize();
        return;
    } catch (Exception e) {
        vplException = e;
    }
#ifdef ALVR_GPL
    try {
        Debug("Try to use VideoEncoderSW.\n");
        m_videoEncoder = std::make_shared<VideoEncoderSW>(d3dRender, encoderWidth, encoderHeight);
        m_videoEncoder->Initialize();
        return;
    } catch (Exception e) {
        swException = e;
    }
    throw MakeException(
        "All VideoEncoder are not available. VCE: %s, NVENC: %s, VPL: %s, SW: %s",
        vceException.what(),
        nvencException.what(),
        vplException.what(),
        swException.what()
    );
#else
    throw MakeException(
        "All VideoEncoder are not available. VCE: %s, NVENC: %s, VPL: %s",
        vceException.what(),
        nvencException.what(),
        vplException.what()
    );
#endif
}

void CEncoder::SetViewParams(
    vr::HmdRect2_t projLeft,
    vr::HmdMatrix34_t eyeToHeadLeft,
    vr::HmdRect2_t projRight,
    vr::HmdMatrix34_t eyeToHeadRight
) {
    m_FrameRender->SetViewParams(projLeft, eyeToHeadLeft, projRight, eyeToHeadRight);
}

bool CEncoder::CopyToStaging(
    ID3D11Texture2D* pTexture[][2],
    vr::VRTextureBounds_t bounds[][2],
    vr::HmdMatrix34_t poses[],
    int layerCount,
    bool recentering,
    uint64_t presentationTime,
    uint64_t targetTimestampNs,
    const std::string& message,
    const std::string& debugText
) {
    m_presentationTime = presentationTime;
    m_targetTimestampNs = targetTimestampNs;
    m_FrameRender->Startup();

    m_FrameRender->RenderFrame(
        pTexture, bounds, poses, layerCount, recentering, targetTimestampNs, message, debugText
    );
    return true;
}

void CEncoder::Run() {
    Debug("CEncoder: Start thread. Id=%d\n", GetCurrentThreadId());
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_MOST_URGENT);

    while (!m_bExiting) {
        m_newFrameReady.Wait();
        if (m_bExiting)
            break;

        if (m_FrameRender->GetTexture()) {
#ifdef ALVR_SLICE_STREAM_GPL
            if (m_slicePool && m_slicePool->IsInitialized()) {
                m_slicePool->SubmitFrame(
                    m_FrameRender->GetTexture().Get(), m_presentationTime, m_targetTimestampNs
                );
            } else
#endif
            if (m_videoEncoder) {
                m_videoEncoder->Transmit(
                    m_FrameRender->GetTexture().Get(),
                    m_presentationTime,
                    m_targetTimestampNs,
                    m_scheduler.CheckIDRInsertion()
                );
            }
        }

        m_encodeFinished.Set();
    }
}

void CEncoder::Stop() {
    m_bExiting = true;
    m_newFrameReady.Set();
    Join();
#ifdef ALVR_SLICE_STREAM_GPL
    if (m_slicePool) {
        m_slicePool->Shutdown();
        m_slicePool.reset();
    }
#endif
    m_FrameRender.reset();
}

void CEncoder::NewFrameReady() {
    m_encodeFinished.Reset();
    m_newFrameReady.Set();
}

void CEncoder::WaitForEncode() {
    m_encodeFinished.Wait();
#ifdef ALVR_SLICE_STREAM_GPL
    if (m_slicePool && m_slicePool->IsInitialized()) {
        m_slicePool->WaitForNextSlotReady();
    }
#endif
}

void CEncoder::OnStreamStart() {
#ifdef ALVR_SLICE_STREAM_GPL
    if (m_slicePool && m_slicePool->IsInitialized()) {
        m_slicePool->OnStreamStart();
    }
#endif
    m_scheduler.OnStreamStart();
}

void CEncoder::InsertIDR() {
#ifdef ALVR_SLICE_STREAM_GPL
    if (m_slicePool && m_slicePool->IsInitialized()) {
        m_slicePool->InsertIDR();
    }
#endif
    m_scheduler.InsertIDR();
}

#ifdef ALVR_SLICE_STREAM_GPL
void CEncoder::InsertSliceIDR(uint32_t sliceMask) {
    if (m_slicePool && m_slicePool->IsInitialized()) {
        m_slicePool->InsertSliceIDR(sliceMask);
    } else if (sliceMask != 0) {
        m_scheduler.InsertIDR();
    }
}
#endif
