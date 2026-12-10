use crate::{
    BuildPlatform,
    build::{self, Profile},
    command,
    dependencies::{self, OpenXRLoadersSelection},
    version,
};
use alvr_filesystem as afs;
use alvr_system_info::{PACKAGE_NAME_GITHUB_DEV, PACKAGE_NAME_GITHUB_STABLE, PACKAGE_NAME_STORE};
use std::{fs, path::Path};
use xshell::{Shell, cmd};

pub enum ReleaseFlavor {
    GitHub,
    MetaStore,
    PicoStore,
}

pub fn generate_licenses(licenses_output: &Path) {
    let sh = Shell::new().unwrap();
    cmd!(sh, "cargo install cargo-about --version 0.8.4 --locked")
        .run()
        .unwrap();
    let licenses_template = afs::crate_dir("xtask").join("licenses_template.hbs");
    cmd!(
        sh,
        "cargo about generate {licenses_template} -o {licenses_output}"
    )
    .run()
    .unwrap();
}

pub fn check_licenses() {
    generate_licenses(&std::env::temp_dir().join("dependencies.html"));
}

pub fn include_base_licenses(root_path: &Path) {
    let sh = Shell::new().unwrap();

    let licenses_dir = root_path.join("licenses");
    sh.create_dir(&licenses_dir).unwrap();
    sh.copy_file(
        afs::workspace_dir().join("LICENSE"),
        licenses_dir.join("ALVR.txt"),
    )
    .unwrap();

    generate_licenses(&licenses_dir.join("dependencies.html"));
}

const COMBINED_WORK_GPL_NOTICE: &str = "\
This ALVR binary package includes the `alvr-slice-stream` module,\n\
which is licensed under GNU General Public License v3.0 or later (GPL-3.0-or-later).\n\
\n\
Accordingly, this combined binary distribution is governed as a whole by the GNU GPL v3.0 or\n\
later (GPLv3 Sections 5-6). See `LICENSE-alvr-slice-stream-GPL-3.0.txt` for the full license\n\
text. Distributors must provide Corresponding Source for the combined build.\n";

fn include_slice_stream_gpl_licenses(licenses_dir: &Path) {
    let sh = Shell::new().unwrap();
    sh.create_dir(licenses_dir).unwrap();

    let submodule_license = afs::workspace_dir().join("alvr-modules/LICENSE");
    sh.copy_file(
        submodule_license,
        licenses_dir.join("LICENSE-alvr-slice-stream-GPL-3.0.txt"),
    )
    .unwrap();
    fs::write(
        licenses_dir.join("COMBINED-WORK-GPL-3.0-NOTICE.txt"),
        COMBINED_WORK_GPL_NOTICE,
    )
    .unwrap();
}

pub fn include_licenses(root_path: &Path, gpl: bool) {
    let sh = Shell::new().unwrap();

    // Add licenses
    include_base_licenses(root_path);

    let licenses_dir = root_path.join("licenses");
    sh.copy_file(
        afs::workspace_dir().join("LICENSE"),
        licenses_dir.join("ALVR.txt"),
    )
    .unwrap();
    sh.copy_file(
        afs::crate_dir("server_openvr").join("LICENSE-Valve"),
        licenses_dir.join("Valve.txt"),
    )
    .unwrap();
    if gpl {
        sh.copy_file(
            afs::deps_dir().join("windows/ffmpeg/LICENSE.txt"),
            licenses_dir.join("FFmpeg.txt"),
        )
        .ok();
    }
    include_slice_stream_gpl_licenses(&licenses_dir);
    if cfg!(windows) {
        sh.copy_file(
            afs::deps_dir().join("windows/libvpl/alvr_build/share/vpl/licensing/license.txt"),
            licenses_dir.join("libvpl.txt"),
        )
        .unwrap();
    }
}

fn require_clean_gpl_sources() {
    let sh = Shell::new().unwrap();
    let _dir = sh.push_dir(afs::workspace_dir());
    let status = cmd!(
        sh,
        "git status --porcelain --untracked-files=all --ignore-submodules=none"
    )
    .read()
    .unwrap();
    assert!(
        status.is_empty(),
        "GPL packaging requires a clean checkout with the pinned submodules"
    );
    let submodules = cmd!(sh, "git submodule status --recursive").read().unwrap();
    assert!(
        submodules
            .lines()
            .all(|line| !line.trim_start().starts_with(['-', '+', 'U'])),
        "Initialize the pinned submodules before packaging"
    );
}

