<p align="center"> <img width="500" src="resources/ALVR-Grey.svg"/> </p>

# ALVR - Air Light VR

[![badge-discord][]][link-discord] [![badge-matrix][]][link-matrix] [![badge-opencollective][]][link-opencollective]

Stream VR games from your PC to your headset over Wi-Fi or USB.  
This is a fork of [alvr-org/ALVR](https://github.com/alvr-org/ALVR) (upstream baseline: `4401c90e`).

## Differences from Upstream

-   **Multi-language i18n (English / Simplified Chinese) & CJK Font Support**
    -   Full English and Simplified Chinese localization across both the PC control software (Dashboard, Launcher, Settings schema, Presets, Notifications) and the Headset app (OpenXR Lobby HUD & action labels), with English kept verbatim from upstream.
    -   Automatically detects the OS locale at startup (Windows, Linux, macOS, Android), selecting Simplified Chinese or English and falling back to English for unsupported locales.
    -   Adds a live language selector dropdown (`System default` / `English` / `Simplified Chinese`) under **Settings > Extra** that switches immediately without restarting.
    -   Adds cross-platform system CJK font fallback for both PC (`egui`) and Headset OpenXR Lobby HUD rendering (with line wrapping).
-   **USB NCM Wired Streaming (with ADB Fallback)**
    -   Adds **Enable USB NCM** (enabled by default) under **Settings > Connection** for direct USB CDC-NCM networking on Meta Quest (Horizon OS), supporting dual-stack IPv6 link-local & IPv4 with native UDP streaming and no ADB port forwarding; disabling it falls back to the original ADB wired channel.
    -   Headset client automatically requests and releases `TRANSPORT_USB` in the foreground via Android `ConnectivityManager` and binds USB NCM mDNS announcements and UDP stream sockets via `android_setsocknetwork`.
-   **Hybrid Hand Tracking**
    -   Select **Hybrid** under **Settings > Presets > Hand tracking interaction**, then restart SteamVR. Physical controllers and bare hands share the same virtual controllers, with the same Estimated skeleton as SteamVR Input 2.0. Bare hands use ALVR gestures instead of separate Full hand devices for native pinch controls in apps like VRChat.
-   **Controller Battery Reporting to SteamVR**
    -   Queries left/right controller battery states via the ratified OpenXR extension `XR_EXT_interaction_profile_battery_state_display` (and fixes NUL-termination matching for `ExtensionSet::other`).
    -   Dynamically enables `Prop_DeviceProvidesBatteryStatus_Bool` in the SteamVR driver once controller battery telemetry is received.
-   **OpenVR SDK v2.18.4**
    -   Updates the `openvr` submodule from `v2.15.6` to `v2.18.4` and adapts `IVRChaperoneSetup::CommitWorkingCopy` (requires SteamVR ≥ 2.18 at runtime).
-   **Local Dependency Caching & Dev Package Name**
    -   Stores `cargo xtask prepare-deps` downloaded archives and extracted/built dependencies under the repository's `tmp/` directory and skips re-downloading or rebuilding already-present artifacts.
    -   Changes the development Android client package name to `alvr.client.novadev` so it can coexist alongside upstream ALVR builds.

### Direct download (latest version):
### [Windows Launcher](https://github.com/alvr-org/ALVR/releases/latest/download/alvr_launcher_windows.zip) | [Linux Launcher](https://github.com/alvr-org/ALVR/releases/latest/download/alvr_launcher_linux.tar.gz)

## Compatibility

|          VR Headset          |                                        Support                                         |
| :--------------------------: | :------------------------------------------------------------------------------------: |
|       Apple Vision Pro       |    :heavy_check_mark: ([store link](https://apps.apple.com/app/alvr/id6479728026))     |
|      Quest 1/2/3/3S/Pro      | :heavy_check_mark: ([store link](https://www.meta.com/experiences/7674846229245715) *) |
|     Pico Neo 3/4/4 Ultra     |                                   :heavy_check_mark:                                   |
|    Play For Dream YVR 1/2/MR |                                   :heavy_check_mark:                                   |
| Vive Focus 3/Vision/XR Elite |                                   :heavy_check_mark:                                   |
|     PhoneVR (smartphone)     |     :heavy_check_mark: ** ([repo](https://github.com/PhoneVR-Developers/PhoneVR))      |
|        Android/Monado        |                                   :warning: **                                         |
|           Lynx R1            |                                   :warning: ***                                        |
|          Oculus Go           |                 :x: ([old repo](https://github.com/polygraphene/ALVR))                 |

\* ALVR for Quest 1 is not available through the Meta store.  
\** Works on some smartphones, but has not been extensively tested.
\*** Temporarily removed, last supported on version [20.14.1](https://github.com/alvr-org/ALVR/releases/tag/v20.14.1).

#### OS Compatibility

|     PC OS      |                                    Support                                    |
| :------------: | :---------------------------------------------------------------------------: |
| Windows 10/11  | :heavy_check_mark: ([store link](https://store.steampowered.com/app/3312710)) |
| Windows XP/7/8 |                                      :x:                                      |
|     Linux      |                             :heavy_check_mark:****                            |
|     macOS      |                                      :x:                                      |

#### GPU Compatibility

|  Vendor  |                       Minimum Required                       |
| :------: | :----------------------------------------------------------: |
|  NVIDIA  |  GTX 10 series or newer                                      |
|   AMD    |  Radeon HD 7000 Series or newer                              |
|  Intel   |  Tiger Lake Intel Xe Graphics Gen12 Xe-LP iGPU, Arc or newer |

> [!WARNING]
> On laptops with both an integrated GPU (Intel or AMD iGPU) and a dedicated GPU (NVIDIA GTX/RTX, AMD HD/R5/R7), make sure to assign the dedicated GPU (or "high performance graphics adapter") to ALVR and SteamVR for the best performance and compatibility.  
> (NVIDIA: Nvidia Control Panel → 3D Settings → Application Settings; AMD: similar method)


\**** Please check the wiki for detailed compatibility information.

### Requirements

-   A supported standalone VR headset (see compatibility table above).
-   SteamVR.
-   A gaming PC or Laptop:
    -   See the [OS compatibility table](#os-compatibility) above.
    -   NVIDIA GPU with NVENC support, an AMD GPU with AMF VCE support, or an Intel GPU with VPL support, with the latest drivers. See the [specific models](#gpu-compatibility) above.

-   Network:
    -   802.11ac 5 GHz Wi-Fi for the headset, and wired Ethernet for the PC is recommended.
    -   The PC and the headset must be connected to the same router (or use a routed connection as described [here](https://github.com/alvr-org/ALVR/wiki/ALVR-v14-and-Above)).

## Installation

Follow the [installation guide](https://github.com/alvr-org/ALVR/wiki/Installation-guide).

## Troubleshooting

-   See the [Troubleshooting](https://github.com/alvr-org/ALVR/wiki/Troubleshooting) page, and [Linux Troubleshooting](https://github.com/alvr-org/ALVR/wiki/Linux-Troubleshooting) if applicable.
-   Configuration recommendations and additional information can be found [here](https://github.com/alvr-org/ALVR/wiki/Information-and-Recommendations).

## Uninstallation

Open `ALVR Dashboard.exe`, go to the `Installation` tab, then press `Remove firewall rules`.  
Close the ALVR window and delete the ALVR folder.

## Build from Source

Follow the [build guide](https://github.com/alvr-org/ALVR/wiki/Building-From-Source).

## Acknowledgments

-   **[alvr-org/ALVR](https://github.com/alvr-org/ALVR)** — Upstream ALVR organization, maintainers, and all contributors whose work this fork is built upon.
-   **[polygraphene/ALVR](https://github.com/polygraphene/ALVR)** — Original creator of ALVR.
-   **[Valve Software / OpenVR](https://github.com/ValveSoftware/openvr)** & **[Khronos Group / OpenXR](https://www.khronos.org/openxr/)** — Open VR/XR driver and runtime specifications.
-   All open-source libraries and communities powering ALVR (including FFmpeg, x264, libvpl, egui, wgpu, mdns-sd, and the Rust ecosystem).

## License

ALVR is licensed under the [MIT License](LICENSE).

## Privacy Policy

ALVR apps do not directly collect any personal data.

## Donate

If you would like to support this project, you can donate through our [Open Source Collective account](https://opencollective.com/alvr).

[badge-discord]: https://img.shields.io/discord/720612397580025886?style=for-the-badge&logo=discord&color=5865F2 "Join us on Discord"
[link-discord]: https://discord.gg/ALVR
[badge-matrix]: https://img.shields.io/static/v1?label=chat&message=%23alvr&style=for-the-badge&logo=matrix&color=blueviolet "Join us on Matrix"
[link-matrix]: https://matrix.to/#/#alvr:ckie.dev?via=ckie.dev
[badge-opencollective]: https://img.shields.io/opencollective/all/alvr?style=for-the-badge&logo=opencollective&color=79a3e6 "Donate"
[link-opencollective]: https://opencollective.com/alvr
