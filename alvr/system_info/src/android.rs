use crate::{Platform, UsbNcmNetworkInfo};
use alvr_common::{debug, info, parking_lot::Mutex, warn};
use jni::{
    Env, JavaVM,
    errors::Result as JniResult,
    jni_sig, jni_str,
    objects::{JObject, JObjectArray, JString},
    refs::{Global, Reference},
    strings::JNIStr,
    sys::jobject,
};
use std::{
    ffi::CStr,
    net::{IpAddr, Ipv4Addr},
};

const TRANSPORT_USB: i32 = 8; // NetworkCapabilities.TRANSPORT_USB (API 31+)
const NET_CAPABILITY_INTERNET: i32 = 12; // NetworkCapabilities.NET_CAPABILITY_INTERNET
const NET_CAPABILITY_TRUSTED: i32 = 14; // NetworkCapabilities.NET_CAPABILITY_TRUSTED

static USB_NCM_CALLBACK: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);

pub const MICROPHONE_PERMISSION: &str = "android.permission.RECORD_AUDIO";

pub fn vm() -> JavaVM {
    unsafe { JavaVM::from_raw(ndk_context::android_context().vm().cast()) }
}

pub fn context() -> jobject {
    ndk_context::android_context().context().cast()
}

fn get_api_level() -> i32 {
    vm().attach_current_thread(|env| {
        env.get_static_field(
            jni_str!("android/os/Build$VERSION"),
            jni_str!("SDK_INT"),
            jni_sig!("I"),
        )?
        .i()
    })
    .unwrap()
}

/// Requests missing permissions together without waiting for the user's response.
pub fn try_get_permissions(permissions: &[&str]) {
    vm().attach_current_thread(|env| {
        let mut missing_permissions = Vec::new();
        for permission in permissions {
            let permission = env.new_string(permission)?;
            let permission_status = env
                .call_method(
                    unsafe { JObject::global_kind_from_raw(context()) },
                    jni_str!("checkSelfPermission"),
                    jni_sig!("(Ljava/lang/String;)I"),
                    &[(&permission).into()],
                )?
                .i()?;

            if permission_status != 0 {
                missing_permissions.push(permission);
            }
        }

        if !missing_permissions.is_empty() {
            let permissions =
                JObjectArray::<JString>::new(env, missing_permissions.len(), JString::null())?;
            for (index, permission) in missing_permissions.iter().enumerate() {
                permissions.set_element(env, index, permission)?;
            }

            env.call_method(
                unsafe { JObject::global_kind_from_raw(context()) },
                jni_str!("requestPermissions"),
                jni_sig!("([Ljava/lang/String;I)V"),
                &[(&permissions).into(), 0.into()],
            )?;
            // todo: handle case where permission is rejected
        }

        JniResult::Ok(())
    })
    .unwrap();
}

pub fn try_get_permission(permission: &str) {
    try_get_permissions(&[permission]);
}

pub fn build_string(ty: &CStr) -> String {
    vm().attach_current_thread(|env| {
        let jname = env
            .get_static_field(
                jni_str!("android/os/Build"),
                JNIStr::from_cstr(ty).unwrap(),
                jni_sig!("Ljava/lang/String;"),
            )?
            .l()?;
        JniResult::Ok(env.cast_local::<JString>(jname)?.to_string())
    })
    .unwrap()
}

pub fn device_name() -> String {
    build_string(c"DEVICE")
}

pub fn model_name() -> String {
    build_string(c"MODEL")
}

pub fn manufacturer_name() -> String {
    build_string(c"MANUFACTURER")
}

pub fn product_name() -> String {
    build_string(c"PRODUCT")
}

fn get_system_service<'a>(env: &mut Env<'a>, service_name: &str) -> JniResult<JObject<'a>> {
    let service_str = env.new_string(service_name)?;

    env.call_method(
        unsafe { JObject::global_kind_from_raw(context()) },
        jni_str!("getSystemService"),
        jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
        &[(&service_str).into()],
    )?
    .l()
}

