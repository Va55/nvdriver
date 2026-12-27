//! Live-hardware probe for the `nvidia_rs` RMAPI GPU session node.
//!
//! Run it on a machine where `nvidia_rs` is bound (see `docs/GPU_BRINGUP_GUIDE.md`):
//!
//! ```text
//! cargo run -p nv-rs-rmapi-probe
//! ```
//!
//! The probe performs the first client handshake documented in
//! `docs/RMAPI_CLIENT_ABI.md`:
//!
//! 1. resolves the GPU's RMAPI device node (`/dev/nvidia-rs-rmapi-gpu<minor>`);
//! 2. opens it `O_RDWR` — the open attaches the GPU and, with `runtime_engines=1`,
//!    starts the runtime worker that parks with the engines live;
//! 3. issues the device-node-only `NV_ESC_QUERY_DEVICE_INTR` escape
//!    (`_IOWR('F', 0xd5, 8)`, an 8-byte `{ intrStatus, status }` block) and prints
//!    what the driver answers;
//! 4. prints the driver's `/proc/driver/nvidia/gpus/<bdf>/information` page and
//!    opens the control and UVM nodes while the session fd is held.
//!
//! With no `/dev/nvidia-rs-rmapi-gpu*` node it prints a `SKIP:` line and exits 0,
//! so it can run on machines without the driver. Once a node is found, any failed
//! step prints the OS error and exits non-zero.
//!
//! Closing the session fd does not stop the runtime worker: the unbind is the stop
//! request (`docs/GPU_BRINGUP_GUIDE.md`, Stage 3b).

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

/// Escape number of `NV_ESC_QUERY_DEVICE_INTR` (`kernel-open/nvidia/rmapi_node.c`).
const NV_ESC_QUERY_DEVICE_INTR: u8 = 0xd5;
/// Its argument block: `{ u32 intrStatus; u32 status; }` (device node only).
const QUERY_DEVICE_INTR_BYTES: usize = 8;
/// `_IOC_WRITE | _IOC_READ` for asm-generic `_IOC` (x86_64 and AArch64).
const IOC_READ_WRITE: u64 = 3;
/// ioctl type of the escape protocol (`_IOC_TYPE(ioctl) != 'F'` -> `ENOTTY`).
const ESCAPE_IOC_TYPE: u8 = b'F';

const PROC_GPUS: &str = "/proc/driver/nvidia/gpus";
const DEV_DIR: &str = "/dev";

const EXIT_USAGE: u8 = 64;
const EXIT_NODE_FAILED: u8 = 1;
const EXIT_HANDSHAKE_FAILED: u8 = 2;

unsafe extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
}

/// `_IOWR('F', nr, size)` as defined by `kernel-open/nvidia/ioctl_policy.h`
/// (`nv_rs_plan` requires type `'F'`, direction READ|WRITE, the escape number as
/// `_IOC_NR` and the argument-block size as `_IOC_SIZE`).
const fn iowr_escape(nr: u8, size: usize) -> u64 {
    (IOC_READ_WRITE << 30) | ((size as u64) << 16) | ((ESCAPE_IOC_TYPE as u64) << 8) | (nr as u64)
}

/// Parses a nonempty ASCII decimal `u32` with no sign or trailing characters.
fn parse_decimal_u32(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// The `Device Minor: N` value of a GPU's `/proc/driver/nvidia/gpus/<bdf>/information` page.
fn parse_device_minor(info: &str) -> Option<u32> {
    info.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("Device Minor:")?;
        parse_decimal_u32(rest.trim())
    })
}

/// Every GPU proc page the driver published under `proc_gpus`, `(bdf, information path)`.
fn gpu_information_pages_in(proc_gpus: &Path) -> Vec<(String, PathBuf)> {
    let mut pages = Vec::new();
    let Ok(entries) = fs::read_dir(proc_gpus) else {
        return pages;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let info = dir.join("information");
        if !info.is_file() {
            continue;
        }
        let bdf = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        pages.push((bdf, info));
    }
    pages.sort();
    pages
}

