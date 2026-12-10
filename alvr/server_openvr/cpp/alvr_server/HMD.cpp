#include "HMD.h"

#include "Controller.h"
#include "Logger.h"
#include "Paths.h"
#include "PoseHistory.h"
#include "Utils.h"
#include "ViveTrackerProxy.h"
#include "bindings.h"
#include <cfloat>
#include <cmath>
#include <memory>

#ifdef _WIN32
#include "platform/win32/CEncoder.h"
#elif __APPLE__
#include "platform/macos/CEncoder.h"
#endif

Hmd::Hmd()
    : TrackedDevice(
          HEAD_ID,
          Settings_Instance()->m_trackingRefOnly ? vr::TrackedDeviceClass_TrackingReference
                                                 : vr::TrackedDeviceClass_HMD
      )
    , m_recommendedEyeWidth(Settings_Instance()->m_recommendedEyeWidth)
    , m_recommendedEyeHeight(Settings_Instance()->m_recommendedEyeHeight)
    , m_baseComponentsInitialized(false)
    , m_streamComponentsInitialized(false) {
    Debug("Hmd::constructor");

    auto dummy_fov = FfiFov { -1.0, 1.0, 1.0, -1.0 };
    auto dummy_pose = FfiPose { { 0, 0, 0, 1 }, { 0, 0, 0 } };
    auto dummy_m_viewParams = FfiViewParams { dummy_pose, dummy_fov };

    this->m_viewParams[0] = dummy_m_viewParams;
    this->m_viewParams[1] = dummy_m_viewParams;

    m_poseHistory = std::make_shared<PoseHistory>();

    if (Settings_Instance()->m_enableViveTrackerProxy) {
        m_viveTrackerProxy = std::make_unique<ViveTrackerProxy>(*this);
        if (!vr::VRServerDriverHost()->TrackedDeviceAdded(
                m_viveTrackerProxy->GetSerialNumber(),
                vr::TrackedDeviceClass_GenericTracker,
                m_viveTrackerProxy.get()
            )) {
            Warn("Failed to register Vive tracker");
        }
    }
}

Hmd::~Hmd() {
    Debug("Hmd::destructor");
    ShutdownRuntime();

#ifdef _WIN32
    m_directModeComponent.reset();

    if (m_encoder) {
        Debug("Hmd::~Hmd(): Stopping encoder...\n");
        m_encoder->Stop();
        m_encoder.reset();
    }

    if (m_D3DRender) {
        m_D3DRender->Shutdown();
        m_D3DRender.reset();
    }
#endif
}

