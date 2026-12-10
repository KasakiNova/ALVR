#pragma once

#include <algorithm>
#include <cassert>
#include <cstdint>
#include <cstring>
#include <fcntl.h>
#include <functional>
#include <iostream>
#ifdef ALVR_SLICE_STREAM_GPL
#include <mutex>
#endif
#include <optional>
#include <sstream>
#include <stdexcept>
#include <string>
#include <string_view>
#include <vector>

#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>

#define VULKAN_HPP_NO_CONSTRUCTORS
#include <vulkan/vulkan.h>
#include <vulkan/vulkan.hpp>
#include <vulkan/vulkan_core.h>
#include <vulkan/vulkan_enums.hpp>
#include <vulkan/vulkan_handles.hpp>
#include <vulkan/vulkan_structs.hpp>

#include "utils.hpp"

#include "alvr_server/Logger.h"

extern "C" {
#include <libavutil/log.h>
}

extern "C" uint32_t GetSteamVrVulkanInstanceExtensions(char* extensions, uint32_t capacity);
extern "C" void* GetSteamVrVulkanPhysicalDevice(void* instance);

namespace alvr {

enum class Vendor { Amd, Intel, Nvidia };

class VkContext {
public:
    vk::Instance instance;
    vk::PhysicalDevice physDev;
    vk::Device dev;

    vk::detail::DispatchLoaderDynamic dispatch;

    struct Meta {
        Vendor vendor;

        std::vector<char const*> instExtensions;
        std::vector<char const*> devExtensions;

        vk::PhysicalDeviceVulkan12Features feats12;
        vk::PhysicalDeviceFeatures2 feats;

        u32 queueFamily;
        u32 queueIndex;
    } meta;

private:
    vk::Queue queue;
#ifdef ALVR_SLICE_STREAM_GPL
    std::mutex queueMutex;
#endif

    void sharedInit() {
        auto devProps = physDev.getProperties2();

        if (devProps.properties.vendorID == 0x1002)
            meta.vendor = Vendor::Amd;
        else if (devProps.properties.vendorID == 0x8086)
            meta.vendor = Vendor::Intel;
        else if (devProps.properties.vendorID == 0x10de)
            meta.vendor = Vendor::Nvidia;

        dispatch = { instance, vkGetInstanceProcAddr };
    }

public:
    bool initialized = false;

