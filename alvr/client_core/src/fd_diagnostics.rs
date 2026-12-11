#[cfg(target_os = "android")]
use std::{collections::BTreeMap, fs};

/// Log a best-effort snapshot; descriptors can close while the directory is read.
#[cfg(target_os = "android")]
pub fn log_stream_fds(phase: &str) {
    let Ok(entries) = fs::read_dir("/proc/self/fd") else {
        alvr_common::warn!("[stream-fd] phase={phase} /proc/self/fd unavailable");
        return;
    };
    let this_scan = format!("/proc/{}/fd", std::process::id());
    let mut classes = BTreeMap::new();
    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let target = target.to_string_lossy();
        if target == this_scan {
            continue;
        }
        let class = classify(&target);
        if let Some(count) = classes.get_mut(class) {
            *count += 1;
        } else {
            classes.insert(class.to_owned(), 1);
        }
    }
    let total: usize = classes.values().sum();
    alvr_common::info!(target: "alvr::stream_diagnostics", "[stream-fd] phase={phase} self_fd_total={total} classes={classes:?}");
}

fn classify(target: &str) -> &str {
    let target = target.strip_suffix(" (deleted)").unwrap_or(target);
    match target {
        s if s.starts_with("socket:[") => "socket",
        s if s.starts_with("pipe:[") => "pipe",
        s if s.starts_with("/dmabuf") || matches!(s, "anon_inode:dmabuf" | "anon_inode:[dmabuf]") => "dmabuf",
        s if s.starts_with("/dev/ashmem") => "ashmem",
        s if s.starts_with("/memfd:") || s.starts_with("memfd:") => "memfd",
        "anon_inode:[sync_file]" => "anon_inode:sync_file",
        s if s.starts_with("anon_inode:") || s.starts_with("/dev/") => s,
        _ => "file",
    }
}

#[cfg(test)]
mod tests {
    use super::classify;

    #[test]
    fn groups_transient_fd_targets_without_merging_kernel_classes() {
        for (target, class) in [
            ("socket:[1234]", "socket"),
            ("pipe:[5678]", "pipe"),
            ("anon_inode:[eventpoll]", "anon_inode:[eventpoll]"),
            ("anon_inode:[eventfd]", "anon_inode:[eventfd]"),
            ("anon_inode:[sync_file]", "anon_inode:sync_file"),
            ("/dmabuf:dmabuf9500", "dmabuf"),
            ("/dev/ashmem/codec (deleted)", "ashmem"),
            ("/dev/kgsl-3d0", "/dev/kgsl-3d0"),
        ] {
            assert_eq!(classify(target), class);
        }
    }
}
