//! Kernel ring-buffer (`/dev/kmsg`) parser and non-blocking tailer for `nvidia_rs` fault events.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;

use crate::gpu::normalize_bdf;

const O_NONBLOCK: i32 = 0x800;

/// Hardware stability fault parsed from `/dev/kmsg`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FaultKind {
    /// SM graphics/register-file exception (`Xid 13`, or `Xid 48` with PGRAPH `ExDetail`).
    SmFault { xid: u32 },
    /// DRAM / HBM ECC or page-retirement Xid (`48` without SM detail, `63`, `64`, `94`, `95`).
    HbmEccXid { xid: u32 },
    /// In-driver GV100 HBM2 adaptive ECC backoff (`NDIV from -> to`).
    HbmAdaptiveBackoff { from_ndiv: u16, to_ndiv: u16 },
    /// HBM PLL failed to lock or read back at `ndiv`.
    HbmLockFailed { ndiv: u16 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FaultEvent {
    /// PCI BDF when present in the log line (e.g. `NVRM: Xid (PCI:...)`). Stock/GSP-RM Xid
    /// addresses may omit the function (`dddd:bb:dd`); that functionless identity is preserved.
    pub bdf: Option<String>,
    /// Driver `nv_rs_pci_gpu_id` (`(domain << 16) | (bus << 8) | dev`) when logged as `GPU:0x...`.
    pub gpu_id: Option<u32>,
    /// Resolved stable/discovered GPU identity bound when the event is first matched against a
    /// discovery snapshot, preventing later attribution to a replacement GPU in the same slot.
    pub bound_gpu_id: Option<String>,
    /// `/dev/kmsg` monotonic timestamp in microseconds when parsed from a `/dev/kmsg` record
    /// (`<prio>,<seq>,<ts_us>,<flags>;<msg>`), used to reject pre-reset unread records.
    pub kmsg_ts_us: Option<u64>,
    pub kind: FaultKind,
}

fn starts_with_exdetail_hex(s: &str) -> bool {
    let Some(rest) = s
        .strip_prefix("ExDetail 0x")
        .or_else(|| s.strip_prefix("ExDetail 0X"))
    else {
        return false;
    };
    rest.bytes().next().is_some_and(|b| b.is_ascii_hexdigit())
}

fn starts_with_pgraph_detail(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("PGRAPH ") else {
        return false;
    };
    rest.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
}

/// Returns `true` when an Xid 48 suffix carries a genuine SM/PGRAPH fault detail
/// (`rmapi_node.c`'s `Channel <hex>, ..., ExDetail 0x<hex>` or `PGRAPH <reason>`)
/// rather than a framebuffer/HBM DBE line whose raw process `name=` happens to
/// contain commas or substrings like `PGRAPH` / `ExDetail`.
fn is_sm_xid48_detail(after: &str) -> bool {
    let rest = after
        .trim_start()
        .trim_start_matches(|c: char| c.is_ascii_digit())
        .trim_start()
        .strip_prefix(',')
        .unwrap_or("")
        .trim_start();

    let after_pid = if let Some(p) = rest.strip_prefix("pid=") {
        match p.split_once(',') {
            Some((digits, tail))
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
            {
                tail.trim_start()
            }
            _ => return false,
        }
    } else {
        rest
    };

    // When `name=` is present, producers write the raw process name verbatim, so it may contain
    // commas (e.g. `name=a,PGRAPH, An uncorrectable DBE has been detected`). Genuine SM Xid 48
    // producers emit `ExDetail 0x<hex>...` or `PGRAPH <reason>...` as the trailing `, `-delimited
    // clause after `name=<comm>, `, with no subsequent comma.
    if let Some(after_name) = after_pid.strip_prefix("name=") {
        return after_name.rsplit_once(", ").is_some_and(|(_, tail)| {
            let tail = tail.trim_start();
            starts_with_exdetail_hex(tail) || starts_with_pgraph_detail(tail)
        });
    }

    after_pid.contains("ExDetail") || after_pid.contains("PGRAPH")
}

fn classify_xid(after: &str) -> Option<FaultKind> {
    let xid_str = after
        .trim()
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap_or("");
    let xid: u32 = xid_str.parse().ok()?;
    match xid {
        13 => Some(FaultKind::SmFault { xid }),
        48 => {
            // `rmapi_node.c` logs SM ECC Xid 48 with `ExDetail` or `PGRAPH`;
            // framebuffer DBE Xid 48 logs without those tokens.
            if is_sm_xid48_detail(after) {
                Some(FaultKind::SmFault { xid })
            } else {
                Some(FaultKind::HbmEccXid { xid })
            }
        }
        63 | 64 | 94 | 95 => Some(FaultKind::HbmEccXid { xid }),
        _ => None,
    }
}

/// Normalizes PCI BDFs in `NVRM: Xid (PCI:...)` records.
/// Accepts explicit `dddd:bb:dd.f` / `bb:dd.f` and stock/GSP-RM `dddd:bb:dd`
/// (matching `krcReportXid_IMPL` / `gsp_xid::format_line`). The latter omits the
/// function even when it is non-zero, so it is kept functionless for unique resolution.
fn normalize_xid_pci_bdf(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(bdf) = normalize_bdf(trimmed) {
        return Some(bdf);
    }
    if trimmed.contains('.') || trimmed.matches(':').count() != 2 {
        return None;
    }
    let normalized = normalize_bdf(&format!("{trimmed}.0"))?;
    normalized.strip_suffix(".0").map(str::to_string)
}

fn extract_optional_pci_bdf(msg: &str) -> Option<String> {
    if let Some(rest) = msg.split("PCI:").nth(1) {
        let token = rest
            .split(|c: char| !(c.is_ascii_hexdigit() || c == ':' || c == '.'))
            .next()
            .unwrap_or("");
        if let Some(bdf) = normalize_bdf(token) {
            return Some(bdf);
        }
    }
    for token in msg.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ':'));
        if trimmed.matches(':').count() == 2 && trimmed.contains('.') {
            if let Some(bdf) = normalize_bdf(trimmed) {
                return Some(bdf);
            }
        }
    }
    None
}