// Note: tried and failed to use libc
pub fn local_ip() -> IpAddr {
    let wifi_ip = vm()
        .attach_current_thread(|env| {
            let res = (|| -> JniResult<IpAddr> {
                let wifi_manager = get_system_service(env, "wifi")?;
                if wifi_manager.is_null() {
                    return Ok(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
                }
                let wifi_info = env
                    .call_method(
                        wifi_manager,
                        jni_str!("getConnectionInfo"),
                        jni_sig!("()Landroid/net/wifi/WifiInfo;"),
                        &[],
                    )?
                    .l()?;
                if wifi_info.is_null() {
                    return Ok(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
                }
                let ip_i32 = env
                    .call_method(wifi_info, jni_str!("getIpAddress"), jni_sig!("()I"), &[])?
                    .i()?;

                let ip_arr = ip_i32.to_le_bytes();

                Ok(IpAddr::V4(Ipv4Addr::new(
                    ip_arr[0], ip_arr[1], ip_arr[2], ip_arr[3],
                )))
            })();

            if res.is_err() {
                clear_exception(env);
            }
            res
        })
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));

    if !wifi_ip.is_unspecified() {
        return wifi_ip;
    }

    if let Some(ncm) = usb_ncm_network_info() {
        if let Some(v4) = ncm.addrs.iter().find(|ip| ip.is_ipv4()) {
            return *v4;
        }
        if let Some(addr) = ncm.addrs.first() {
            return *addr;
        }
    }

    IpAddr::V4(Ipv4Addr::UNSPECIFIED)
}

fn clear_exception(env: &Env) {
    if env.exception_check() {
        env.exception_clear();
    }
}

pub fn init_system_language() -> alvr_common::Language {
    let locale_tag = vm()
        .attach_current_thread(|env| {
            let res = (|| -> JniResult<Option<String>> {
                let locale = env
                    .call_static_method(
                        jni_str!("java/util/Locale"),
                        jni_str!("getDefault"),
                        jni_sig!("()Ljava/util/Locale;"),
                        &[],
                    )?
                    .l()?;
                if locale.is_null() {
                    return Ok(None);
                }

                let tag_obj = env
                    .call_method(
                        &locale,
                        jni_str!("toLanguageTag"),
                        jni_sig!("()Ljava/lang/String;"),
                        &[],
                    )?
                    .l()?;
                if tag_obj.is_null() {
                    return Ok(None);
                }

                Ok(Some(env.cast_local::<JString>(tag_obj)?.to_string()))
            })();

            if res.is_err() {
                clear_exception(env);
            }
            res
        })
        .ok()
        .flatten();

    match locale_tag {
        Some(tag) => alvr_common::i18n::init_from_locale_tag(&tag),
        None => alvr_common::i18n::init_from_locale_tag(""),
    }
}

fn get_api_level_checked() -> Option<i32> {
    vm().attach_current_thread(|env| {
        let res = env
            .get_static_field(
                jni_str!("android/os/Build$VERSION"),
                jni_str!("SDK_INT"),
                jni_sig!("I"),
            )
            .and_then(|v| v.i());
        if res.is_err() {
            clear_exception(env);
        }
        res
    })
    .ok()
}

