
#include "Logger.h"
#include "Utils.h"
#include "bindings.h"
#ifdef ALVR_SLICE_STREAM_GPL
#include <array>
#include <atomic>
#endif
#include <mutex>
#include <string.h>

static const char NAL_PREFIX_3B[] = { 0x00, 0x00, 0x01 };
static const char NAL_PREFIX_4B[] = { 0x00, 0x00, 0x00, 0x01 };

static const unsigned char H264_NAL_TYPE_SPS = 7;
static const unsigned char HEVC_NAL_TYPE_VPS = 32;

static const unsigned char H264_NAL_TYPE_AUD = 9;
static const unsigned char HEVC_NAL_TYPE_AUD = 35;

int8_t getNalPrefixSize(unsigned char* buf) {
    if (memcmp(buf, NAL_PREFIX_3B, sizeof(NAL_PREFIX_3B)) == 0) {
        return sizeof(NAL_PREFIX_3B);
    } else if (memcmp(buf, NAL_PREFIX_4B, sizeof(NAL_PREFIX_4B)) == 0) {
        return sizeof(NAL_PREFIX_4B);
    } else {
        return -1;
    }
}

/*
Sends the (VPS + )SPS + PPS video configuration headers from H.264 or H.265 stream as a sequence of
NALs. (VPS + )SPS + PPS have short size (8bytes + 28bytes in some environment), so we can assume
SPS + PPS is contained in first fragment.
*/
void sendHeaders(int codec, unsigned char*& buf, int& len, int nalNum) {
    unsigned char* cursor = buf;
    int headersLen = 0;
    int foundHeaders = -1; // Offset by 1 header to find the length until the next header

    while (headersLen <= len) {
        if (headersLen + sizeof(NAL_PREFIX_4B) > (unsigned)len) {
            cursor++;
            headersLen++;
            continue;
        }
        int8_t prefixSize = getNalPrefixSize(cursor);
        if (prefixSize == -1) {
            cursor++;
            headersLen++;
            continue;
        }
        foundHeaders++;
        if (foundHeaders == nalNum) {
            break;
        }
        headersLen += prefixSize;
        cursor += prefixSize;
    }

    if (foundHeaders != nalNum) {
        return;
    }

    SetVideoConfigNals((const unsigned char*)buf, headersLen, codec);

    // move the cursor forward excluding config NALs
    buf = cursor;
    len -= headersLen;
}

void processH264Nals(unsigned char*& buf, int& len) {
    unsigned char prefixSize = getNalPrefixSize(buf);
    unsigned char nalType = buf[prefixSize] & 0x1F;

    if (nalType == H264_NAL_TYPE_AUD && len > prefixSize * 2 + 2) {
        buf += prefixSize + 2;
        len -= prefixSize + 2;
        prefixSize = getNalPrefixSize(buf);
        nalType = buf[prefixSize] & 0x1F;
    }
    if (nalType == H264_NAL_TYPE_SPS) {
        sendHeaders(ALVR_CODEC_H264, buf, len, 2); // 2 headers SPS and PPS
    }
}

void processHevcNals(unsigned char*& buf, int& len) {
    unsigned char prefixSize = getNalPrefixSize(buf);
    unsigned char nalType = (buf[prefixSize] >> 1) & 0x3F;

    if (nalType == HEVC_NAL_TYPE_AUD && len > prefixSize * 2 + 3) {
        buf += prefixSize + 3;
        len -= prefixSize + 3;
        prefixSize = getNalPrefixSize(buf);
        nalType = (buf[prefixSize] >> 1) & 0x3F;
    }
    if (nalType == HEVC_NAL_TYPE_VPS) {
        sendHeaders(ALVR_CODEC_HEVC, buf, len, 3); // 3 headers VPS, SPS and PPS
    }
}

void ParseFrameNals(
    int codec, unsigned char* buf, int len, unsigned long long targetTimestampNs, bool isIdr
) {
    static bool av1GotFrame = false;

    if ((unsigned)len < sizeof(NAL_PREFIX_4B)) {
        return;
    }

    if (codec == ALVR_CODEC_H264) {
        processH264Nals(buf, len);
    } else if (codec == ALVR_CODEC_HEVC) {
        processHevcNals(buf, len);
    } else if (codec == ALVR_CODEC_AV1 && !av1GotFrame) {
        av1GotFrame = true;
        SetVideoConfigNals(0, 0, codec);
    }

    VideoSend(targetTimestampNs, buf, len, isIdr);
}