    void init() {
        std::vector<std::string> wantedInstExts
            = { VK_KHR_GET_PHYSICAL_DEVICE_PROPERTIES_2_EXTENSION_NAME };
        const auto length = GetSteamVrVulkanInstanceExtensions(nullptr, 0);
        if (length != 0) {
            std::string extensions(length, '\0');
            const auto written = GetSteamVrVulkanInstanceExtensions(extensions.data(), length);
            if (written > length) {
                throw std::runtime_error(
                    "SteamVR Vulkan extension list changed during initialization"
                );
            }
            extensions.resize(written == 0 ? 0 : written - 1);
            std::istringstream names(extensions);
            for (std::string name; names >> name;) {
                if (std::find(wantedInstExts.begin(), wantedInstExts.end(), name)
                    == wantedInstExts.end()) {
                    wantedInstExts.push_back(std::move(name));
                }
            }
        }

        auto availInstExts = vk::enumerateInstanceExtensionProperties();
        std::vector<const char*> acquiredInstExts;
        for (auto const& wantedName : wantedInstExts) {
            auto it = std::find_if(availInstExts.begin(), availInstExts.end(), [&](auto& ext) {
                return wantedName == ext.extensionName.data();
            });
            if (it == availInstExts.end()) {
                throw std::runtime_error("Missing Vulkan instance extension: " + wantedName);
            }
            acquiredInstExts.push_back(wantedName.c_str());
        }

        vk::ApplicationInfo appInfo {
            .pApplicationName = "ALVR",
            .apiVersion = VK_API_VERSION_1_2,
        };
        vk::InstanceCreateInfo instanceCI {
            .pApplicationInfo = &appInfo,
            .enabledExtensionCount = static_cast<uint32_t>(acquiredInstExts.size()),
            .ppEnabledExtensionNames = acquiredInstExts.data(),
        };
        instance = vk::createInstance(instanceCI);
        auto physDevs = instance.enumeratePhysicalDevices();

        const auto selected = vk::PhysicalDevice(
            reinterpret_cast<VkPhysicalDevice>(
                GetSteamVrVulkanPhysicalDevice(static_cast<VkInstance>(instance))
            )
        );
        if (selected && std::find(physDevs.begin(), physDevs.end(), selected) != physDevs.end()) {
            physDev = selected;
        } else if (!selected && physDevs.size() == 1) {
            physDev = physDevs.front();
        } else {
            throw std::runtime_error(
                "SteamVR did not identify the Vulkan device for shared textures"
            );
        }

        auto devProps = physDev.getProperties2();
        Info(
            "Vulkan physical device: %s (vendorID=0x%04x)",
            devProps.properties.deviceName.data(),
            (unsigned)devProps.properties.vendorID
        );

        auto queueFamilyProps = physDev.getQueueFamilyProperties();

        std::optional<u32> wantedQueueFamily;

        for (u32 i = 0; i < queueFamilyProps.size(); ++i) {
            auto& props = queueFamilyProps[i];
            bool isGraphics = static_cast<bool>(props.queueFlags & vk::QueueFlagBits::eGraphics);
            bool isCompute = static_cast<bool>(props.queueFlags & vk::QueueFlagBits::eCompute);

            if (isCompute && (!wantedQueueFamily.has_value() || !isGraphics)) {
                wantedQueueFamily = i;
            }
        }
        meta.queueFamily = wantedQueueFamily.value();
        meta.queueIndex = 0;

        std::vector<std::string_view> wantedExts = {
            VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME,
            VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME,
            VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME,
            VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME,
            VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME,
            VK_EXT_EXTERNAL_MEMORY_HOST_EXTENSION_NAME,
            VK_KHR_PUSH_DESCRIPTOR_EXTENSION_NAME,
            VK_KHR_SAMPLER_YCBCR_CONVERSION_EXTENSION_NAME,
            VK_EXT_PHYSICAL_DEVICE_DRM_EXTENSION_NAME,
            VK_EXT_CALIBRATED_TIMESTAMPS_EXTENSION_NAME,
            VK_KHR_COPY_COMMANDS_2_EXTENSION_NAME,
        };

        auto availExts = physDev.enumerateDeviceExtensionProperties();

        std::vector<char const*> acquiredExts;
        for (auto name : wantedExts) {
            auto it = std::find_if(availExts.begin(), availExts.end(), [&](auto& other) {
                return name == (const char*)other.extensionName;
            });
            if (it != availExts.end())
                acquiredExts.push_back(name.data());
        }

        f32 queuePrio = 1.f;
        vk::DeviceQueueCreateInfo queueCI {
            .queueFamilyIndex = meta.queueFamily,
            .queueCount = 1,
            .pQueuePriorities = &queuePrio,
        };

        meta.feats12 = vk::PhysicalDeviceVulkan12Features {
            .timelineSemaphore = 1,
        };

        meta.feats = vk::PhysicalDeviceFeatures2 {
            .pNext = &meta.feats12,
            .features = {
                .robustBufferAccess = true,
                .samplerAnisotropy = true,
            },
        };
        vk::DeviceCreateInfo devCI {
            .pNext = &meta.feats,
            .queueCreateInfoCount = 1,
            .pQueueCreateInfos = &queueCI,
            .enabledExtensionCount = static_cast<u32>(acquiredExts.size()),
            .ppEnabledExtensionNames = acquiredExts.data(),
        };
        dev = physDev.createDevice(devCI);

        meta.devExtensions = acquiredExts;

        queue = dev.getQueue(wantedQueueFamily.value(), meta.queueIndex);

        sharedInit();
        initialized = true;
    }

    void useQueue(std::function<void(vk::Queue&)> fn) {
#ifdef ALVR_SLICE_STREAM_GPL
        std::lock_guard<std::mutex> lock(queueMutex);
#endif
        fn(queue);
    }

    void destroy() {
        if (dev) {
            dev.destroy();
            dev = nullptr;
        }
        if (instance) {
            instance.destroy();
            instance = nullptr;
        }
        initialized = false;
    }
};

}
