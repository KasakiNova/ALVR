#[cfg(target_os = "linux")]
mod linux_steamvr;
#[cfg(windows)]
mod windows_steamvr;

use crate::data_sources;
use alvr_adb::commands as adb;
use alvr_common::{
    anyhow::{Context, Result},
    debug, error,
    glam::bool,
    i18n::{tr, tr_with},
    parking_lot::Mutex,
    warn,
};
use alvr_filesystem::{self as afs};
use serde_json::{self, json};
use std::{
    ffi::OsStr,
    fs,
    marker::PhantomData,
    path::PathBuf,
    process::Command,
    thread,
    time::{Duration, Instant},
};
use sysinfo::{ProcessesToUpdate, System};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

// On Linux, spawned processes are children of the current process.
// We need to make sure to reap SteamVR processes spawned by us or they would not be able to be
// relaunched.
pub(super) fn spawn_and_reap(command: &mut Command) -> Result<()> {
    let mut child = command.spawn()?;

    thread::spawn(move || {
        child.wait().ok();
    });

    Ok(())
}
const DRIVER_KEY: &str = "driver_alvr_server";
const BLOCKED_KEY: &str = "blocked_by_safe_mode";

pub fn is_steamvr_running() -> bool {
    System::new_all()
        .processes_by_name(OsStr::new(&afs::exec_fname("vrserver")))
        .count()
        != 0
}

pub fn maybe_kill_steamvr() {
    let mut system = System::new_all();

    #[allow(unused_variables)]
    for process in system.processes_by_name(OsStr::new(&afs::exec_fname("vrmonitor"))) {
        debug!("Killing vrmonitor");

        #[cfg(target_os = "linux")]
        linux_steamvr::terminate_process(process);
        #[cfg(windows)]
        windows_steamvr::kill_process(process.pid().as_u32());

        thread::sleep(Duration::from_secs(1));
    }

    system.refresh_processes(ProcessesToUpdate::All, true);

    #[allow(unused_variables)]
    for process in system.processes_by_name(OsStr::new(&afs::exec_fname("vrserver"))) {
        debug!("Killing vrserver");

        #[cfg(target_os = "linux")]
        linux_steamvr::terminate_process(process);
        #[cfg(windows)]
        windows_steamvr::kill_process(process.pid().as_u32());

        thread::sleep(Duration::from_secs(1));
    }
}

fn steamvr_settings_path() -> Option<PathBuf> {
    // Prefer openvrpaths.vrpath's "config" entry, which works on both Windows (any Steam drive)
    // and Linux without relying on hardcoded install paths.
    if let Ok(paths_json) = alvr_server_io::load_openvr_paths_json()
        && let Some(config_paths) = paths_json.get("config")
        && let Some(config_dir) = alvr_server_io::from_openvr_paths(config_paths)
            .into_iter()
            .next()
    {
        let settings_path = config_dir.join("steamvr.vrsettings");
        return settings_path.exists().then_some(settings_path);
    }

    if cfg!(windows) {
        return None;
    }

    alvr_server_io::steamvr_settings_file_path().ok()
}

fn unblock_alvr_driver() -> Result<()> {
    let Some(path) = steamvr_settings_path() else {
        debug!("steamvr.vrsettings not found; skipping safe-mode unblock.");
        return Ok(());
    };

    let text = fs::read_to_string(&path).with_context(|| {
        tr_with(
            || format!("Failed to read {path:?}"),
            || format!("读取 {path:?} 失败"),
        )
    })?;
    let Some(new_text) = unblock_alvr_driver_within_vrsettings(text.as_str()).with_context(|| {
        tr(
            "Failed to rewrite .vrsettings.",
            "重写 .vrsettings 失败。",
        )
    })?
    else {
        return Ok(());
    };
    fs::write(&path, new_text).with_context(|| {
        tr(
            "Failed to write .vrsettings back after changing it.",
            "修改后写回 .vrsettings 失败。",
        )
    })?;
    Ok(())
}

// Reads steamvr.vrsettings and returns updated JSON only when the ALVR driver
// is currently blocked by SteamVR safe mode.
fn unblock_alvr_driver_within_vrsettings(text: &str) -> Result<Option<String>> {
    let mut settings = serde_json::from_str::<serde_json::Value>(text)?;
    let values = settings
        .as_object_mut()
        .with_context(|| tr("Failed to parse .vrsettings.", "解析 .vrsettings 失败。"))?;
    let blocked = values
        .get(DRIVER_KEY)
        .and_then(|driver| driver.get(BLOCKED_KEY))
        .and_then(|blocked| blocked.as_bool())
        .unwrap_or(false);

    if blocked {
        debug!("Unblocking ALVR driver in SteamVR.");
        if !values.contains_key(DRIVER_KEY) {
            values.insert(DRIVER_KEY.into(), json!({}));
        }
        let driver = settings[DRIVER_KEY].as_object_mut().with_context(|| {
            tr(
                "Did not find ALVR key in settings.",
                "在设置中未找到 ALVR 键。",
            )
        })?;
        driver.insert(BLOCKED_KEY.into(), json!(false)); // overwrites if present
        Ok(Some(serde_json::to_string_pretty(&settings)?))
    } else {
        debug!("ALVR is not blocked in SteamVR.");
        Ok(None)
    }
}

pub struct Launcher {
    _phantom: PhantomData<()>,
}