/// Parses a single `/dev/kmsg` record (or plain dmesg line) into a [`FaultEvent`] if relevant.
pub fn parse_kmsg_line(raw: &str) -> Option<FaultEvent> {
    // `/dev/kmsg` format: `<prio>,<seq>,<ts_us>,<flags>;<message>\n`
    let (kmsg_ts_us, msg) = match raw.split_once(';') {
        Some((hdr, body)) if hdr.contains(',') => {
            let ts_us = hdr
                .split(',')
                .nth(2)
                .and_then(|s| s.trim().parse::<u64>().ok());
            (ts_us, body.trim())
        }
        _ => (None, raw.trim()),
    };

    if let Some(rest) = msg.split("NVRM: Xid (PCI:").nth(1) {
        let (bdf_raw, after) = rest.split_once("):")?;
        let bdf = normalize_xid_pci_bdf(bdf_raw)?;
        let kind = classify_xid(after)?;
        return Some(FaultEvent {
            bdf: Some(bdf),
            gpu_id: None,
            bound_gpu_id: None,
            kmsg_ts_us,
            kind,
        });
    }

    if let Some(rest) = msg.split("NVRM: Xid (GPU:").nth(1) {
        let (id_raw, after) = rest.split_once("):")?;
        let hex = id_raw
            .trim()
            .strip_prefix("0x")
            .or_else(|| id_raw.trim().strip_prefix("0X"))
            .unwrap_or(id_raw.trim());
        let gpu_id = u32::from_str_radix(hex, 16).ok()?;
        let kind = classify_xid(after)?;
        return Some(FaultEvent {
            bdf: None,
            gpu_id: Some(gpu_id),
            bound_gpu_id: None,
            kmsg_ts_us,
            kind,
        });
    }

    if msg.contains("nvidia_rs:") && msg.contains("GV100 HBM2 adaptive backoff:") {
        // Format from `gpu_owner.c`: `... (NDIV 82 -> 78, locked in ...)`
        if let Some(ndiv_part) = msg.split("NDIV ").nth(1) {
            let mut nums = ndiv_part.split("->");
            let from_s = nums.next()?.trim();
            let to_s = nums
                .next()?
                .trim()
                .split(|c: char| !c.is_ascii_digit())
                .next()?;
            let from_ndiv: u16 = from_s.parse().ok()?;
            let to_ndiv: u16 = to_s.parse().ok()?;
            return Some(FaultEvent {
                bdf: extract_optional_pci_bdf(msg),
                gpu_id: None,
                bound_gpu_id: None,
                kmsg_ts_us,
                kind: FaultKind::HbmAdaptiveBackoff { from_ndiv, to_ndiv },
            });
        }
    }

    if msg.contains("nvidia_rs:")
        && msg.contains("GV100 HBM2 clock: v100_hbm_ndiv=")
        && (msg.contains("did not lock or read back")
            || msg.contains("failed and the rollback could not be verified"))
    {
        if let Some(after) = msg.split("v100_hbm_ndiv=").nth(1) {
            let num = after
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap_or("");
            if let Ok(ndiv) = num.parse::<u16>() {
                return Some(FaultEvent {
                    bdf: extract_optional_pci_bdf(msg),
                    gpu_id: None,
                    bound_gpu_id: None,
                    kmsg_ts_us,
                    kind: FaultKind::HbmLockFailed { ndiv },
                });
            }
        }
    }

    None
}

