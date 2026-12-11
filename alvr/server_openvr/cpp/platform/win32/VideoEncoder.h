#pragma once

#include "NvEncoderD3D11.h"
#include "shared/d3drender.h"
#ifdef ALVR_SLICE_STREAM_GPL
#include "slice_encoder_pool.hpp"
#endif
#include <functional>
#include <memory>

class VideoEncoder {
public:
    virtual void Initialize() = 0;
    virtual void Shutdown() = 0;

    virtual void Transmit(
        ID3D11Texture2D* pTexture,
        uint64_t presentationTime,
        uint64_t targetTimestampNs,
        bool insertIDR
    ) = 0;

#ifdef ALVR_SLICE_STREAM_GPL
    virtual void EnableSliceRingMode(uint32_t /*numSlots*/) { }

    virtual ID3D11Texture2D*
    AcquireDirectSliceInputTexture(uint32_t /*slotIndex*/, DXGI_FORMAT /*srcFormat*/) {
        return nullptr;
    }

    virtual void TransmitDirectSliceInput(const alvr_slice_stream::SliceEncodeRequest& /*req*/) { }

    virtual void TransmitSlice(
        ID3D11Texture2D* pTexture, const alvr_slice_stream::SliceEncodeRequest& req
    ) {
        Transmit(pTexture, req.presentation_time_us, req.target_timestamp_ns, req.insert_idr);
    }

protected:
    alvr_slice_stream::SliceEncodeStamps m_sliceStamps;
#endif
};