#ifdef ALVR_SLICE_STREAM_GPL
namespace {

void sendSliceHeaders(
    uint8_t sliceId,
    uint32_t encodedW,
    uint32_t encodedH,
    int codec,
    unsigned char*& buf,
    int& len,
    int nalNum
) {
    unsigned char* cursor = buf;
    int headersLen = 0;
    int foundHeaders = -1;

    while (headersLen <= len) {
        if (headersLen + static_cast<int>(sizeof(NAL_PREFIX_4B)) > len) {
            cursor++;
            headersLen++;
            continue;
        }
        int8_t prefixSize = getNalPrefixSize(cursor);
        if (prefixSize == -1) {
            cursor++;
            headersLen++;
            continue;
        }
        foundHeaders++;
        if (foundHeaders == nalNum) {
            break;
        }
        headersLen += prefixSize;
        cursor += prefixSize;
    }

    if (foundHeaders != nalNum) {
        return;
    }

    SetSliceVideoConfigNals(
        sliceId, reinterpret_cast<const uint8_t*>(buf), headersLen, codec, encodedW, encodedH
    );

    buf = cursor;
    len -= headersLen;
}

void processSliceH264Nals(
    uint8_t sliceId, uint32_t encodedW, uint32_t encodedH, unsigned char*& buf, int& len
) {
    int8_t prefixSize = getNalPrefixSize(buf);
    if (prefixSize < 0 || prefixSize >= len) {
        return;
    }
    unsigned char nalType = buf[prefixSize] & 0x1F;

    if (nalType == H264_NAL_TYPE_AUD && len > prefixSize * 2 + 2) {
        buf += prefixSize + 2;
        len -= prefixSize + 2;
        prefixSize = getNalPrefixSize(buf);
        if (prefixSize < 0 || prefixSize >= len) {
            return;
        }
        nalType = buf[prefixSize] & 0x1F;
    }
    if (nalType == H264_NAL_TYPE_SPS) {
        sendSliceHeaders(sliceId, encodedW, encodedH, ALVR_CODEC_H264, buf, len, 2);
    }
}

void processSliceHevcNals(
    uint8_t sliceId, uint32_t encodedW, uint32_t encodedH, unsigned char*& buf, int& len
) {
    int8_t prefixSize = getNalPrefixSize(buf);
    if (prefixSize < 0 || prefixSize >= len) {
        return;
    }
    unsigned char nalType = (buf[prefixSize] >> 1) & 0x3F;

    if (nalType == HEVC_NAL_TYPE_AUD && len > prefixSize * 2 + 3) {
        buf += prefixSize + 3;
        len -= prefixSize + 3;
        prefixSize = getNalPrefixSize(buf);
        if (prefixSize < 0 || prefixSize >= len) {
            return;
        }
        nalType = (buf[prefixSize] >> 1) & 0x3F;
    }
    if (nalType == HEVC_NAL_TYPE_VPS) {
        sendSliceHeaders(sliceId, encodedW, encodedH, ALVR_CODEC_HEVC, buf, len, 3);
    }
}

} // namespace

void ParseSliceFrameNals(
    uint8_t sliceId,
    uint8_t sliceCount,
    uint64_t frameIndex,
    uint32_t encodedW,
    uint32_t encodedH,
    int codec,
    unsigned char* buf,
    int len,
    unsigned long long targetTimestampNs,
    bool isIdr,
    uint32_t encodeDoneOffsetUs
) {
    // Per-slice atomic flag eliminates the race of stock NalParsing's global static bool.
    static std::array<std::atomic<bool>, ALVR_SLICE_MAX_COUNT> av1GotFrame {};

    if (!buf || len < static_cast<int>(sizeof(NAL_PREFIX_4B)) || sliceId >= ALVR_SLICE_MAX_COUNT) {
        return;
    }

    if (codec == ALVR_CODEC_H264) {
        processSliceH264Nals(sliceId, encodedW, encodedH, buf, len);
    } else if (codec == ALVR_CODEC_HEVC) {
        processSliceHevcNals(sliceId, encodedW, encodedH, buf, len);
    } else if (codec == ALVR_CODEC_AV1) {
        bool expected = false;
        if (isIdr || av1GotFrame[sliceId].compare_exchange_strong(expected, true)) {
            av1GotFrame[sliceId].store(true, std::memory_order_relaxed);
            SetSliceVideoConfigNals(sliceId, nullptr, 0, codec, encodedW, encodedH);
        }
    }

    if (len > 0) {
        VideoSendSlice(
            targetTimestampNs,
            frameIndex,
            sliceId,
            sliceCount,
            isIdr,
            encodeDoneOffsetUs,
            reinterpret_cast<const uint8_t*>(buf),
            len
        );
    }
}
#endif
