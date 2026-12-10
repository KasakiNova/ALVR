#pragma once

#include "ALVR-common/packet_types.h"
#include "TrackedDevice.h"
#include "openvr_driver_wrap.h"
#include <atomic>
#include <memory>
#include <mutex>
#ifdef _WIN32
#include "platform/win32/OvrDirectModeComponent.h"
#elif __linux__
#include "platform/linux/OvrDirectModeComponent.h"
#endif

class Controller;
class Controller;
class ViveTrackerProxy;

class CEncoder;
#ifdef _WIN32
class CD3DRender;
#elif __linux__
class Renderer;
#endif
class PoseHistory;

class Hmd : public TrackedDevice, vr::IVRDisplayComponent {
public:
    std::shared_ptr<PoseHistory> m_poseHistory;
    std::shared_ptr<CEncoder> m_encoder;

    Hmd();
    virtual ~Hmd();
    void OnPoseUpdated(uint64_t targetTimestampNs, FfiDeviceMotion motion);
    void StartStreaming();
    void StopStreaming();
    void SetViewParams(const FfiViewParams params[2]);
    void SetProximityState(bool headsetIsWorn);
    void SetEyeGaze(bool valid, float x, float y, float z);

private:
    vr::VRInputComponentHandle_t m_proximity;
    std::atomic<vr::VRInputComponentHandle_t> m_eyeGaze { vr::k_ulInvalidInputComponentHandle };

    FfiViewParams m_viewParams[2];
    std::mutex m_recommendedSizeMutex;
    uint32_t m_recommendedEyeWidth;
    uint32_t m_recommendedEyeHeight;

    bool m_baseComponentsInitialized;
    bool m_streamComponentsInitialized;
#ifdef __linux__
    std::mutex m_linuxStreamMutex;
    bool m_linuxStreamRequested = false;
#endif
    float m_lastIpd = 0.063f;

    vr::HmdMatrix34_t m_eyeToHeadLeft;
    vr::HmdMatrix34_t m_eyeToHeadRight;
    vr::HmdRect2_t m_eyeFoVLeft;
    vr::HmdRect2_t m_eyeFoVRight;

    std::wstring m_adapterName;

#ifdef _WIN32
    std::shared_ptr<CD3DRender> m_D3DRender;
#endif

#if defined(_WIN32) || defined(__linux__)
public:
    std::shared_ptr<OvrDirectModeComponent> m_directModeComponent;

private:
#endif

    std::shared_ptr<ViveTrackerProxy> m_viveTrackerProxy;

    // TrackedDevice
    virtual bool activate() final;
    virtual void* get_component(const char* component_name_and_version) final;

    // IVRDisplayComponent
    virtual void GetWindowBounds(int32_t* x, int32_t* y, uint32_t* width, uint32_t* height);
    virtual bool IsDisplayOnDesktop() { return false; }
    virtual bool IsDisplayRealDisplay();
    virtual void GetRecommendedRenderTargetSize(uint32_t* width, uint32_t* height);
    virtual void GetEyeOutputViewport(
        vr::EVREye eye, uint32_t* x, uint32_t* y, uint32_t* width, uint32_t* height
    );
    virtual void
    GetProjectionRaw(vr::EVREye eEye, float* pfLeft, float* pfRight, float* pfTop, float* pfBottom);
    virtual vr::DistortionCoordinates_t ComputeDistortion(vr::EVREye eEye, float fU, float fV);
    virtual bool ComputeInverseDistortion(
        vr::HmdVector2_t* pResult, vr::EVREye eEye, uint32_t unChannel, float fU, float fV
    );
};
