#pragma once

#include "NvEncoderD3D11.h"
#include "VideoEncoder.h"
#include "shared/d3drender.h"
#include <memory>

enum AdaptiveQuantizationMode { SpatialAQ = 1, TemporalAQ = 2 };

// Video encoder for NVIDIA NvEnc.
class VideoEncoderNVENC : public VideoEncoder {
public:
    VideoEncoderNVENC(std::shared_ptr<CD3DRender> pD3DRender, int width, int height);
    ~VideoEncoderNVENC();

    void Initialize();
    void Shutdown();

    void Transmit(
        ID3D11Texture2D* pTexture,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    );

#ifdef ALVR_SLICE_STREAM_GPL
    void EnableSliceRingMode(uint32_t numSlots) override { m_sliceRingSlots = numSlots; }

    ID3D11Texture2D*
    AcquireDirectSliceInputTexture(uint32_t slotIndex, DXGI_FORMAT srcFormat) override;

    void TransmitDirectSliceInput(const alvr_slice_stream::SliceEncodeRequest& req) override;

    void TransmitSlice(
        ID3D11Texture2D* pTexture, const alvr_slice_stream::SliceEncodeRequest& req
    ) override;
#endif

private:
    void FillEncodeConfig(
        NV_ENC_INITIALIZE_PARAMS& initializeParams,
        int refreshRate,
        int renderWidth,
        int renderHeight,
        uint64_t bitrate_bps,
        bool logFeatureSelection = false
    );

    std::ofstream fpOut;
    std::shared_ptr<NvEncoderD3D11> m_NvNecoder;
    std::vector<std::vector<uint8_t>> m_packets;

    std::shared_ptr<CD3DRender> m_pD3DRender;

    int m_codec;
    int m_refreshRate;
    int m_renderWidth;
    int m_renderHeight;
    int m_bitrateInMBits;
    NV_ENC_BUFFER_FORMAT m_bufferFormat = NV_ENC_BUFFER_FORMAT_UNDEFINED;
#ifdef ALVR_SLICE_STREAM_GPL
    uint32_t m_sliceRingSlots = 0;
    std::vector<uint64_t> m_delayedFrameIndices;

    void EmitSlicePackets(
        std::vector<std::vector<uint8_t>>& vPacket,
        const alvr_slice_stream::SliceEncodeRequest& req,
        const std::vector<uint64_t>* frameIndices = nullptr
    );
#endif
};