pub fn request_usb_ncm() {
    let current_platform = crate::platform(None, None);
    if !current_platform.is_quest() || current_platform == Platform::Quest1 {
        return;
    }

    if get_api_level_checked().is_none_or(|api| api < 31) {
        return;
    }

    let mut callback_slot = USB_NCM_CALLBACK.lock();
    if callback_slot.is_some() {
        return;
    }

    let result = vm().attach_current_thread(|env| {
        let res = (|| -> JniResult<Option<Global<JObject<'static>>>> {
            let connectivity_manager = get_system_service(env, "connectivity")?;
            if connectivity_manager.is_null() {
                return Ok(None);
            }

            let builder = env.new_object(
                jni_str!("android/net/NetworkRequest$Builder"),
                jni_sig!("()V"),
                &[],
            )?;
            let builder = env
                .call_method(
                    &builder,
                    jni_str!("addTransportType"),
                    jni_sig!("(I)Landroid/net/NetworkRequest$Builder;"),
                    &[TRANSPORT_USB.into()],
                )?
                .l()?;
            let builder = env
                .call_method(
                    &builder,
                    jni_str!("removeCapability"),
                    jni_sig!("(I)Landroid/net/NetworkRequest$Builder;"),
                    &[NET_CAPABILITY_INTERNET.into()],
                )?
                .l()?;
            let builder = env
                .call_method(
                    &builder,
                    jni_str!("removeCapability"),
                    jni_sig!("(I)Landroid/net/NetworkRequest$Builder;"),
                    &[NET_CAPABILITY_TRUSTED.into()],
                )?
                .l()?;
            let request = env
                .call_method(
                    &builder,
                    jni_str!("build"),
                    jni_sig!("()Landroid/net/NetworkRequest;"),
                    &[],
                )?
                .l()?;

            // ConnectivityManager.NetworkCallback is a concrete class with a public no-arg
            // constructor, so pure JNI can hold the request without custom Java/DEX bytecode.
            let callback = env.new_object(
                jni_str!("android/net/ConnectivityManager$NetworkCallback"),
                jni_sig!("()V"),
                &[],
            )?;
            let global_callback = env.new_global_ref(&callback)?;

            env.call_method(
                &connectivity_manager,
                jni_str!("requestNetwork"),
                jni_sig!(
                    "(Landroid/net/NetworkRequest;Landroid/net/ConnectivityManager$NetworkCallback;)V"
                ),
                &[(&request).into(), (&callback).into()],
            )?;

            Ok(Some(global_callback))
        })();

        if res.is_err() {
            clear_exception(env);
        }
        res
    });

    match result {
        Ok(Some(global_callback)) => {
            *callback_slot = Some(global_callback);
            info!("Requested Android USB NCM network");
        }
        Ok(None) => {
            debug!("ConnectivityManager unavailable; skipping USB NCM request");
        }
        Err(e) => {
            warn!("Failed to request USB NCM network: {e}");
        }
    }
}

pub fn release_usb_ncm() {
    unregister_usb_ncm_nsd_service();

    let Some(callback) = USB_NCM_CALLBACK.lock().take() else {
        return;
    };

    let result = vm().attach_current_thread(|env| {
        let res = (|| -> JniResult<()> {
            let connectivity_manager = get_system_service(env, "connectivity")?;
            if connectivity_manager.is_null() {
                return Ok(());
            }

            let cb_obj: &JObject = &callback;
            env.call_method(
                &connectivity_manager,
                jni_str!("unregisterNetworkCallback"),
                jni_sig!("(Landroid/net/ConnectivityManager$NetworkCallback;)V"),
                &[cb_obj.into()],
            )?;

            Ok(())
        })();

        if res.is_err() {
            // Horizon OS auto-unregisters the callback after a 30s consent timeout or denial,
            // causing unregisterNetworkCallback to throw IllegalArgumentException.
            clear_exception(env);
        }
        res
    });

    if let Err(e) = result {
        debug!("Failed to unregister USB NCM callback (may already be released): {e}");
    }
}