/// Every GPU proc page the driver published, `(bdf, information path)`.
fn gpu_information_pages() -> Vec<(String, PathBuf)> {
    gpu_information_pages_in(Path::new(PROC_GPUS))
}

/// The device node for `minor` under `dev_dir`.
fn node_for_minor_in(dev_dir: &Path, minor: u32) -> PathBuf {
    dev_dir.join(format!("nvidia-rs-rmapi-gpu{minor}"))
}

/// The device node for `minor`.
fn node_for_minor(minor: u32) -> PathBuf {
    node_for_minor_in(Path::new(DEV_DIR), minor)
}

/// Parses the decimal minor from `nvidia-rs-rmapi-gpu<minor>`, rejecting stale leftovers
/// such as `nvidia-rs-rmapi-gpu0.bak` or out-of-range minors.
fn fallback_minor(name: &str) -> Option<u32> {
    parse_decimal_u32(name.strip_prefix("nvidia-rs-rmapi-gpu")?)
}

/// Accept only character devices; `fs::metadata` follows symlinks, so device
/// aliases stay eligible while regular-file leftovers do not.
fn is_char_device(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.file_type().is_char_device())
}

/// Every matching `nvidia-rs-rmapi-gpu<minor>` device node under `dev_dir`, sorted
/// numerically by minor (then path for ties).
fn fallback_nodes_in(dev_dir: &Path, accept: &impl Fn(&Path) -> bool) -> Vec<(u32, PathBuf)> {
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(dev_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(minor) = fallback_minor(name) else {
                continue;
            };
            let path = entry.path();
            if accept(&path) {
                found.push((minor, path));
            }
        }
    }
    found.sort_by(|(minor_a, path_a), (minor_b, path_b)| {
        minor_a.cmp(minor_b).then_with(|| path_a.cmp(path_b))
    });
    found
}

/// The RMAPI GPU node to probe under injected `/proc` and `/dev` roots.
fn resolve_node_in(
    explicit: Option<&str>,
    proc_gpus: &Path,
    dev_dir: &Path,
    accept: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(PathBuf::from(path));
    }
    for (_bdf, info) in gpu_information_pages_in(proc_gpus) {
        if let Ok(text) = fs::read_to_string(&info) {
            if let Some(minor) = parse_device_minor(&text) {
                let node = node_for_minor_in(dev_dir, minor);
                if accept(&node) {
                    return Some(node);
                }
            }
        }
    }
    fallback_nodes_in(dev_dir, &accept)
        .into_iter()
        .next()
        .map(|(_, path)| path)
}

/// The RMAPI GPU node to probe: `--node` if given; otherwise the node named by a GPU
/// proc page's `Device Minor`; otherwise any `/dev/nvidia-rs-rmapi-gpu*` node.
fn resolve_node(explicit: Option<&str>) -> Option<PathBuf> {
    resolve_node_in(
        explicit,
        Path::new(PROC_GPUS),
        Path::new(DEV_DIR),
        is_char_device,
    )
}

/// Formats discovered `/proc` GPUs and `/dev/nvidia-rs-rmapi-gpu*` nodes without opening
/// any device node.
fn format_discovered(proc_gpus: &Path, dev_dir: &Path, accept: impl Fn(&Path) -> bool) -> String {
    let mut out = String::new();
    let pages = gpu_information_pages_in(proc_gpus);
    if pages.is_empty() {
        let _ = writeln!(out, "proc GPUs ({}): none", proc_gpus.display());
    } else {
        let _ = writeln!(out, "proc GPUs ({}):", proc_gpus.display());
        for (bdf, info) in &pages {
            match fs::read_to_string(info) {
                Ok(text) => match parse_device_minor(&text) {
                    Some(minor) => {
                        let node = node_for_minor_in(dev_dir, minor);
                        let status = if accept(&node) { "present" } else { "missing" };
                        let _ = writeln!(
                            out,
                            "  {bdf}: minor={minor} node={} ({status})",
                            node.display()
                        );
                    }
                    None => {
                        let _ = writeln!(out, "  {bdf}: minor=unknown");
                    }
                },
                Err(error) => {
                    let _ = writeln!(out, "  {bdf}: unreadable ({error})");
                }
            }
        }
    }
    let nodes = fallback_nodes_in(dev_dir, &accept);
    if nodes.is_empty() {
        let _ = writeln!(out, "device nodes ({}): none", dev_dir.display());
    } else {
        let _ = writeln!(out, "device nodes ({}):", dev_dir.display());
        for (minor, path) in nodes {
            let _ = writeln!(out, "  minor={minor} {}", path.display());
        }
    }
    out
}

