#include "ALVR-common/packet_types.h"
#include "Logger.h"
#include "bindings.h"
#include <cstring>
#include <memory>
#include <mutex>

#ifndef __APPLE__
// Workaround symbol clash in openvr.h / openvr_driver.h
namespace alvr_chaperone {
#include <openvr.h>
}
namespace chaperone_vr = alvr_chaperone::vr;

// Match ::vr::HmdMatrix34_t from openvr_driver.h so GetInvZeroPose() links cleanly on MSVC
// (which mangles return types) and avoids cross-TU type mismatch.
namespace vr {
#pragma pack(push, 8)
struct HmdMatrix34_t {
    float m[3][4];
};
#pragma pack(pop)
}
#endif

std::mutex chaperone_mutex;

bool isOpenvrInit = false;

void InitOpenvrClient() {
    Debug("InitOpenvrClient");

#ifndef __APPLE__
    std::unique_lock<std::mutex> lock(chaperone_mutex);

    if (isOpenvrInit) {
        return;
    }

    chaperone_vr::EVRInitError error;
    // Background needed for VRCompositor()->GetTrackingSpace()
    chaperone_vr::VR_Init(&error, chaperone_vr::VRApplication_Background);

    if (error != chaperone_vr::VRInitError_None) {
        Warn("Failed to init OpenVR client! Error: %d", error);
        return;
    }
    isOpenvrInit = true;
#endif
}

#ifdef __linux__
extern "C" uint32_t GetSteamVrVulkanInstanceExtensions(char* extensions, uint32_t capacity) {
    InitOpenvrClient();
    std::lock_guard<std::mutex> lock(chaperone_mutex);
    auto* compositor = isOpenvrInit ? chaperone_vr::VRCompositor() : nullptr;
    return compositor ? compositor->GetVulkanInstanceExtensionsRequired(extensions, capacity) : 0;
}

extern "C" void* GetSteamVrVulkanPhysicalDevice(void* instance) {
    std::lock_guard<std::mutex> lock(chaperone_mutex);
    auto* system = isOpenvrInit ? chaperone_vr::VRSystem() : nullptr;
    uint64_t device = 0;
    if (system) {
        system->GetOutputDevice(
            &device,
            chaperone_vr::TextureType_Vulkan,
            static_cast<alvr_chaperone::VkInstance_T*>(instance)
        );
    }
    return reinterpret_cast<void*>(device);
}
#endif

void ShutdownOpenvrClient() {
    Debug("ShutdownOpenvrClient");

#ifndef __APPLE__
    std::unique_lock<std::mutex> lock(chaperone_mutex);

    if (!isOpenvrInit) {
        return;
    }

    isOpenvrInit = false;
    chaperone_vr::VR_Shutdown();
#endif
}

bool IsOpenvrClientReady() { return isOpenvrInit; }

void _SetChaperoneArea(float areaWidth, float areaHeight) {
    Debug("SetChaperoneArea");

#ifndef __APPLE__
    std::unique_lock<std::mutex> lock(chaperone_mutex);
    if (!isOpenvrInit) {
        return;
    }

    const chaperone_vr::HmdMatrix34_t MATRIX_IDENTITY
        = { { { 1.0, 0.0, 0.0, 0.0 }, { 0.0, 1.0, 0.0, 0.0 }, { 0.0, 0.0, 1.0, 0.0 } } };

    float perimeterPoints[4][2];

    perimeterPoints[0][0] = -0.5f * areaWidth;
    perimeterPoints[0][1] = -0.5f * areaHeight;
    perimeterPoints[1][0] = -0.5f * areaWidth;
    perimeterPoints[1][1] = 0.5f * areaHeight;
    perimeterPoints[2][0] = 0.5f * areaWidth;
    perimeterPoints[2][1] = 0.5f * areaHeight;
    perimeterPoints[3][0] = 0.5f * areaWidth;
    perimeterPoints[3][1] = -0.5f * areaHeight;

    auto setup = chaperone_vr::VRChaperoneSetup();

    if (setup != nullptr) {
        setup->RevertWorkingCopy();

        // Preserve any existing user calibration (e.g. SteamVR room setup or Space Calibrator)
        // and only initialize identity zero poses if none are configured yet.
        chaperone_vr::HmdMatrix34_t existingStandingZeroPose { };
        if (!setup->GetWorkingStandingZeroPoseToRawTrackingPose(&existingStandingZeroPose)) {
            setup->SetWorkingStandingZeroPoseToRawTrackingPose(&MATRIX_IDENTITY);
            setup->SetWorkingSetupStandingZeroPoseToRawTrackingPose(&MATRIX_IDENTITY);
        }

        chaperone_vr::HmdMatrix34_t existingSeatedZeroPose { };
        if (!setup->GetWorkingSeatedZeroPoseToRawTrackingPose(&existingSeatedZeroPose)) {
            setup->SetWorkingSeatedZeroPoseToRawTrackingPose(&MATRIX_IDENTITY);
        }

        setup->SetWorkingPerimeter(
            reinterpret_cast<chaperone_vr::HmdVector2_t*>(perimeterPoints), 4
        );
        setup->SetWorkingPlayAreaSize(areaWidth, areaHeight);
        setup->CommitWorkingCopy(chaperone_vr::EChaperoneConfigFile_Live, false);
    }

#endif
}

#ifndef __APPLE__
std::unique_ptr<::vr::HmdMatrix34_t> GetInvZeroPose() {
    Debug("GetInvZeroPose");

    std::unique_lock<std::mutex> lock(chaperone_mutex);
    if (!isOpenvrInit) {
        return nullptr;
    }
    auto setup = chaperone_vr::VRChaperoneSetup();
    auto compositor = chaperone_vr::VRCompositor();
    if (setup == nullptr || compositor == nullptr) {
        return nullptr;
    }
    chaperone_vr::HmdMatrix34_t rawMat { };
    // revert pulls live into working copy
    setup->RevertWorkingCopy();
    bool ok = false;
    if (compositor->GetTrackingSpace() == chaperone_vr::TrackingUniverseStanding) {
        ok = setup->GetWorkingStandingZeroPoseToRawTrackingPose(&rawMat);
    } else {
        ok = setup->GetWorkingSeatedZeroPoseToRawTrackingPose(&rawMat);
    }
    if (!ok) {
        return nullptr;
    }
    static_assert(sizeof(::vr::HmdMatrix34_t) == sizeof(chaperone_vr::HmdMatrix34_t));
    auto mat = std::make_unique<::vr::HmdMatrix34_t>();
    std::memcpy(mat.get(), &rawMat, sizeof(rawMat));
    return mat;
}
#endif