pub fn usb_ncm_network_info() -> Option<UsbNcmNetworkInfo> {
    if get_api_level_checked().is_none_or(|api| api < 31) {
        return None;
    }

    let result = vm().attach_current_thread(|env| {
        let res = (|| -> JniResult<Option<UsbNcmNetworkInfo>> {
            let connectivity_manager = get_system_service(env, "connectivity")?;
            if connectivity_manager.is_null() {
                return Ok(None);
            }

            let networks_obj = env
                .call_method(
                    &connectivity_manager,
                    jni_str!("getAllNetworks"),
                    jni_sig!("()[Landroid/net/Network;"),
                    &[],
                )?
                .l()?;
            if networks_obj.is_null() {
                return Ok(None);
            }

            let networks = env.cast_local::<JObjectArray<JObject>>(networks_obj)?;
            let count = networks.len(env)?;

            for i in 0..count {
                let network = networks.get_element(env, i)?;
                if network.is_null() {
                    continue;
                }

                let caps = env
                    .call_method(
                        &connectivity_manager,
                        jni_str!("getNetworkCapabilities"),
                        jni_sig!("(Landroid/net/Network;)Landroid/net/NetworkCapabilities;"),
                        &[(&network).into()],
                    )?
                    .l()?;
                if caps.is_null() {
                    continue;
                }

                let has_usb = env
                    .call_method(
                        &caps,
                        jni_str!("hasTransport"),
                        jni_sig!("(I)Z"),
                        &[TRANSPORT_USB.into()],
                    )?
                    .z()?;
                if !has_usb {
                    continue;
                }

                let net_handle = env
                    .call_method(&network, jni_str!("getNetworkHandle"), jni_sig!("()J"), &[])?
                    .j()? as u64;

                let bandwidth_raw = env
                    .call_method(
                        &caps,
                        jni_str!("getLinkDownstreamBandwidthKbps"),
                        jni_sig!("()I"),
                        &[],
                    )?
                    .i()?;
                let bandwidth_kbps = (bandwidth_raw > 0).then_some(bandwidth_raw as u32);

                let link_props = env
                    .call_method(
                        &connectivity_manager,
                        jni_str!("getLinkProperties"),
                        jni_sig!("(Landroid/net/Network;)Landroid/net/LinkProperties;"),
                        &[(&network).into()],
                    )?
                    .l()?;
                if link_props.is_null() {
                    continue;
                }

                let iface_obj = env
                    .call_method(
                        &link_props,
                        jni_str!("getInterfaceName"),
                        jni_sig!("()Ljava/lang/String;"),
                        &[],
                    )?
                    .l()?;
                let interface_name = if iface_obj.is_null() {
                    String::new()
                } else {
                    env.cast_local::<JString>(iface_obj)?.to_string()
                };

                let mut scope_id = 0u32;
                if !interface_name.is_empty() {
                    let iface_jstr = env.new_string(&interface_name)?;
                    let net_iface = env
                        .call_static_method(
                            jni_str!("java/net/NetworkInterface"),
                            jni_str!("getByName"),
                            jni_sig!("(Ljava/lang/String;)Ljava/net/NetworkInterface;"),
                            &[(&iface_jstr).into()],
                        )?
                        .l()?;
                    if !net_iface.is_null() {
                        let idx = env
                            .call_method(&net_iface, jni_str!("getIndex"), jni_sig!("()I"), &[])?
                            .i()?;
                        if idx > 0 {
                            scope_id = idx as u32;
                        }
                    }
                }

                let mut addrs = Vec::new();
                let link_addrs = env
                    .call_method(
                        &link_props,
                        jni_str!("getLinkAddresses"),
                        jni_sig!("()Ljava/util/List;"),
                        &[],
                    )?
                    .l()?;
                if !link_addrs.is_null() {
                    let size = env
                        .call_method(&link_addrs, jni_str!("size"), jni_sig!("()I"), &[])?
                        .i()?;
                    for j in 0..size {
                        let link_addr = env
                            .call_method(
                                &link_addrs,
                                jni_str!("get"),
                                jni_sig!("(I)Ljava/lang/Object;"),
                                &[j.into()],
                            )?
                            .l()?;
                        if link_addr.is_null() {
                            continue;
                        }
                        let inet_addr = env
                            .call_method(
                                &link_addr,
                                jni_str!("getAddress"),
                                jni_sig!("()Ljava/net/InetAddress;"),
                                &[],
                            )?
                            .l()?;
                        if inet_addr.is_null() {
                            continue;
                        }
                        let host_addr_obj = env
                            .call_method(
                                &inet_addr,
                                jni_str!("getHostAddress"),
                                jni_sig!("()Ljava/lang/String;"),
                                &[],
                            )?
                            .l()?;
                        if host_addr_obj.is_null() {
                            continue;
                        }
                        let host_addr = env.cast_local::<JString>(host_addr_obj)?.to_string();
                        let ip_str = host_addr.split('%').next().unwrap_or(&host_addr);
                        if let Ok(ip) = ip_str.parse::<IpAddr>()
                            && !ip.is_unspecified()
                            && !ip.is_loopback()
                            && !addrs.contains(&ip)
                        {
                            addrs.push(ip);
                        }
                    }
                }

                return Ok(Some(UsbNcmNetworkInfo {
                    net_handle,
                    interface_name,
                    scope_id,
                    addrs,
                    bandwidth_kbps,
                }));
            }

            Ok(None)
        })();

        if res.is_err() {
            clear_exception(env);
        }
        res
    });

    match result {
        Ok(info) => info,
        Err(e) => {
            debug!("Failed to query USB NCM network info: {e}");
            None
        }
    }
}