bool Hmd::activate() {
    Debug("Hmd::Activate");

    auto vr_properties = vr::VRProperties();

    SetOpenvrProps((void*)this, this->device_id);

#ifndef __APPLE__
    vr_properties->SetBoolProperty(
        this->prop_container, vr::Prop_Hmd_AllowsClientToControlTextureIndex, true
    );
#endif

    vr_properties->SetFloatProperty(
        this->prop_container,
        vr::Prop_DisplayFrequency_Float,
        static_cast<float>(Settings_Instance()->m_refreshRate)
    );
#ifndef __APPLE__
    vr_properties->SetBoolProperty(
        this->prop_container, vr::Prop_Hmd_SupportsHDR10_Bool, Settings_Instance()->m_enableHdr
    );
#endif

    vr::VRDriverInput()->CreateBooleanComponent(this->prop_container, "/proximity", &m_proximity);
    m_eyeGaze = vr::k_ulInvalidInputComponentHandle;
    if (this->device_class == vr::TrackedDeviceClass_HMD
        && Settings_Instance()->m_enableNativeEyeTracking) {
        vr::VRInputComponentHandle_t eyeGaze = vr::k_ulInvalidInputComponentHandle;
        auto result = vr::VRDriverInput()->CreateEyeTrackingComponent(
            this->prop_container, "/eyetracking", &eyeGaze
        );
        if (result == vr::VRInputError_None && eyeGaze != vr::k_ulInvalidInputComponentHandle) {
            vr_properties->SetBoolProperty(
                this->prop_container, vr::Prop_SupportsXrEyeGazeInteraction_Bool, true
            );
            m_eyeGaze.store(eyeGaze);
        } else {
            Warn("Could not register SteamVR eye tracking: %d", static_cast<int>(result));
        }
    }

    HmdMatrix_SetIdentity(&m_eyeToHeadLeft);
    HmdMatrix_SetIdentity(&m_eyeToHeadRight);

    if (!m_baseComponentsInitialized) {
        m_baseComponentsInitialized = true;

        if (this->device_class == vr::TrackedDeviceClass_HMD) {
#ifdef _WIN32
            m_D3DRender = std::make_shared<CD3DRender>();

            // Initialize D3D11 on the configured DXGI adapter and advertise its LUID to SteamVR
            // via Prop_GraphicsAdapterLuid_Uint64 so vrcompositor and applications target the same
            // GPU when opening shared textures.
            if (!m_D3DRender->Initialize(Settings_Instance()->m_nAdapterIndex)) {
                Error(
                    "Could not create graphics device for adapter %d.  Requires a minimum of two "
                    "graphics cards.\n",
                    Settings_Instance()->m_nAdapterIndex
                );
                return false;
            }

            int32_t nDisplayAdapterIndex;
            if (!m_D3DRender->GetAdapterInfo(&nDisplayAdapterIndex, m_adapterName)) {
                Error("Failed to get primary adapter info!\n");
                return false;
            }

            uint64_t adapterLuid = 0;
            if (m_D3DRender->GetAdapterLuid(nDisplayAdapterIndex, &adapterLuid)) {
                vr_properties->SetUint64Property(
                    this->prop_container, vr::Prop_GraphicsAdapterLuid_Uint64, adapterLuid
                );
            } else {
                Warn("Failed to get graphics adapter LUID for adapter %d\n", nDisplayAdapterIndex);
            }

            Info("Using %ls as primary graphics adapter.\n", m_adapterName.c_str());
            Info("OSVer: %ls\n", GetWindowsOSVersion().c_str());

            m_directModeComponent
                = std::make_shared<OvrDirectModeComponent>(m_D3DRender, m_poseHistory);
#elif __linux__
            std::lock_guard<std::mutex> lock(m_linuxStreamMutex);
            m_directModeComponent = std::make_shared<OvrDirectModeComponent>(m_poseHistory);
            if (m_linuxStreamRequested) {
                m_directModeComponent->RequestEncoderReset();
            }
#endif
        }

        DriverReadyIdle(this->device_class == vr::TrackedDeviceClass_HMD);
    }

    if (this->device_class == vr::TrackedDeviceClass_HMD) {
        vr_properties->SetFloatProperty(
            this->prop_container, vr::Prop_UserIpdMeters_Float, m_lastIpd
        );
        vr::VREvent_Data_t eventData { };
        eventData.ipd.ipdMeters = m_lastIpd;
        vr::VRServerDriverHost()->VendorSpecificEvent(
            this->object_id, vr::VREvent_IpdChanged, eventData, 0
        );
    }

    return true;
}

void* Hmd::get_component(const char* component_name_and_version) {
    Debug("Hmd::GetComponent %s", component_name_and_version);

    // NB: "this" pointer needs to be statically cast to point to the correct vtable

    auto name_and_vers = std::string(component_name_and_version);
    if (name_and_vers == vr::IVRDisplayComponent_Version) {
        return (vr::IVRDisplayComponent*)this;
    }

#ifndef __APPLE__
    if (name_and_vers == vr::IVRDriverDirectModeComponent_Version) {
        return m_directModeComponent.get();
    }
#endif

    return nullptr;
}

