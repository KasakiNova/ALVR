#pragma once

#include "bindings.h"
#include "ALVR-common/packet_types.h"

const Settings* Settings_Instance();

inline constexpr bool UsesHdrPq(const Settings& settings) {
    return settings.m_enableHdr && settings.m_use10bitEncoder && settings.m_codec == ALVR_CODEC_HEVC;
}