fn include_corresponding_source(root_path: &Path, rebuild: &str, include_linux_codecs: bool) {
    let sh = Shell::new().unwrap();
    let workspace = afs::workspace_dir();
    let source_dir = root_path.join("source");
    sh.create_dir(&source_dir).unwrap();
    let mut manifest = String::new();
    for (dir, name) in [
        ("", "alvr"),
        ("alvr-modules", "alvr-modules"),
        ("openvr", "openvr"),
    ] {
        let repo = workspace.join(dir);
        let archive = source_dir.join(format!("{name}-source.tar.gz"));
        let revision = cmd!(sh, "git -C {repo} rev-parse HEAD").read().unwrap();
        cmd!(
            sh,
            "git -C {repo} archive --format=tar.gz --output={archive} {revision}"
        )
        .run()
        .unwrap();
        manifest.push_str(&format!("{name}: {revision}\n"));
    }

    if include_linux_codecs {
        let deps = afs::deps_dir().join("linux");
        let archive = source_dir.join("linux-codec-source.tar.gz");
        let mut dirs = vec!["ffmpeg", "x264"];
        if deps.join("nv-codec-headers").is_dir() {
            dirs.push("nv-codec-headers");
        }
        cmd!(sh, "tar -czf {archive} -C {deps} --exclude=alvr_build --exclude=*.o --exclude=*.a {dirs...}").run().unwrap();
    }

    fs::write(source_dir.join("REPRODUCING.txt"), format!(
        "Source revisions:\n{manifest}\nCheck out the revisions with their submodules or extract the archives into the workspace root, alvr-modules/, and openvr/.\nUse the root and submodule Cargo.lock files. Dependency preparation lives in alvr/xtask/src/dependencies.rs.\n\nBuild recipe:\n{rebuild}\n"
    )).unwrap();
}

/// Restores a tracked file to its original contents when dropped, so packaging never leaves
/// the working tree modified (e.g. client_openxr/Cargo.toml manifest swaps).
struct TrackedFileRestore {
    path: std::path::PathBuf,
    original: String,
}

impl Drop for TrackedFileRestore {
    fn drop(&mut self) {
        fs::write(&self.path, &self.original).ok();
    }
}

/// Rewrite the cargo-apk `package = "..."` line. Fail-closed: panics when the marker line or
/// its value delimiter is missing, instead of silently building with the wrong package name.
fn set_android_package_name(manifest: &str, target: &str) -> String {
    const MARKER: &str = "package = \"";
    let start = manifest
        .find(MARKER)
        .expect("client_openxr manifest: missing `package = \"...\"` line");
    let value_start = start + MARKER.len();
    let value_end = value_start
        + manifest[value_start..]
            .find('"')
            .expect("client_openxr manifest: unterminated `package = \"...\"` line");
    format!(
        "{}{}{}",
        &manifest[..value_start],
        target,
        &manifest[value_end..]
    )
}

/// Replace the first occurrence of `from` in the manifest. Fail-closed: panics when the
/// expected text is absent (e.g. a renamed manifest entry).
fn replace_first_manifest_line(manifest: &str, from: &str, to: &str) -> String {
    assert!(
        manifest.contains(from),
        "client_openxr manifest: expected pattern not found: {from}"
    );
    manifest.replacen(from, to, 1)
}

pub fn package_streamer(
    platform: Option<BuildPlatform>,
    skip_admin_priv: bool,
    enable_nvenc: bool,
    gpl: bool,
    root: Option<String>,
) {
    let sh = Shell::new().unwrap();
    require_clean_gpl_sources();
    assert!(
        !(cfg!(windows) && gpl),
        "GPL FFmpeg distribution on Windows cannot bundle a prebuilt FFmpeg without its exact source; package without --gpl"
    );

    dependencies::prepare_server_deps(platform, skip_admin_priv, enable_nvenc);
    let rebuild_root = root.clone();

    build::build_streamer(Profile::Distribution, gpl, root, true, false, false);

    include_licenses(&afs::streamer_build_dir(), gpl);

    let mut opts = String::new();
    for (enabled, flag) in [(gpl, " --gpl"), (!enable_nvenc, " --no-nvidia")] {
        if enabled {
            opts.push_str(flag);
        }
    }
    if let Some(root) = &rebuild_root {
        opts.push_str(&format!(" --root {root:?}"));
    }
    include_corresponding_source(
        &afs::streamer_build_dir(),
        &format!("cargo xtask package-streamer --ci{opts}"),
        cfg!(target_os = "linux"),
    );

    if cfg!(windows) {
        command::zip(&sh, &afs::streamer_build_dir()).unwrap();
    } else {
        command::targz(&sh, &afs::streamer_build_dir()).unwrap();
    }
}

pub fn package_launcher() {
    let sh = Shell::new().unwrap();

    sh.remove_path(afs::launcher_build_dir()).ok();

    build::build_launcher(Profile::Distribution, true);

    include_base_licenses(&afs::launcher_build_dir());

    if cfg!(windows) {
        command::zip(&sh, &afs::launcher_build_dir()).unwrap();

        // todo: installer
    } else {
        command::targz(&sh, &afs::launcher_build_dir()).unwrap();
    }
}