void Hmd::OnPoseUpdated(uint64_t targetTimestampNs, FfiDeviceMotion motion) {
    Debug("Hmd::OnPoseUpdated");

    if (this->object_id == vr::k_unTrackedDeviceIndexInvalid) {
        return;
    }
    auto pose = vr::DriverPose_t { };
    pose.poseIsValid = true;
    pose.result = vr::TrackingResult_Running_OK;
    pose.deviceIsConnected = true;

    pose.qWorldFromDriverRotation = HmdQuaternion_Init(1, 0, 0, 0);
    pose.qDriverFromHeadRotation = HmdQuaternion_Init(1, 0, 0, 0);

    pose.qRotation = HmdQuaternion_Init(
        motion.pose.orientation.w,
        motion.pose.orientation.x,
        motion.pose.orientation.y,
        motion.pose.orientation.z
    );

    pose.vecPosition[0] = motion.pose.position[0];
    pose.vecPosition[1] = motion.pose.position[1];
    pose.vecPosition[2] = motion.pose.position[2];

    // Intentionally leave vecVelocity, vecAngularVelocity, and poseTimeOffset at zero:
    // ALVR already predicts the HMD pose to motion_to_photon_latency in Rust and records that
    // exact pose in HEAD_POSE_QUEUE and m_poseHistory. Per openvr_driver.h
    // (Prop_DoNotApplyPrediction_Bool), SteamVR predicts whenever velocity is non-zero, which would
    // double-predict HMD motion and diverge submitted mHmdPose from m_poseHistory / client ATW
    // poses.

    this->submit_pose(pose);

    m_poseHistory->OnPoseUpdated(targetTimestampNs, motion);

    if (m_viveTrackerProxy)
        m_viveTrackerProxy->update();
}

void Hmd::StartStreaming() {
    Debug("Hmd::StartStreaming");

    const auto width = Settings_Instance()->m_recommendedEyeWidth;
    const auto height = Settings_Instance()->m_recommendedEyeHeight;
    bool sizeChanged;
    {
        std::lock_guard lock(m_recommendedSizeMutex);
        sizeChanged = width != m_recommendedEyeWidth || height != m_recommendedEyeHeight;
        m_recommendedEyeWidth = width;
        m_recommendedEyeHeight = height;
    }
    // If activation is deferred, SteamVR will query the cached size when the HMD is ready.
    if (sizeChanged && device_class == vr::TrackedDeviceClass_HMD
        && object_id != vr::k_unTrackedDeviceIndexInvalid) {
        vr::VRServerDriverHost()->SetRecommendedRenderTargetSize(object_id, width, height);
    }

#ifndef __APPLE__
    if (this->prop_container != vr::k_ulInvalidPropertyContainer) {
        // Set at streaming start rather than activation because vrcompositor
        // overwrites the display frequency after activation.
        const float refreshRate = static_cast<float>(Settings_Instance()->m_refreshRate);
        vr::VRProperties()->SetFloatProperty(
            this->prop_container, vr::Prop_DisplayFrequency_Float, refreshRate
        );
        // One frame period. A streamed display has no measured panel latency to
        // put here. ALVR compensates streaming latency in its own tracking path,
        // so link latency deliberately is not folded in.
        if (refreshRate > 0.0f) {
            vr::VRProperties()->SetFloatProperty(
                this->prop_container, vr::Prop_SecondsFromVsyncToPhotons_Float, 1.0f / refreshRate
            );
        }
        vr::VRProperties()->SetBoolProperty(
            this->prop_container, vr::Prop_Hmd_SupportsHDR10_Bool, Settings_Instance()->m_enableHdr
        );
    }
#endif

    vr::VRDriverInput()->UpdateBooleanComponent(m_proximity, true, 0.0);

#ifdef __linux__
    {
        std::lock_guard<std::mutex> lock(m_linuxStreamMutex);
        m_linuxStreamRequested = true;
        if (m_directModeComponent) {
            m_directModeComponent->RequestEncoderReset();
        }
    }
#endif

    if (m_streamComponentsInitialized) {
#if defined(_WIN32) || defined(__APPLE__)
        if (m_encoder) {
            m_encoder->OnStreamStart();
        }
#endif
        return;
    }

    // Spin up a separate thread to handle the overlapped encoding/transmit step.
    if (this->device_class == vr::TrackedDeviceClass_HMD) {
#ifdef _WIN32
        m_encoder = std::make_shared<CEncoder>();
        try {
            m_encoder->Initialize(m_D3DRender);
        } catch (Exception e) {
            Error(
                "Your GPU does not meet the requirements for video encoding. %s %s\n%s %s\n",
                "If you get this error after changing some settings, you can revert them by",
                "deleting the file \"session.json\" in the installation folder.",
                "Failed to initialize CEncoder:",
                e.what()
            );
            m_encoder.reset();
#ifdef ALVR_SLICE_STREAM_GPL
            if (Settings_Instance()->m_sliceConfig.enabled) {
                ReportSliceEncoderFailure();
            } else
#endif
            {
                ReportEncoderFailure();
            }
            return;
        }
        // Only start/publish the encoder if a backend actually initialized. If negotiated
        // slice mode failed, ReportSliceEncoderFailure was already called inside Initialize
        // and the encoder is inert; leave it unpublished so DirectMode skips encoding.
        if (m_encoder->IsFunctional()) {
            m_encoder->Start();
            m_directModeComponent->SetEncoder(m_encoder);
            m_encoder->OnStreamStart();
        } else {
            Warn("Encoder backend unavailable; staying idle until host renegotiation.");
        }

#elif __APPLE__
        m_encoder = std::make_shared<CEncoder>();
        m_encoder->OnStreamStart();
#endif
    }

    m_streamComponentsInitialized = true;
}