// Android's NsdManager.RegistrationListener is a Java interface with no concrete AOSP
// implementation (and NsdServiceInfo.setNetwork requires API 33+, whereas Quest 2 is API 32).
// USB NCM mDNS announcements are sent directly over an android_setsocknetwork-bound UDP socket
// in alvr_client_core instead.
pub fn register_usb_ncm_nsd_service(
    _hostname: &str,
    _protocol_id: &str,
    _port: u16,
    _ncm_addrs: &[IpAddr],
) {
}

pub fn unregister_usb_ncm_nsd_service() {}

// This is needed to avoid wifi scans that disrupt streaming.
// Code inspired from https://github.com/Meumeu/WiVRn/blob/master/client/application.cpp
pub fn set_wifi_lock(enabled: bool) {
    vm().attach_current_thread(|env| {
        let wifi_manager = get_system_service(env, "wifi")?;

        fn set_lock<'a>(env: &mut Env<'a>, lock: &JObject, enabled: bool) -> JniResult<()> {
            env.call_method(
                lock,
                jni_str!("setReferenceCounted"),
                jni_sig!("(Z)V"),
                &[false.into()],
            )?;
            env.call_method(
                &lock,
                if enabled {
                    jni_str!("acquire")
                } else {
                    jni_str!("release")
                },
                jni_sig!("()V"),
                &[],
            )?;

            let lock_is_aquired = env
                .call_method(lock, jni_str!("isHeld"), jni_sig!("()Z"), &[])?
                .z()?;

            if lock_is_aquired != enabled {
                warn!("Failed to set wifi lock: expected {enabled}, got {lock_is_aquired}");
            }

            JniResult::Ok(())
        }

        let wifi_lock_jstring = env.new_string("alvr_wifi_lock")?;
        let wifi_lock = env
            .call_method(
                &wifi_manager,
                jni_str!("createWifiLock"),
                jni_sig!("(ILjava/lang/String;)Landroid/net/wifi/WifiManager$WifiLock;"),
                &[
                    if get_api_level() >= 29 {
                        // Recommended for virtual reality since it disables WIFI scans
                        4 // WIFI_MODE_FULL_LOW_LATENCY
                    } else {
                        3 // WIFI_MODE_FULL_HIGH_PERF
                    }
                    .into(),
                    (&wifi_lock_jstring).into(),
                ],
            )?
            .l()?;
        set_lock(env, &wifi_lock, enabled)?;

        let multicast_lock_jstring = env.new_string("alvr_multicast_lock")?;
        let multicast_lock = env
            .call_method(
                wifi_manager,
                jni_str!("createMulticastLock"),
                jni_sig!("(Ljava/lang/String;)Landroid/net/wifi/WifiManager$MulticastLock;"),
                &[(&multicast_lock_jstring).into()],
            )?
            .l()?;
        set_lock(env, &multicast_lock, enabled)?;

        JniResult::Ok(())
    })
    .unwrap();
}

pub fn get_battery_status() -> (f32, bool) {
    vm().attach_current_thread(|env| {
        let intent_action_jstring = env.new_string("android.intent.action.BATTERY_CHANGED")?;
        let intent_filter = env.new_object(
            jni_str!("android/content/IntentFilter"),
            jni_sig!("(Ljava/lang/String;)V"),
            &[(&intent_action_jstring).into()],
        )?;
        let battery_intent = env
            .call_method(
                unsafe { JObject::global_kind_from_raw(context()) },
                jni_str!("registerReceiver"),
                jni_sig!(
                    "(Landroid/content/BroadcastReceiver;Landroid/content/IntentFilter;)Landroid/content/Intent;"
                ),
                &[(&JObject::null()).into(), (&intent_filter).into()],
            )?
            .l()?;

        fn get_battery_value<'a>(env: &mut Env<'a>, battery_intent: &JObject, key: &str) -> JniResult<i32> {
            let key_jstring = env.new_string(key)?;
            env.call_method(
                battery_intent,
                jni_str!("getIntExtra"),
                jni_sig!("(Ljava/lang/String;I)I"),
                &[(&key_jstring).into(), (-1).into()],
            )?
            .i()
        }

        let level = get_battery_value(env, &battery_intent, "level")?;
        let scale = get_battery_value(env, &battery_intent, "scale")?;
        let plugged = get_battery_value(env, &battery_intent, "plugged")?;

        JniResult::Ok((level as f32 / scale as f32, plugged > 0))
    })
    .unwrap()
}
