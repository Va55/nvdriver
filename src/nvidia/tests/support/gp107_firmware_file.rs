extern crate std;

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
    vec::Vec,
};

pub fn read(relative: &Path) -> Vec<u8> {
    let root = env::var_os("NV_RS_FIRMWARE_ROOT")
        .map_or_else(|| PathBuf::from("/lib/firmware"), PathBuf::from);
    let release = Command::new("uname")
        .arg("-r")
        .output()
        .expect("read running kernel release");
    assert!(release.status.success(), "uname -r failed");
    let release = std::str::from_utf8(&release.stdout)
        .expect("kernel release is not UTF-8")
        .trim();
    read_from(&root, release, relative, decode)
}

fn read_from(
    root: &Path,
    release: &str,
    relative: &Path,
    decode: fn(&str, &Path) -> Option<Vec<u8>>,
) -> Vec<u8> {
    let directories = [
        root.join("updates").join(release),
        root.join("updates"),
        root.join(release),
        root.to_path_buf(),
    ];
    // Linux searches all firmware directories for the raw name before
    // retrying the search with compressed-name suffixes.
    for (suffix, decoder) in [
        (None, None),
        (
            Some(".zst"),
            Some(("zstd", &[0x28u8, 0xb5, 0x2f, 0xfd][..])),
        ),
        (
            Some(".xz"),
            Some(("xz", &[0xfdu8, 0x37, 0x7a, 0x58, 0x5a, 0x00][..])),
        ),
    ] {
        for directory in &directories {
            let mut path = directory.join(relative);
            if let Some(suffix) = suffix {
                let mut os = path.into_os_string();
                os.push(suffix);
                path = PathBuf::from(os);
            }
            if let Some(bytes) = try_read(&path, decoder, decode) {
                return bytes;
            }
        }
    }
    panic!(
        "missing firmware {} under {} (including kernel-release and updates directories) (.zst and .xz also accepted)",
        relative.display(),
        root.display()
    );
}

fn try_read(
    path: &Path,
    decoder: Option<(&str, &[u8])>,
    decode: fn(&str, &Path) -> Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    if !path.is_file() {
        return None;
    }
    let Some((command, magic)) = decoder else {
        return Some(
            std::fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display())),
        );
    };
    let raw = std::fs::read(path).ok()?;
    if !raw.starts_with(magic) {
        return None;
    }
    decode(command, path)
}

fn decode(command: &str, path: &Path) -> Option<Vec<u8>> {
    let resolved = path.canonicalize().ok()?;
    let output = Command::new(command)
        .args(["-dc", "--"])
        .arg(resolved)
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_firmware_precedes_compressed_overrides() {
        let root = env::temp_dir().join(std::format!(
            "gp107-firmware-search-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
        ));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let relative = Path::new("gr/fecs_bl.bin");
        let override_dir = root.join("updates/test-release/gr");
        std::fs::create_dir_all(&override_dir).unwrap();
        std::fs::create_dir_all(root.join("gr")).unwrap();
        // Valid RFC 8878 single-block raw zstd frame encoding b"zstd-override" (13 bytes).
        const VALID_ZSTD_OVERRIDE: &[u8] = &[
            0x28, 0xb5, 0x2f, 0xfd, 0x20, 0x0d, 0x69, 0x00, 0x00, b'z', b's', b't', b'd', b'-',
            b'o', b'v', b'e', b'r', b'r', b'i', b'd', b'e',
        ];
        let decode_override = |command: &str, path: &Path| {
            assert_eq!(command, "zstd");
            assert_eq!(std::fs::read(path).unwrap(), VALID_ZSTD_OVERRIDE);
            Some(b"zstd-override".to_vec())
        };
        let lookup = |name: &Path| read_from(&root, "test-release", name, decode_override);
        std::fs::write(override_dir.join("fecs_bl.bin.zst"), VALID_ZSTD_OVERRIDE).unwrap();
        assert_eq!(lookup(relative), b"zstd-override");
        std::fs::write(root.join(relative), b"raw").unwrap();
        assert_eq!(lookup(relative), b"raw");
        std::fs::write(override_dir.join("fecs_bl.bin"), b"override").unwrap();
        assert_eq!(lookup(relative), b"override");

        // Non-compressed bytes at a .zst path must be skipped cleanly rather than invoking
        // zstd and panicking; append-suffix lookup also works for non-.bin relative paths.
        std::fs::remove_file(override_dir.join("fecs_bl.bin")).unwrap();
        std::fs::remove_file(root.join(relative)).unwrap();
        std::fs::write(override_dir.join("fecs_bl.bin.zst"), b"not selected").unwrap();
        assert_eq!(
            try_read(
                &override_dir.join("fecs_bl.bin.zst"),
                Some(("zstd", &[0x28, 0xb5, 0x2f, 0xfd])),
                decode_override,
            ),
            None
        );
        let alt = Path::new("gr/ucode.fw");
        std::fs::write(root.join(alt), b"alt-raw").unwrap();
        std::fs::write(override_dir.join("ucode.fw.zst"), b"not-zstd").unwrap();
        assert_eq!(lookup(alt), b"alt-raw");
        // Compressed-only non-.bin lookup must append .zst (ucode.fw.zst), not replace .fw.
        std::fs::remove_file(root.join(alt)).unwrap();
        std::fs::write(override_dir.join("ucode.fw.zst"), VALID_ZSTD_OVERRIDE).unwrap();
        assert_eq!(lookup(alt), b"zstd-override");
    }
}