void Hmd::StopStreaming() {
    Debug("Hmd::StopStreaming");

    vr::VRDriverInput()->UpdateBooleanComponent(m_proximity, false, 0.0);

#ifdef __linux__
    {
        std::lock_guard<std::mutex> lock(m_linuxStreamMutex);
        m_linuxStreamRequested = false;
        if (m_directModeComponent) {
            m_directModeComponent->RequestEncoderShutdown();
        }
    }
#endif

#ifdef _WIN32
    // Detach DirectMode from the encoder BEFORE stopping it so Present cannot enter
    // WaitForEncode/CopyToStaging on a thread we are about to join. Then stop the
    // encoder thread and release its D3D resources. Resetting the init flag forces the
    // next StartStreaming to rebuild from the freshly negotiated slice/stock config
    // instead of reusing incompatible pool/encoder resources.
    if (m_directModeComponent) {
        m_directModeComponent->SetEncoder(nullptr);
    }
    if (m_encoder) {
        m_encoder->Stop();
    }
    m_encoder.reset();
    m_streamComponentsInitialized = false;
#endif
}

void Hmd::SetViewParams(const FfiViewParams params[2]) {
    Debug("Hmd::SetViewParams");

    this->m_viewParams[0] = params[0];
    this->m_viewParams[1] = params[1];

    // The OpenXR spec defines the HMD position as the midpoint
    // between the eyes, so conversion to this is handled by the
    // client.
    auto left_transform = pose_to_mat(params[0].pose);
    auto right_transform = pose_to_mat(params[1].pose);
    vr::VRServerDriverHost()->SetDisplayEyeToHead(object_id, left_transform, right_transform);

    auto left_proj = fov_to_tangents(params[0].fov);
    auto right_proj = fov_to_tangents(params[1].fov);
    vr::VRServerDriverHost()->SetDisplayProjectionRaw(object_id, left_proj, right_proj);

    const float dx = params[1].pose.position[0] - params[0].pose.position[0];
    const float dy = params[1].pose.position[1] - params[0].pose.position[1];
    const float dz = params[1].pose.position[2] - params[0].pose.position[2];
    float ipd = std::sqrt(dx * dx + dy * dy + dz * dz);
    if (!std::isfinite(ipd) || ipd < 0.040f || ipd > 0.090f) {
        ipd = 0.063f;
    }
    if (this->device_class == vr::TrackedDeviceClass_HMD
        && this->object_id != vr::k_unTrackedDeviceIndexInvalid
        && this->prop_container != vr::k_ulInvalidPropertyContainer
        && std::fabs(ipd - m_lastIpd) > 1e-4f) {
        m_lastIpd = ipd;
        vr::VRProperties()->SetFloatProperty(
            this->prop_container, vr::Prop_UserIpdMeters_Float, ipd
        );
        vr::VREvent_Data_t eventData { };
        eventData.ipd.ipdMeters = ipd;
        vr::VRServerDriverHost()->VendorSpecificEvent(
            this->object_id, vr::VREvent_IpdChanged, eventData, 0
        );
    }

#ifdef _WIN32
    if (m_encoder) {
        m_encoder->SetViewParams(left_proj, left_transform, right_proj, right_transform);
    }
#elif !defined(__APPLE__)
    // The direct mode component needs the FOV to build the reprojection. This
    // is the only path that delivers it, and without it the warp stays off
    // silently rather than failing.
    if (m_directModeComponent) {
        m_directModeComponent->SetViewParams(params);
    }
#endif

    // todo: check if this is still needed
    vr::VRServerDriverHost()->VendorSpecificEvent(
        object_id, vr::VREvent_LensDistortionChanged, { }, 0
    );
}