impl Launcher {
    pub fn launch_steamvr(&self) {
        // The ADB server might be left running because of an unclean termination of SteamVR.
        // Kill it unconditionally to ensure clean state, regardless of current connection mode.
        // Note: this will also kill a system-wide ADB server not started by ALVR.
        if let Some(path) = adb::get_adb_path(&crate::get_filesystem_layout()) {
            adb::kill_server(&path).ok();
        }

        #[cfg(target_os = "linux")]
        {
            if let Err(e) = linux_steamvr::maybe_unwrap_vrcompositor_launcher() {
                error!(
                    "{}",
                    tr_with(
                        || format!("Could not remove a leftover vrcompositor wrapper: {e}"),
                        || format!("无法移除残留的 vrcompositor 包装器：{e}"),
                    )
                );
            }
            linux_steamvr::linux_hardware_checks();
        }

        let alvr_driver_dir = crate::get_filesystem_layout().openvr_driver_root_dir;

        // Make sure to unregister any other ALVR driver because it would cause a socket conflict
        let other_alvr_dirs = alvr_server_io::get_registered_drivers()
            .unwrap_or_default()
            .into_iter()
            .filter(|path| {
                path.to_string_lossy().to_lowercase().contains("alvr") && *path != alvr_driver_dir
            })
            .collect::<Vec<_>>();
        alvr_server_io::driver_registration(&other_alvr_dirs, false).ok();

        alvr_server_io::driver_registration(&[alvr_driver_dir], true).ok();

        if let Err(err) = unblock_alvr_driver() {
            warn!(
                "{}",
                tr_with(
                    || format!("Failed to unblock ALVR driver: {err:?}"),
                    || format!("解除 ALVR 驱动安全模式阻止失败：{err:?}"),
                )
            );
        }

        if is_steamvr_running() {
            return;
        }

        debug!("SteamVR is dead. Launching...");

        if data_sources::get_read_only_local_session()
            .settings()
            .extra
            .steamvr_launcher
            .direct_launch
        {
            let start_script = afs::filesystem_layout_invalid().server_start_script();

            if start_script.exists() {
                debug!("Running VR server start script: {}", start_script.display());

                if let Err(e) = spawn_and_reap(&mut Command::new(&start_script)) {
                    error!(
                        "{}",
                        tr_with(
                            || format!("Failed to run VR server start script: {e}"),
                            || format!("运行 VR 服务端启动脚本失败：{e}"),
                        )
                    );
                }
            } else if let Ok(steamvr_bin_dir) =
                alvr_server_io::steamvr_root_dir().map(|root| root.join("bin"))
            {
                let steamvr_path = if cfg!(windows) {
                    steamvr_bin_dir.join("win64").join("vrstartup.exe")
                } else {
                    steamvr_bin_dir.join("vrmonitor.sh")
                };

                debug!("Launching SteamVR from path: {}", steamvr_path.display());

                if let Err(e) = spawn_and_reap(&mut Command::new(&steamvr_path)) {
                    error!(
                        "{}",
                        tr_with(
                            || format!(
                                "Failed to run SteamVR from automatically detected path {} with error: {e}",
                                steamvr_path.display()
                            ),
                            || format!(
                                "无法从自动检测的路径 {} 启动 SteamVR，错误：{e}",
                                steamvr_path.display()
                            ),
                        )
                    );
                }
            } else {
                error!(
                    "{}",
                    tr(
                        "Failed to find SteamVR files to directly launch SteamVR",
                        "未找到 SteamVR 文件，无法直接启动 SteamVR",
                    )
                );
            }
        } else {
            #[cfg(windows)]
            windows_steamvr::launch_steamvr_with_steam();

            #[cfg(target_os = "linux")]
            linux_steamvr::launch_steamvr_with_steam();
        }
    }

    pub fn ensure_steamvr_shutdown(&self) {
        debug!("Waiting for SteamVR to shutdown...");
        let start_time = Instant::now();
        while start_time.elapsed() < SHUTDOWN_TIMEOUT && is_steamvr_running() {
            thread::sleep(Duration::from_millis(500));
        }

        maybe_kill_steamvr();
    }

    pub fn restart_steamvr(&self) {
        self.ensure_steamvr_shutdown();
        self.launch_steamvr();
    }
}

// Singleton with exclusive access
pub static LAUNCHER: Mutex<Launcher> = Mutex::new(Launcher {
    _phantom: PhantomData,
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unblock_alvr_driver_clears_safe_mode_flag() {
        let input = r#"{"driver_alvr_server": {"blocked_by_safe_mode": true, "enable": true}}"#;
        let output = unblock_alvr_driver_within_vrsettings(input)
            .unwrap()
            .expect("expected updated settings when blocked");
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["driver_alvr_server"]["blocked_by_safe_mode"], false);
        assert_eq!(parsed["driver_alvr_server"]["enable"], true);
    }

    #[test]
    fn unblock_alvr_driver_noops_when_not_blocked() {
        let input = r#"{"driver_alvr_server": {"blocked_by_safe_mode": false}}"#;
        assert!(
            unblock_alvr_driver_within_vrsettings(input)
                .unwrap()
                .is_none()
        );

        let missing = r#"{"steamvr": {}}"#;
        assert!(
            unblock_alvr_driver_within_vrsettings(missing)
                .unwrap()
                .is_none()
        );
    }
}
