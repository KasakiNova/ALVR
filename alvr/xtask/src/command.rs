use alvr_filesystem as afs;
use std::{
    fs,
    path::{Path, PathBuf},
};
use xshell::{Shell, cmd};

pub fn zip(sh: &Shell, source: &Path) -> Result<(), xshell::Error> {
    let _push_guard = sh.push_dir(source);
    cmd!(sh, "zip -r9X {source} .").run()
}

pub fn unzip(sh: &Shell, source: &Path, destination: &Path) -> Result<(), xshell::Error> {
    cmd!(sh, "unzip -o {source} -d {destination}").run()
}

pub fn untar(sh: &Shell, source: &Path, destination: &Path) -> Result<(), xshell::Error> {
    cmd!(sh, "tar -xvf {source} -C {destination}").run()
}

pub fn targz(sh: &Shell, source: &Path) -> Result<(), xshell::Error> {
    let parent_dir = source.parent().unwrap();
    let file_name = source.file_name().unwrap();

    cmd!(sh, "tar -czvf {source}.tar.gz -C {parent_dir} {file_name}").run()
}

pub fn download(sh: &Shell, url: &str, destination: &Path) -> Result<(), xshell::Error> {
    cmd!(sh, "curl -fL -o {destination} --url {url}").run()
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn cached_download_filename(url: &str, default_ext: &str) -> String {
    let url_no_query = url.split(['?', '#']).next().unwrap_or(url);
    let raw_name = url_no_query
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or("download");
    let sanitized: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let sanitized = sanitized.trim_matches('.');
    let hash = fnv1a_64(url.as_bytes());
    let suffix = format!("{:08x}", (hash ^ (hash >> 32)) as u32);

    if sanitized.is_empty() {
        format!("download-{suffix}.{default_ext}")
    } else if let Some((stem, ext)) = sanitized.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= 8
    {
        format!("{stem}-{suffix}.{ext}")
    } else {
        format!("{sanitized}-{suffix}.{default_ext}")
    }
}

pub fn download_cache_dir() -> PathBuf {
    afs::deps_dir().join("downloads")
}

pub fn download_cached(
    sh: &Shell,
    url: &str,
    default_ext: &str,
) -> Result<PathBuf, xshell::Error> {
    let cache_dir = download_cache_dir();
    fs::create_dir_all(&cache_dir).unwrap();

    let cache_path = cache_dir.join(cached_download_filename(url, default_ext));
    if fs::metadata(&cache_path).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
        println!("Using cached archive: {}", cache_path.display());
        return Ok(cache_path);
    }

    let part_path = cache_path.with_extension(format!(
        "{}.part",
        cache_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or(default_ext)
    ));
    let _ = fs::remove_file(&part_path);

    if let Err(err) = download(sh, url, &part_path) {
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }

    fs::rename(&part_path, &cache_path).unwrap();
    Ok(cache_path)
}

pub fn download_and_extract_zip(url: &str, destination: &Path) -> Result<(), xshell::Error> {
    let sh = Shell::new().unwrap();
    let zip_file = download_cached(&sh, url, "zip")?;
    fs::create_dir_all(destination).unwrap();

    unzip(&sh, &zip_file, destination)
}

pub fn download_and_extract_tar(url: &str, destination: &Path) -> Result<(), xshell::Error> {
    let sh = Shell::new().unwrap();
    let tar_file = download_cached(&sh, url, "tar")?;
    fs::create_dir_all(destination).unwrap();

    untar(&sh, &tar_file, destination)
}

pub fn date_utc_yyyymmdd(sh: &Shell) -> Result<String, xshell::Error> {
    if cfg!(windows) {
        cmd!(
            sh,
            "powershell (Get-Date).ToUniversalTime().ToString(\"yyyy.MM.dd\")"
        )
        .read()
    } else {
        cmd!(sh, "date -u +%Y.%m.%d").read()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_download_filename_is_deterministic_and_collision_free() {
        let vulkan = cached_download_filename(
            "https://github.com/KhronosGroup/Vulkan-Headers/archive/refs/tags/v1.4.338.zip",
            "zip",
        );
        let libvpl = cached_download_filename(
            "https://github.com/intel/libvpl/archive/refs/tags/v1.4.338.zip",
            "zip",
        );
        assert_ne!(vulkan, libvpl);
        assert!(vulkan.ends_with(".zip"));
        assert!(libvpl.ends_with(".zip"));

        let quest = cached_download_filename(
            "https://securecdn.oculus.com/binaries/download/?id=7577210995650755",
            "zip",
        );
        assert!(quest.starts_with("download-"));
        assert!(quest.ends_with(".zip"));
        assert!(!quest.contains('?'));
    }
}