void Hmd::SetProximityState(bool headsetIsWorn) {
    vr::VRDriverInput()->UpdateBooleanComponent(m_proximity, headsetIsWorn, 0.0);
}

void Hmd::SetEyeGaze(bool valid, float x, float y, float z) {
    auto eyeGaze = m_eyeGaze.load();
    if (object_id == vr::k_unTrackedDeviceIndexInvalid
        || eyeGaze == vr::k_ulInvalidInputComponentHandle) {
        return;
    }

    vr::VREyeTrackingData_t gaze { };
    gaze.bActive = gaze.bValid = gaze.bTracked = valid;
    // Only a head-local direction is available; the ray starts at the head center.
    gaze.vGazeTarget = { { x, y, z } };
    // ALVR has no eye sample timestamp in the SteamVR clock domain.
    vr::VRDriverInput()->UpdateEyeTrackingComponent(eyeGaze, &gaze, 0.0);
}

void Hmd::GetWindowBounds(int32_t* pnX, int32_t* pnY, uint32_t* pnWidth, uint32_t* pnHeight) {
    Debug(
        "Hmd::GetWindowBounds %dx%d - %dx%d\n",
        0,
        0,
        Settings_Instance()->m_renderWidth,
        Settings_Instance()->m_renderHeight
    );

    *pnX = 0;
    *pnY = 0;
    *pnWidth = Settings_Instance()->m_renderWidth;
    *pnHeight = Settings_Instance()->m_renderHeight;
}

bool Hmd::IsDisplayRealDisplay() { return false; }

void Hmd::GetRecommendedRenderTargetSize(uint32_t* pnWidth, uint32_t* pnHeight) {
    std::lock_guard lock(m_recommendedSizeMutex);
    *pnWidth = m_recommendedEyeWidth;
    *pnHeight = m_recommendedEyeHeight;
    Debug("Hmd::GetRecommendedRenderTargetSize %dx%d\n", *pnWidth, *pnHeight);
}

void Hmd::GetEyeOutputViewport(
    vr::EVREye eEye, uint32_t* pnX, uint32_t* pnY, uint32_t* pnWidth, uint32_t* pnHeight
) {
    *pnY = 0;
    *pnWidth = Settings_Instance()->m_renderWidth / 2;
    *pnHeight = Settings_Instance()->m_renderHeight;

    if (eEye == vr::Eye_Left) {
        *pnX = 0;
    } else {
        *pnX = Settings_Instance()->m_renderWidth / 2;
    }

    Debug("Hmd::GetEyeOutputViewport Eye=%d %dx%d %dx%d\n", eEye, *pnX, *pnY, *pnWidth, *pnHeight);
}

void Hmd::GetProjectionRaw(vr::EVREye eye, float* left, float* right, float* top, float* bottom) {
    auto proj = fov_to_tangents(this->m_viewParams[eye].fov);
    *left = proj.vTopLeft.v[0];
    *right = proj.vBottomRight.v[0];
    *top = proj.vTopLeft.v[1];
    *bottom = proj.vBottomRight.v[1];

    Debug("Hmd::GetProjectionRaw Eye=%d %f %f %f %f\n", eye, *left, *right, *top, *bottom);
}

vr::DistortionCoordinates_t Hmd::ComputeDistortion(vr::EVREye, float u, float v) {
    return { { u, v }, { u, v }, { u, v } };
}

bool Hmd::ComputeInverseDistortion(
    vr::HmdVector2_t* pResult, vr::EVREye, uint32_t, float fU, float fV
) {
    pResult->v[0] = fU;
    pResult->v[1] = fV;
    return true;
}