pub fn package_client_openxr(flavor: ReleaseFlavor, skip_admin_priv: bool) {
    require_clean_gpl_sources();
    fs::remove_dir_all(afs::deps_dir().join("android_openxr")).ok();

    let openxr_selection = match flavor {
        ReleaseFlavor::GitHub => OpenXRLoadersSelection::All,
        ReleaseFlavor::MetaStore => OpenXRLoadersSelection::OnlyGeneric,
        ReleaseFlavor::PicoStore => OpenXRLoadersSelection::OnlyPico,
    };

    dependencies::build_android_deps(skip_admin_priv, false, openxr_selection);

    // The cargo-apk metadata in the tracked manifest defaults to the GitHub dev package
    // name. Temporarily swap it for the target flavor's name (must match the
    // alvr_system_info::PACKAGE_NAME_* constants used by the ADB client lookup), then
    // restore the tracked file exactly as found, even if the build panics.
    let manifest_path = afs::crate_dir("client_openxr").join("Cargo.toml");
    let _manifest_guard = TrackedFileRestore {
        original: fs::read_to_string(&manifest_path).unwrap(),
        path: manifest_path.clone(),
    };

    let target_package = match flavor {
        ReleaseFlavor::GitHub => {
            if version::workspace_is_stable() {
                PACKAGE_NAME_GITHUB_STABLE
            } else {
                PACKAGE_NAME_GITHUB_DEV
            }
        }
        ReleaseFlavor::MetaStore | ReleaseFlavor::PicoStore => PACKAGE_NAME_STORE,
    };
    let manifest_string = fs::read_to_string(&manifest_path).unwrap();
    let manifest_string = set_android_package_name(&manifest_string, target_package);

    let manifest_string = if matches!(flavor, ReleaseFlavor::MetaStore) {
        replace_first_manifest_line(
            &manifest_string,
            r#"value = "all""#,
            r#"value = "quest2|questpro|quest3""#,
        )
    } else {
        manifest_string
    };
    fs::write(&manifest_path, manifest_string).unwrap();

    build::build_android_client(Profile::Distribution);

    let output = afs::build_dir().join("alvr_client_android");
    let channel = match flavor {
        ReleaseFlavor::GitHub => "",
        ReleaseFlavor::MetaStore => " --meta-store",
        ReleaseFlavor::PicoStore => " --pico-store",
    };
    include_slice_stream_gpl_licenses(&output.join("licenses"));
    include_corresponding_source(
        &output,
        &format!("cargo xtask package-client --ci{channel}"),
        false,
    );
}

pub fn package_client_lib(link_stdcpp: bool, all_targets: bool) {
    let sh = Shell::new().unwrap();
    require_clean_gpl_sources();

    build::build_android_client_core_lib(Profile::Distribution, link_stdcpp, all_targets);

    let output = afs::build_dir().join("alvr_client_core");
    include_slice_stream_gpl_licenses(&output.join("licenses"));
    let stdcpp = if link_stdcpp { "" } else { " --no-stdcpp" };
    let targets = if all_targets { " --all-targets" } else { "" };
    include_corresponding_source(
        &output,
        &format!("cargo xtask package-client-lib{stdcpp}{targets}"),
        false,
    );
    command::zip(&sh, &afs::build_dir().join("alvr_client_core")).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_MANIFEST: &str = r#"[package.metadata.android]
package = "alvr.client.novadev"
install_location = "auto"
"#;

    #[test]
    fn sets_android_package_name() {
        let out = set_android_package_name(SAMPLE_MANIFEST, PACKAGE_NAME_STORE);
        assert!(out.contains(r#"package = "alvr.client""#));
        assert!(!out.contains("novadev"));

        let out = set_android_package_name(&out, PACKAGE_NAME_GITHUB_STABLE);
        assert!(out.contains(r#"package = "alvr.client.stable""#));
    }

    #[test]
    fn missing_package_line_fails_closed() {
        let result = std::panic::catch_unwind(|| {
            set_android_package_name("[package]\nname = \"foo\"\n", "alvr.client")
        });
        assert!(result.is_err());
    }

    #[test]
    fn replace_first_line_requires_match() {
        let out = replace_first_manifest_line(SAMPLE_MANIFEST, r#"package = "#, r#"package = "x""#);
        assert!(out.contains(r#"package = "x""#));

        let result = std::panic::catch_unwind(|| {
            replace_first_manifest_line(SAMPLE_MANIFEST, r#"value = "missing""#, "x")
        });
        assert!(result.is_err());
    }
}
