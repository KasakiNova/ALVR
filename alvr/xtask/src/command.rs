use alvr_filesystem as afs;
use std::{
    fmt::Write as _,
    fs,
    io::{self, Read},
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

const SHA256_INIT: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: SHA256_INIT,
            buffer: [0; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, &chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        let delta = [a, b, c, d, e, f, g, h];
        for (s, v) in state.iter_mut().zip(delta) {
            *s = s.wrapping_add(v);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len += data.len() as u64;

        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];

            if self.buffer_len == 64 {
                Self::compress(&mut self.state, &self.buffer);
                self.buffer_len = 0;
            }
        }

        let (blocks, rem) = data.as_chunks::<64>();
        for block in blocks {
            Self::compress(&mut self.state, block);
        }

        if !rem.is_empty() {
            self.buffer[..rem.len()].copy_from_slice(rem);
            self.buffer_len = rem.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;

        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            Self::compress(&mut self.state, &self.buffer);
            self.buffer_len = 0;
        }

        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        Self::compress(&mut self.state, &self.buffer);

        let mut hex = String::with_capacity(64);
        for word in self.state {
            write!(&mut hex, "{word:08x}").unwrap();
        }
        hex
    }
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

pub fn verify_file_sha256(path: &Path, expected_sha256: &str) -> io::Result<()> {
    let actual = sha256_file(path)?;
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        let _ = fs::remove_file(path);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "SHA-256 mismatch for {}: expected {}, got {}",
                path.display(),
                expected_sha256.to_ascii_lowercase(),
                actual
            ),
        ));
    }
    Ok(())
}

pub fn download_and_extract_zip(url: &str, destination: &Path) -> Result<(), xshell::Error> {
    let sh = Shell::new().unwrap();
    let zip_file = download_cached(&sh, url, "zip")?;
    fs::create_dir_all(destination).unwrap();

    unzip(&sh, &zip_file, destination)
}

pub fn download_and_extract_zip_verified(
    url: &str,
    destination: &Path,
    expected_sha256: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let sh = Shell::new()?;
    let zip_file = download_cached(&sh, url, "zip")?;
    verify_file_sha256(&zip_file, expected_sha256)?;
    fs::create_dir_all(destination)?;

    unzip(&sh, &zip_file, destination)?;
    Ok(())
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

    #[test]
    fn sha256_matches_fips_180_4_vectors() {
        let hash_bytes = |data: &[u8]| {
            let mut h = Sha256::new();
            h.update(data);
            h.finalize_hex()
        };

        assert_eq!(
            hash_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hash_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hash_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let mut streaming = Sha256::new();
        let chunk = [b'a'; 1000];
        for _ in 0..1000 {
            streaming.update(&chunk);
        }
        assert_eq!(
            streaming.finalize_hex(),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn verify_file_sha256_accepts_match_and_removes_corrupt_file() {
        let dir = afs::deps_dir().join("xtask_sha256_test");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.bin");

        fs::write(&path, b"abc").unwrap();
        verify_file_sha256(
            &path,
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD",
        )
        .unwrap();
        assert!(path.is_file());

        let err = verify_file_sha256(
            &path,
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("expected 00000000"));
        assert!(msg.contains("got ba7816bf"));
        assert!(!path.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