/// Opens `path` read-only just to prove the node answers the same client; prints one line.
fn try_open_read_only(path: &Path, out: &mut String) {
    match fs::File::open(path) {
        Ok(_) => {
            let _ = writeln!(out, "  {}: open ok", path.display());
        }
        Err(error) => {
            let _ = writeln!(out, "  {}: open failed: {error}", path.display());
        }
    }
}

fn usage(program: &str) -> String {
    format!(
        "usage: {program} [--list | --node /dev/nvidia-rs-rmapi-gpu<N>]\n\n\
         Probe the nvidia_rs RMAPI GPU session node on live hardware.\n\
         Use --list to inspect discovered proc GPUs and device nodes without opening any device.\n\
         Exits 0 on PASS, or on SKIP when no node is present.\n"
    )
}

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Help,
    List,
    Probe { node: Option<String> },
}

fn parse_args(program: &str, args: &[String]) -> Result<CliAction, String> {
    let mut node_arg: Option<String> = None;
    let mut list = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--help" | "-h" => return Ok(CliAction::Help),
            "--list" => {
                list = true;
            }
            "--node" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    return Err(format!("{program}: --node needs a path"));
                };
                if value.is_empty() || value.starts_with("--") || value == "-h" {
                    return Err(format!("{program}: --node needs a path"));
                }
                node_arg = Some(value.clone());
            }
            arg if arg.starts_with("--node=") => {
                let value = &arg["--node=".len()..];
                if value.is_empty() {
                    return Err(format!("{program}: --node needs a nonempty path"));
                }
                node_arg = Some(value.to_owned());
            }
            other => {
                return Err(format!(
                    "{program}: unknown argument {other}\n{}",
                    usage(program)
                ));
            }
        }
        index += 1;
    }
    if list && node_arg.is_some() {
        return Err(format!(
            "{program}: --list cannot be combined with --node\n{}",
            usage(program)
        ));
    }
    if list {
        Ok(CliAction::List)
    } else {
        Ok(CliAction::Probe { node: node_arg })
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let program = args
        .first()
        .map(String::as_str)
        .unwrap_or("nv-rs-rmapi-probe");
    let action = match parse_args(program, args.get(1..).unwrap_or(&[])) {
        Ok(action) => action,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let node_arg = match action {
        CliAction::Help => {
            print!("{}", usage(program));
            return ExitCode::SUCCESS;
        }
        CliAction::List => {
            print!(
                "{}",
                format_discovered(Path::new(PROC_GPUS), Path::new(DEV_DIR), is_char_device)
            );
            return ExitCode::SUCCESS;
        }
        CliAction::Probe { node } => node,
    };

    let Some(node) = resolve_node(node_arg.as_deref()) else {
        println!(
            "{program}: SKIP: no /dev/nvidia-rs-rmapi-gpu* node present (nvidia_rs not bound or no supported GPU); nothing to probe"
        );
        return ExitCode::SUCCESS;
    };

    if !node.exists() {
        eprintln!(
            "{program}: FAIL: RMAPI GPU node {} does not exist (the driver is not bound or the GPU is not listed)",
            node.display()
        );
        return ExitCode::from(EXIT_NODE_FAILED);
    }

    let mut out = String::new();
    let _ = writeln!(out, "{program}: RMAPI GPU node {}", node.display());

    // 1. Session open: attaches the GPU; with runtime_engines=1 it starts the runtime
    //    worker, which parks with the engines live.
    let started = Instant::now();
    let session = match fs::OpenOptions::new().read(true).write(true).open(&node) {
        Ok(file) => file,
        Err(error) => {
            eprintln!("{program}: FAIL: open {} O_RDWR: {error}", node.display());
            return ExitCode::from(EXIT_NODE_FAILED);
        }
    };
    let _ = writeln!(
        out,
        "  open O_RDWR: ok ({} ms); fd held for the rest of the probe",
        started.elapsed().as_millis()
    );

    // 2. The first escape of the device node: NV_ESC_QUERY_DEVICE_INTR.
    let mut intr = [0u32; 2];
    let request = iowr_escape(NV_ESC_QUERY_DEVICE_INTR, QUERY_DEVICE_INTR_BYTES);
    // SAFETY: `session` is an open file descriptor for the GPU session node, `request` encodes
    // an 8-byte `_IOWR` escape matching `intr`'s `[u32; 2]` layout, and `intr` is writable.
    let rc = unsafe { ioctl(session_fd(&session), request, intr.as_mut_ptr()) };
    if rc < 0 {
        let error = io::Error::last_os_error();
        eprintln!(
            "{program}: FAIL: NV_ESC_QUERY_DEVICE_INTR (escape 0x{NV_ESC_QUERY_DEVICE_INTR:02x}, {QUERY_DEVICE_INTR_BYTES} bytes) on {}: {error}",
            node.display()
        );
        eprint!("{out}");
        return ExitCode::from(EXIT_HANDSHAKE_FAILED);
    }
    let _ = writeln!(
        out,
        "  NV_ESC_QUERY_DEVICE_INTR (0x{NV_ESC_QUERY_DEVICE_INTR:02x}): ok intr_status=0x{:08x} status=0x{:08x}",
        intr[0], intr[1]
    );

    // 3. What the driver reports about the GPU: the proc information page.
    let pages = gpu_information_pages();
    if pages.is_empty() {
        let _ = writeln!(out, "  {PROC_GPUS}: no GPU information page");
    }
    for (bdf, info) in &pages {
        let _ = writeln!(out, "  {}:", info.display());
        match fs::read_to_string(info) {
            Ok(text) => {
                for line in text.lines() {
                    let _ = writeln!(out, "    {line}");
                }
                if let Some(minor) = parse_device_minor(&text) {
                    let expected = node_for_minor(minor);
                    if *info == pages[0].1 && expected != node {
                        let _ = writeln!(
                            out,
                            "  note: {bdf} names minor {minor} ({}), probe opened {}",
                            expected.display(),
                            node.display()
                        );
                    }
                }
            }
            Err(error) => {
                let _ = writeln!(out, "    unreadable: {error}");
            }
        }
    }

    // 4. The sibling nodes a client opens while the session fd is held.
    let ctl = Path::new(DEV_DIR).join("nvidia-rs-rmapi-ctl");
    try_open_read_only(&ctl, &mut out);
    let uvm = Path::new(DEV_DIR).join("nvidia-rs-uvm");
    try_open_read_only(&uvm, &mut out);

    print!("{out}");
    println!("{program}: PASS");
    ExitCode::SUCCESS
}

fn session_fd(file: &fs::File) -> i32 {
    use std::os::fd::AsRawFd;
    file.as_raw_fd()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "nv-rs-rmapi-probe-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn iowr_escape_encodes_the_generic_ioc_layout() {
        // _IOWR('F', 0xd5, 8): dir 3 (R|W), size 8, type 'F', nr 0xd5.
        assert_eq!(iowr_escape(0xd5, 8), 0xC008_46D5);
        // _IOWR('F', 0x2a, 0x30): NV_ESC_RM_CONTROL with a 48-byte block.
        assert_eq!(iowr_escape(0x2a, 0x30), 0xC030_462A);
    }

    #[test]
    fn parse_device_minor_reads_the_information_page_line() {
        assert_eq!(parse_device_minor("Device Minor: \t 0\n"), Some(0));
        assert_eq!(
            parse_device_minor("Model: \t\t Quadro RTX 6000\nDevice Minor: \t 12\nIRQ: 130\n"),
            Some(12)
        );
        assert_eq!(parse_device_minor("Model: \t\t Quadro RTX 6000\n"), None);
        assert_eq!(parse_device_minor("Device Minor: \t N/A\n"), None);
        assert_eq!(parse_device_minor("Device Minor: \t 1 (gpu 2)\n"), None);
        assert_eq!(parse_device_minor("Device Minor: \t 0x10\n"), None);
        assert_eq!(parse_device_minor("Device Minor: \t +1\n"), None);
    }

    #[test]
    fn node_for_minor_uses_the_session_node_name() {
        assert_eq!(
            node_for_minor(0),
            PathBuf::from("/dev/nvidia-rs-rmapi-gpu0")
        );
        assert_eq!(
            node_for_minor(3),
            PathBuf::from("/dev/nvidia-rs-rmapi-gpu3")
        );
    }

    #[test]
    fn fallback_minor_requires_a_decimal_u32_minor() {
        assert_eq!(fallback_minor("nvidia-rs-rmapi-gpu0"), Some(0));
        assert_eq!(fallback_minor("nvidia-rs-rmapi-gpu2"), Some(2));
        assert_eq!(fallback_minor("nvidia-rs-rmapi-gpu12"), Some(12));
        assert_eq!(fallback_minor("nvidia-rs-rmapi-gpu"), None);
        assert_eq!(fallback_minor("nvidia-rs-rmapi-gpu0.bak"), None);
        assert_eq!(fallback_minor("nvidia-rs-rmapi-gpu1~"), None);
        assert_eq!(fallback_minor("nvidia-rs-rmapi-gpux"), None);
        assert_eq!(fallback_minor("nvidia-rs-rmapi-gpu999999999999"), None);
    }

    #[test]
    fn parse_args_handles_help_list_node_and_errors() {
        assert_eq!(
            parse_args("probe", &argv(&[])),
            Ok(CliAction::Probe { node: None })
        );
        assert_eq!(parse_args("probe", &argv(&["-h"])), Ok(CliAction::Help));
        assert_eq!(parse_args("probe", &argv(&["--help"])), Ok(CliAction::Help));
        assert_eq!(parse_args("probe", &argv(&["--list"])), Ok(CliAction::List));
        assert_eq!(
            parse_args("probe", &argv(&["--node", "/dev/nvidia-rs-rmapi-gpu3"])),
            Ok(CliAction::Probe {
                node: Some("/dev/nvidia-rs-rmapi-gpu3".to_owned()),
            })
        );
        assert_eq!(
            parse_args("probe", &argv(&["--node=/dev/nvidia-rs-rmapi-gpu7"])),
            Ok(CliAction::Probe {
                node: Some("/dev/nvidia-rs-rmapi-gpu7".to_owned()),
            })
        );
        assert_eq!(
            parse_args("probe", &argv(&["--node=--literal"])),
            Ok(CliAction::Probe {
                node: Some("--literal".to_owned()),
            })
        );
        assert!(parse_args("probe", &argv(&["--node"])).is_err());
        assert!(parse_args("probe", &argv(&["--node", ""])).is_err());
        assert!(parse_args("probe", &argv(&["--node", "--list"])).is_err());
        assert!(parse_args("probe", &argv(&["--node", "--help"])).is_err());
        assert!(parse_args("probe", &argv(&["--node", "-h"])).is_err());
        assert!(parse_args("probe", &argv(&["--node="])).is_err());
        assert!(parse_args("probe", &argv(&["--list", "--node=/dev/x"])).is_err());
        assert!(parse_args("probe", &argv(&["--bogus"])).is_err());
    }

    #[test]
    fn resolve_node_prefers_proc_and_sorts_fallback_numerically() {
        let tmp = TempDir::new("resolve");
        let proc_dir = tmp.path.join("proc");
        let dev_dir = tmp.path.join("dev");
        fs::create_dir_all(&proc_dir).unwrap();
        fs::create_dir_all(&dev_dir).unwrap();

        // Empty directories yield None.
        assert_eq!(
            resolve_node_in(None, &proc_dir, &dev_dir, |p| p.is_file()),
            None
        );

        // Explicit --node bypasses discovery.
        assert_eq!(
            resolve_node_in(Some("/dev/custom"), &proc_dir, &dev_dir, |p| p.is_file()),
            Some(PathBuf::from("/dev/custom"))
        );

        // Fallback ignores stale suffixes and sorts numerically (gpu2 before gpu10).
        fs::write(dev_dir.join("nvidia-rs-rmapi-gpu10"), b"").unwrap();
        fs::write(dev_dir.join("nvidia-rs-rmapi-gpu2"), b"").unwrap();
        fs::write(dev_dir.join("nvidia-rs-rmapi-gpu0.bak"), b"").unwrap();
        assert_eq!(
            resolve_node_in(None, &proc_dir, &dev_dir, |p| p.is_file()),
            Some(dev_dir.join("nvidia-rs-rmapi-gpu2"))
        );
        // Rejecting predicate filters out regular files just as is_char_device does on /dev.
        assert_eq!(
            resolve_node_in(None, &proc_dir, &dev_dir, is_char_device),
            None
        );

        // /proc entry pointing to an existing accepted node takes priority over /dev fallback.
        let gpu_b = proc_dir.join("0000:b3:00.0");
        let gpu_a = proc_dir.join("0000:1a:00.0");
        fs::create_dir_all(&gpu_a).unwrap();
        fs::create_dir_all(&gpu_b).unwrap();
        // gpu_a points to a missing node (minor 9), so discovery skips to gpu_b (minor 10).
        fs::write(gpu_a.join("information"), "Device Minor: \t 9\n").unwrap();
        fs::write(gpu_b.join("information"), "Device Minor: \t 10\n").unwrap();
        // Non-GPU regular file in proc_dir is ignored.
        fs::write(proc_dir.join("stray"), b"").unwrap();
        assert_eq!(
            resolve_node_in(None, &proc_dir, &dev_dir, |p| p.is_file()),
            Some(dev_dir.join("nvidia-rs-rmapi-gpu10"))
        );
    }

    #[test]
    fn format_discovered_lists_proc_and_sorted_device_nodes() {
        let tmp = TempDir::new("list");
        let proc_dir = tmp.path.join("proc");
        let dev_dir = tmp.path.join("dev");
        fs::create_dir_all(&proc_dir).unwrap();
        fs::create_dir_all(&dev_dir).unwrap();

        let empty = format_discovered(&proc_dir, &dev_dir, |p| p.is_file());
        assert!(empty.contains("proc GPUs") && empty.contains(": none"));
        assert!(empty.contains("device nodes") && empty.contains(": none"));

        fs::create_dir_all(proc_dir.join("0000:1a:00.0")).unwrap();
        fs::write(
            proc_dir.join("0000:1a:00.0/information"),
            "Model: Tesla V100\nDevice Minor: 10\n",
        )
        .unwrap();
        fs::create_dir_all(proc_dir.join("0000:b3:00.0")).unwrap();
        fs::write(
            proc_dir.join("0000:b3:00.0/information"),
            "Model: Unknown\n",
        )
        .unwrap();
        fs::write(dev_dir.join("nvidia-rs-rmapi-gpu10"), b"").unwrap();
        fs::write(dev_dir.join("nvidia-rs-rmapi-gpu2"), b"").unwrap();

        let listed = format_discovered(&proc_dir, &dev_dir, |p| p.is_file());
        assert!(listed.contains("0000:1a:00.0: minor=10"));
        assert!(listed.contains("(present)"));
        assert!(listed.contains("0000:b3:00.0: minor=unknown"));
        let dev_section = &listed[listed.find("device nodes (").expect("device nodes header")..];
        let pos2 = dev_section.find("minor=2 ").expect("minor 2 listed");
        let pos10 = dev_section.find("minor=10 ").expect("minor 10 listed");
        assert!(pos2 < pos10, "device nodes must be sorted numerically");
    }
}