/// Non-blocking `/dev/kmsg` tailer positioned at `SEEK_END` when opened.
pub struct KmsgTail {
    file: File,
}

impl KmsgTail {
    pub fn open_at_end() -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open("/dev/kmsg")?;
        let _ = file.seek(SeekFrom::End(0));
        Ok(Self { file })
    }

    /// Drains all currently queued `/dev/kmsg` records without blocking.
    pub fn drain_events(&mut self) -> Vec<FaultEvent> {
        drain_events_from(&mut self.file)
    }
}

fn drain_events_from<R: Read>(reader: &mut R) -> Vec<FaultEvent> {
    let mut events = Vec::new();
    let mut buf = [0u8; 4096];
    for _ in 0..256 {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let line = String::from_utf8_lossy(&buf[..n]);
                if let Some(ev) = parse_kmsg_line(&line) {
                    events.push(ev);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted
                    || e.kind() == io::ErrorKind::BrokenPipe =>
            {
                // EINTR: retry interrupted read; EPIPE: ring buffer wrapped and the kernel
                // automatically advances the cursor on the next read.
                continue;
            }
            Err(_) => break,
        }
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct ScriptedReader {
        steps: VecDeque<io::Result<Vec<u8>>>,
    }

    impl Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.steps.pop_front() {
                None => Err(io::Error::from(io::ErrorKind::WouldBlock)),
                Some(Err(e)) => Err(e),
                Some(Ok(bytes)) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
            }
        }
    }

    #[test]
    fn parses_sm_ecc_xid48_and_xid13() {
        let line48 = "3,1204,144052000,-;NVRM: Xid (PCI:0000:81:00.0): 48, pid=123, name=llama-server, Channel 00000001, TSG 1, ExDetail 0x100020 warp_esr=0x0";
        assert_eq!(
            parse_kmsg_line(line48),
            Some(FaultEvent {
                bdf: Some("0000:81:00.0".into()),
                gpu_id: None,
                bound_gpu_id: None,
                kmsg_ts_us: Some(144_052_000),
                kind: FaultKind::SmFault { xid: 48 },
            })
        );

        let line13 = "3,1205,144052001,-;NVRM: Xid (PCI:0000:b3:00.0): 13, PGRAPH fatal exception without valid FECS_CURRENT_CTX (ex=0x1)";
        assert_eq!(
            parse_kmsg_line(line13),
            Some(FaultEvent {
                bdf: Some("0000:b3:00.0".into()),
                gpu_id: None,
                bound_gpu_id: None,
                kmsg_ts_us: Some(144_052_001),
                kind: FaultKind::SmFault { xid: 13 },
            })
        );
    }

    #[test]
    fn parses_stock_gsp_xid_without_function_suffix() {
        let line13 = "3,1206,144052002,-;NVRM: Xid (PCI:0000:01:00): 13, pid=3730, name=cuda-soak-fault, Graphics Exception";
        assert_eq!(
            parse_kmsg_line(line13),
            Some(FaultEvent {
                bdf: Some("0000:01:00".into()),
                gpu_id: None,
                bound_gpu_id: None,
                kmsg_ts_us: Some(144_052_002),
                kind: FaultKind::SmFault { xid: 13 },
            })
        );

        let line48_hbm =
            "3,1207,144052003,-;NVRM: Xid (PCI:0001:81:00): 48, An uncorrectable DBE has been detected";
        assert_eq!(
            parse_kmsg_line(line48_hbm),
            Some(FaultEvent {
                bdf: Some("0001:81:00".into()),
                gpu_id: None,
                bound_gpu_id: None,
                kmsg_ts_us: Some(144_052_003),
                kind: FaultKind::HbmEccXid { xid: 48 },
            })
        );

        // Explicit nonzero function suffixes stay explicit.
        let line13_func1 = "3,1207,144052003,-;NVRM: Xid (PCI:0000:81:00.1): 13, pid=3730, name=cuda-soak-fault, Graphics Exception";
        assert_eq!(
            parse_kmsg_line(line13_func1),
            Some(FaultEvent {
                bdf: Some("0000:81:00.1".into()),
                gpu_id: None,
                bound_gpu_id: None,
                kmsg_ts_us: Some(144_052_003),
                kind: FaultKind::SmFault { xid: 13 },
            })
        );

        // Out-of-range PCI device number (>31) and bad function (>7) are still rejected.
        assert_eq!(
            parse_kmsg_line("3,1208,144052004,-;NVRM: Xid (PCI:0000:01:20): 13, bad dev"),
            None
        );
        assert_eq!(
            parse_kmsg_line("3,1209,144052005,-;NVRM: Xid (PCI:0000:01:00.8): 13, bad func"),
            None
        );
    }

    #[test]
    fn parses_hbm_ecc_and_adaptive_backoff() {
        let line63 = "3,99,5000,-;NVRM: Xid (PCI:0000:01:00.0): 63, Row remapping event";
        assert_eq!(
            parse_kmsg_line(line63),
            Some(FaultEvent {
                bdf: Some("0000:01:00.0".into()),
                gpu_id: None,
                bound_gpu_id: None,
                kmsg_ts_us: Some(5000),
                kind: FaultKind::HbmEccXid { xid: 63 },
            })
        );

        let line48_gpu = "3,99,5000,-;NVRM: Xid (GPU:0x00008100): 48, An uncorrectable double bit error (DBE) has been detected on GPU in the framebuffer at partition/subpartition 6/1 (delta=1 total_dbe=1 total_sbe=0 hbm_ndiv=82)";
        assert_eq!(
            parse_kmsg_line(line48_gpu),
            Some(FaultEvent {
                bdf: None,
                gpu_id: Some(0x0000_8100),
                bound_gpu_id: None,
                kmsg_ts_us: Some(5000),
                kind: FaultKind::HbmEccXid { xid: 48 },
            })
        );

        let backoff = "4,100,5001,-;nvidia_rs: GV100 HBM2 adaptive backoff: 1107.0 MHz -> 1053.0 MHz (NDIV 82 -> 78, locked in 42 us, reason: ecc-sbe)";
        assert_eq!(
            parse_kmsg_line(backoff),
            Some(FaultEvent {
                bdf: None,
                gpu_id: None,
                bound_gpu_id: None,
                kmsg_ts_us: Some(5001),
                kind: FaultKind::HbmAdaptiveBackoff {
                    from_ndiv: 82,
                    to_ndiv: 78,
                },
            })
        );

        let backoff_with_bdf = "4,100,5001,-;nvidia_rs: 0000:81:00.0 GV100 HBM2 adaptive backoff: 1107.0 MHz -> 1053.0 MHz (NDIV 82 -> 78, locked in 42 us, reason: ecc-sbe)";
        assert_eq!(
            parse_kmsg_line(backoff_with_bdf),
            Some(FaultEvent {
                bdf: Some("0000:81:00.0".into()),
                gpu_id: None,
                bound_gpu_id: None,
                kmsg_ts_us: Some(5001),
                kind: FaultKind::HbmAdaptiveBackoff {
                    from_ndiv: 82,
                    to_ndiv: 78,
                },
            })
        );

        // HBM records keep explicit-BDF precedence even when a functionless `PCI:` token is present.
        let backoff_with_pci_and_explicit = "4,102,5003,-;nvidia_rs: 0000:81:00.1 PCI:0000:81:00 GV100 HBM2 adaptive backoff: 1107.0 MHz -> 1053.0 MHz (NDIV 82 -> 78, locked in 42 us, reason: ecc-sbe)";
        assert_eq!(
            parse_kmsg_line(backoff_with_pci_and_explicit),
            Some(FaultEvent {
                bdf: Some("0000:81:00.1".into()),
                gpu_id: None,
                bound_gpu_id: None,
                kmsg_ts_us: Some(5003),
                kind: FaultKind::HbmAdaptiveBackoff {
                    from_ndiv: 82,
                    to_ndiv: 78,
                },
            })
        );

        let lock_fail = "4,101,5002,-;nvidia_rs: GV100 HBM2 clock: v100_hbm_ndiv=82 did not lock or read back; rolled back to 877.5 MHz";
        assert_eq!(
            parse_kmsg_line(lock_fail),
            Some(FaultEvent {
                bdf: None,
                gpu_id: None,
                bound_gpu_id: None,
                kmsg_ts_us: Some(5002),
                kind: FaultKind::HbmLockFailed { ndiv: 82 },
            })
        );
    }

    #[test]
    fn drain_events_handles_eintr_epipe_escaped_and_non_utf8_records() {
        // `/dev/kmsg` escapes non-printable process-name bytes as ASCII `\xff`.
        let production_escaped =
            b"3,200,9001,-;NVRM: Xid (PCI:0000:81:00): 48, pid=42, name=bad\\xffname, ExDetail 0x1\n"
                .to_vec();
        // The lossy decoder also tolerates raw invalid UTF-8 from a generic reader that does
        // not pre-escape bytes.
        let raw_non_utf8 =
            b"3,201,9002,-;NVRM: Xid (PCI:0000:b3:00.0): 63, pid=43, name=bad\xffname\n".to_vec();

        let mut reader = ScriptedReader {
            steps: VecDeque::from([
                Err(io::Error::from(io::ErrorKind::Interrupted)),
                Err(io::Error::from(io::ErrorKind::BrokenPipe)),
                Ok(production_escaped),
                Ok(raw_non_utf8),
                Err(io::Error::from(io::ErrorKind::WouldBlock)),
            ]),
        };

        let events = drain_events_from(&mut reader);
        assert_eq!(
            events,
            vec![
                FaultEvent {
                    bdf: Some("0000:81:00".into()),
                    gpu_id: None,
                    bound_gpu_id: None,
                    kmsg_ts_us: Some(9001),
                    kind: FaultKind::SmFault { xid: 48 },
                },
                FaultEvent {
                    bdf: Some("0000:b3:00.0".into()),
                    gpu_id: None,
                    bound_gpu_id: None,
                    kmsg_ts_us: Some(9002),
                    kind: FaultKind::HbmEccXid { xid: 63 },
                },
            ]
        );
    }

    #[test]
    fn xid48_ignores_process_name_tokens_and_matches_fault_details() {
        for proc_name in [
            "PGRAPH",
            "ExDetail",
            "a,PGRAPH",
            "a, PGRAPH",
            "a,ExDetail",
            "a, ExDetail 0x1",
            "a, PGRAPH fatal",
        ] {
            let hbm_line = format!(
                "3,300,10000,-;NVRM: Xid (PCI:0000:81:00): 48, pid=42, name={proc_name}, An uncorrectable DBE has been detected"
            );
            assert_eq!(
                parse_kmsg_line(&hbm_line),
                Some(FaultEvent {
                    bdf: Some("0000:81:00".into()),
                    gpu_id: None,
                    bound_gpu_id: None,
                    kmsg_ts_us: Some(10000),
                    kind: FaultKind::HbmEccXid { xid: 48 },
                }),
                "process name {proc_name} must not spoof SmFault"
            );
        }

        for no_detail in [
            "3,301,10001,-;NVRM: Xid (PCI:0000:81:00): 48, pid=42, name=PGRAPH",
            "3,301,10001,-;NVRM: Xid (PCI:0000:81:00): 48, pid=42, name=a,PGRAPH",
            "3,301,10001,-;NVRM: Xid (PCI:0000:81:00): 48, pid=42, name=a, PGRAPH",
        ] {
            assert_eq!(
                parse_kmsg_line(no_detail).map(|e| e.kind),
                Some(FaultKind::HbmEccXid { xid: 48 }),
                "detail-less line {no_detail} must stay HbmEccXid"
            );
        }

        for sm_line in [
            "3,302,10002,-;NVRM: Xid (PCI:0000:81:00): 48, pid=42, name=worker, PGRAPH fatal exception",
            "3,302,10002,-;NVRM: Xid (PCI:0000:81:00): 48, pid=42, name=a,b, PGRAPH fatal exception",
            "3,303,10003,-;NVRM: Xid (PCI:0000:81:00): 48, pid=42, name=worker, Channel 00000001, ExDetail 0x100020",
            "3,303,10003,-;NVRM: Xid (PCI:0000:81:00): 48, pid=42, name=a,b, Channel 00000001, TSG 1, ExDetail 0x100020 warp_esr=0x0",
            "3,304,10004,-;NVRM: Xid (PCI:0000:81:00.0): 48, PGRAPH fatal exception",
            "3,305,10005,-;NVRM: Xid (PCI:0000:81:00.0): 48, Channel 00000001, TSG 1, ExDetail 0x100020 warp_esr=0x0",
        ] {
            assert_eq!(
                parse_kmsg_line(sm_line).map(|e| e.kind),
                Some(FaultKind::SmFault { xid: 48 }),
                "genuine SM line {sm_line} must classify as SmFault"
            );
        }
    }

    /// Every fault line the current kernel prints (rendered from the `pr_*` formats in
    /// `kernel-open/nvidia/gpu_owner.c` and `rmapi_node.c`), and the nearby lines that are not faults.
    #[test]
    fn current_kernel_printk_formats_classify_as_expected() {
        let hbm_lock = |ndiv| Some(FaultKind::HbmLockFailed { ndiv });
        let cases: [(&str, Option<FaultKind>); 14] = [
            // nv_rs_hbm_clock_backoff_log
            (
                "nvidia_rs: GV100 HBM2 adaptive backoff: 1107.0 MHz -> 1053.0 MHz (NDIV 82 -> 78, locked in 35 us, reason: FBPA DRAM ECC DBE, FBPA DRAM ECC SBE)",
                Some(FaultKind::HbmAdaptiveBackoff { from_ndiv: 82, to_ndiv: 78 }),
            ),
            // nv_rs_ecc_dbe_xid_log
            (
                "NVRM: Xid (GPU:0x00000400): 48, An uncorrectable double bit error (DBE) has been detected on GPU in the framebuffer at partition/subpartition 0/1,3/0 (delta=2 total_dbe=2 total_sbe=7 hbm_ndiv=82)",
                Some(FaultKind::HbmEccXid { xid: 48 }),
            ),
            // nv_rs_hbm_clock_outcome_log outcome 5, 6 and 8
            (
                "nvidia_rs: GV100 HBM2 clock: v100_hbm_ndiv=82 did not lock or read back; rolled back to 877.5 MHz, further changes ignored until the next bring-up",
                hbm_lock(82),
            ),
            (
                "nvidia_rs: GV100 HBM2 clock: v100_hbm_ndiv=78 failed and the rollback could not be verified; live HBM2 clock unknown, further changes ignored until the next bring-up",
                hbm_lock(78),
            ),
            (
                "nvidia_rs: GV100 HBM2 clock: v100_hbm_ndiv=74 did not lock or read back and was rolled back, but the survey after the rollback failed (FBPA 3 PLL not locked (config 0x00000000)); live HBM2 clock unknown, further changes ignored until the next bring-up",
                hbm_lock(74),
            ),
            // Outcomes that are refusals, not faults of the rung.
            ("nvidia_rs: GV100 HBM2 clock: v100_hbm_ndiv=82 not applied, PLL is not at a stock coefficient; left at 877.5 MHz", None),
            ("nvidia_rs: GV100 HBM2 clock: v100_hbm_ndiv=82 ignored, an earlier failure disabled HBM2 clock changes until the next bring-up", None),
            ("nvidia_rs: GV100 HBM2 clock: survey failed (FBPA 0 PLL config unreadable (0xbadf1000)); target coefficient not written, v100_hbm_ndiv=82 ignored until the next bring-up", None),
            ("nvidia_rs: GV100 HBM2 clock tuned: 877.5 MHz -> 1107.0 MHz (NDIV 65 -> 82, locked in 30 us)", None),
            ("nvidia_rs: GV100 HBM2 active-quiesce backoff deferred (gpu=0x00000400 active_ndiv=82 dbe=0 attempt=1 detail=0x00000000: RMAPI lock contended)", None),
            // rmapi_node.c PGRAPH RC lines (direct and deferred) and an MMU fault.
            (
                "NVRM: Xid (PCI:0000:04:00.0): 13, pid=4242, name=llama-server, Channel 00000010, TSG 3, ExDetail 0x0 warp_esr=0x10 (inst=0x12345000 notified=1 gr_st=0x1 ctx=0x2 eng=0x0)",
                Some(FaultKind::SmFault { xid: 13 }),
            ),
            (
                "NVRM: Xid (PCI:0000:04:00.0): 48, Channel 00000010, TSG 3, ExDetail 0x100020 warp_esr=0x0 (inst=0x12345000 notified=1 gr_st=0x1 ctx=0x2 eng=0x0)",
                Some(FaultKind::SmFault { xid: 48 }),
            ),
            (
                "NVRM: Xid (PCI:0000:04:00.0): 13, PGRAPH fatal exception without valid FECS_CURRENT_CTX (ex=0x1 detail=0x0 warp_esr=0x0)",
                Some(FaultKind::SmFault { xid: 13 }),
            ),
            (
                "NVRM: Xid (PCI:0000:04:00.0): 31, pid=4242, name=cuda-soak-fault, Channel 00000010, TSG 3, FaultVA 0xdeadbe0000 (inst=0x1 notified=1 gr_st=0x0 ctx=0x0 eng=0x0)",
                None,
            ),
        ];
        for (line, want) in cases.clone() {
            let rec = format!("4,500,7000,-;{line}");
            assert_eq!(parse_kmsg_line(&rec).map(|e| e.kind), want, "{line}");
        }
        // The Xid lines carry the card; the HBM2 clock lines do not (attribution is the caller's job).
        let xid = parse_kmsg_line("3,1,1,-;NVRM: Xid (PCI:0000:05:00.0): 13, pid=1, name=x, Channel 00000001, TSG 1, ExDetail 0x0 warp_esr=0x0 (inst=0x1 notified=0 gr_st=0x0 ctx=0x0 eng=0x0)").unwrap();
        assert_eq!(xid.bdf.as_deref(), Some("0000:05:00.0"));
        let dbe = parse_kmsg_line(&format!("3,1,1,-;{}", cases[1].0)).unwrap();
        assert_eq!(dbe.gpu_id, Some(0x0000_0400));
        let backoff = parse_kmsg_line(&format!("4,1,1,-;{}", cases[0].0)).unwrap();
        assert_eq!((backoff.bdf, backoff.gpu_id), (None, None));
    }
}
