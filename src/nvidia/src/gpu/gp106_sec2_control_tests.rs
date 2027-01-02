extern crate std;
use super::*;
use std::{collections::BTreeMap, fs, string::String, vec::Vec};

#[derive(Clone, Copy)]
enum Mode {
    Bind {
        request: u32,
        finish: u32,
        timeout: u32,
    },
    Reset {
        delay: u32,
        timeout: bool,
    },
    Halt {
        delay: u32,
        statuses: [NvStatus; 2],
    },
}
struct Bus {
    mode: Mode,
    registers: BTreeMap<u32, u32>,
    events: Vec<(String, u32, u32)>,
    wait: u32,
    checks: u32,
    fail: Option<usize>,
    fail_status: NvStatus,
}
impl Bus {
    fn new(mode: Mode) -> Self {
        Self {
            mode,
            registers: BTreeMap::new(),
            events: Vec::new(),
            wait: 0,
            checks: 0,
            fail: None,
            fail_status: NvStatus(0x40),
        }
    }
    fn event(&mut self, kind: &str, address: u32, value: u32) -> Result<(), NvStatus> {
        self.events.push((kind.into(), address, value));
        if self.fail == Some(self.events.len()) {
            Err(self.fail_status)
        } else {
            Ok(())
        }
    }
}
impl RegisterIo for Bus {
    fn read32(&mut self, address: u32) -> Result<u32, NvStatus> {
        let value = match (self.mode, address) {
            (Mode::Bind { .. }, 0x87008) => 8,
            (
                Mode::Bind {
                    request, finish, ..
                },
                0x870dc,
            ) => {
                let ready = self.checks >= if self.wait == 1 { request } else { finish };
                if self.wait == 1 {
                    if ready {
                        0x5000
                    } else {
                        0
                    }
                } else if ready {
                    0
                } else {
                    0x1000
                }
            }
            (Mode::Reset { delay, .. }, 0x8710c) => {
                if self.checks < delay {
                    6
                } else {
                    0
                }
            }
            (Mode::Halt { delay, .. }, 0x87100) => {
                if self.checks >= delay {
                    0x10
                } else {
                    0
                }
            }
            _ => *self.registers.get(&address).unwrap_or(&0),
        };
        self.event("r", address, value)?;
        Ok(value)
    }
    fn write32(&mut self, address: u32, value: u32) -> Result<(), NvStatus> {
        self.event("w", address, value)?;
        self.registers.insert(address, value);
        Ok(())
    }
}
impl Io for Bus {
    type Timer = ();
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        self.event("t", 0, 0)?;
        self.wait += 1;
        self.checks = 0;
        Ok(())
    }
    fn timeout_check(&mut self, _: &mut (), line: u32) -> Result<NvStatus, NvStatus> {
        self.checks += 1;
        let status = match self.mode {
            Mode::Bind { timeout, .. } => {
                if timeout == self.wait {
                    TIMEOUT
                } else {
                    NvStatus::OK
                }
            }
            Mode::Reset { timeout, .. } => {
                if timeout {
                    TIMEOUT
                } else {
                    NvStatus::OK
                }
            }
            Mode::Halt { statuses, .. } => statuses[(self.checks - 1).min(1) as usize],
        };
        self.event("c", line, status.0)?;
        Ok(status)
    }
    fn delay_us(&mut self, us: u32) -> Result<(), NvStatus> {
        self.event("d", us, 0)
    }
}
impl Retire for Bus {
    fn unmap_image(&mut self) -> Result<(), NvStatus> {
        self.event("u", 0x1000, 0)
    }
    fn unpin_space(&mut self) -> Result<(), NvStatus> {
        self.event("unpin", 0, 0)
    }
    fn destroy_space(&mut self) -> Result<(), NvStatus> {
        self.event("destroy", 0, 0)
    }
    fn release_instance(&mut self) -> Result<(), NvStatus> {
        // These three CPU services are one completed instance-release provider.
        self.event("release", 0, 0)?;
        self.event("descriptor", 0, 0)?;
        self.event("free", 0, 0)
    }
}
fn expected(module: &str, name: &str, index: usize) -> Vec<(String, u32, u32)> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(std::format!(
        "../../target/gp106-sec2-{module}/{name}-{index}.txt"
    ));
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            (
                fields[0].into(),
                u32::from_str_radix(fields[1], 16).unwrap(),
                u32::from_str_radix(fields[2], 16).unwrap(),
            )
        })
        .collect()
}
fn mapping(instance: u64) -> Mapping {
    Mapping::new(
        [instance, 0x200000, 0x201000, 0x202000, 0x203000, 0x204000],
        0x100000,
        4096,
    )
    .unwrap()
}
fn bind_bus(request: u32, finish: u32, timeout: u32) -> Bus {
    let mut bus = Bus::new(Mode::Bind {
        request,
        finish,
        timeout,
    });
    bus.registers = [
        (0x87048, 0xa5a50100),
        (0x87604, 0xdead00ff),
        (0x87090, 0x1234),
        (0x870a4, 0xff00),
        (0x87058, 0x100),
        (0x87004, 0x200),
    ]
    .into();
    bus
}

#[test]
#[ignore = "run tools/gp106/check.sh control"]
fn original_gp106_context_binding_and_transport_failures() {
    let mut index = 0;
    for instance in [0, 0x3fded000, 0x17fdec000] {
        for (request, finish, timeout, skip) in [
            (0, 0, 0, false),
            (2, 3, 0, false),
            (0, 0, 1, false),
            (0, 0, 2, false),
            (0, 0, 0, true),
        ] {
            let mut bus = bind_bus(request, finish, timeout);
            let status = bind(&mut bus, &mapping(instance), skip).unwrap();
            assert_eq!(
                status.request,
                (!skip).then_some(if timeout == 1 { TIMEOUT } else { NvStatus::OK })
            );
            assert_eq!(
                status.finish,
                (!skip && timeout != 1).then_some(if timeout == 2 {
                    TIMEOUT
                } else {
                    NvStatus::OK
                })
            );
            let original = expected("bind", "bind", index);
            assert_eq!(bus.events, original);
            for fail in 1..=original.len() {
                let mut bus = bind_bus(request, finish, timeout);
                bus.fail = Some(fail);
                assert_eq!(
                    bind(&mut bus, &mapping(instance), skip),
                    Err(NvStatus(0x40))
                );
                assert_eq!(bus.events, original[..fail]);
            }
            index += 1;
        }
    }
}

#[test]
#[ignore = "run tools/gp106/check.sh control"]
fn original_gp106_reset_and_partial_fields() {
    let mut index = 0;
    for bit in [14, 22] {
        for (enable, initially, delay, timeout) in [
            (true, false, 0, false),
            (true, true, 2, false),
            (true, true, 3, true),
            (false, true, 0, false),
            (false, false, 0, false),
        ] {
            let create = || {
                let mut bus = Bus::new(Mode::Reset { delay, timeout });
                bus.registers = [
                    (0x200, 0x100 | if initially { 1 << bit } else { 0 }),
                    (0x873c0, 0x200),
                    (0x8712c, 0xca0e1136),
                    (0x87040, 0x71),
                    (0x87048, 0x103),
                ]
                .into();
                bus
            };
            let before = ResetFields {
                capable: !enable,
                flag_3ab: !enable,
                byte_5d4: if enable { 0x32 } else { 96 },
                byte_5d5: if enable { 0x54 } else { 3 },
                word_582: 0x101,
            };
            let mut fields = before;
            let inputs = ResetInputs {
                enable_mask: 1 << bit,
                boot0: 0x136000a1,
                interrupt_managed: true,
            };
            let mut bus = create();
            let status = reset(&mut bus, &mut fields, inputs, enable).unwrap();
            let original = expected("reset", "reset", index);
            assert_eq!(bus.events, original);
            assert_eq!(fields.word_582, if enable { 0x101 } else { 0 });
            assert_eq!(
                (
                    fields.capable,
                    fields.flag_3ab,
                    fields.byte_5d4,
                    fields.byte_5d5
                ),
                (true, true, 96, 3)
            );
            if enable && timeout {
                assert_eq!(status.engine_scrub, Some(TIMEOUT));
            }
            let mut expected_partial = before;
            for fail in 1..=original.len() {
                let mut bus = create();
                bus.fail = Some(fail);
                let mut partial = before;
                assert_eq!(
                    reset(&mut bus, &mut partial, inputs, enable),
                    Err(ResetError::Service(NvStatus(0x40)))
                );
                assert_eq!(bus.events, original[..fail]);
                assert_eq!(partial, expected_partial, "case {index}, failure {fail}");
                let (kind, register, _) = &original[fail - 1];
                if kind == "r" && *register == BASE + 0x12c {
                    if expected_partial.capable {
                        expected_partial.flag_3ab = true;
                        expected_partial.byte_5d4 = 96;
                    } else {
                        expected_partial.capable = true;
                        expected_partial.byte_5d5 = 3;
                    }
                }
            }
            index += 1;
        }
    }
}

fn running(value: bool) -> RunState {
    RunState {
        running: value,
        mapped: true,
        pinned: true,
        space: true,
        instance: true,
    }
}
#[test]
#[ignore = "run tools/gp106/check.sh control"]
fn original_gp106_halt_release_order_and_status_retention() {
    for (index, (active, delay, statuses, status)) in [
        (true, 0, [0, 0], 0),
        (true, 2, [0, 0], 0),
        (true, 3, [0x65, 0x65], 0x65),
        (true, 2, [7, 7], 7),
        (false, 0, [0, 0], 0),
        // _nv028782rm replaces the previous status on every poll.
        (true, 2, [7, 0], 0),
    ]
    .into_iter()
    .enumerate()
    {
        let mut bus = Bus::new(Mode::Halt {
            delay,
            statuses: statuses.map(NvStatus),
        });
        let mut state = running(active);
        assert_eq!(
            finish(&mut bus, &mut state),
            Ok(NvStatus(if active { status } else { 0 }))
        );
        let original = expected("halt", "halt", index);
        assert_eq!(bus.events, original);
        assert_eq!(state.instance, !active || status != 0);
        assert_eq!(state.running, active && status != 0);
        assert_eq!(state.mapped, state.instance);
        assert_eq!(state.pinned, state.instance);
        assert_eq!(state.space, state.instance);
        for fail in 1..=original.len() {
            let mut bus = Bus::new(Mode::Halt {
                delay,
                statuses: statuses.map(NvStatus),
            });
            bus.fail = Some(fail);
            let mut state = running(active);
            assert_eq!(finish(&mut bus, &mut state), Err(NvStatus(0x40)));
            assert_eq!(bus.events, original[..fail]);
            assert!(state.running);
        }
    }
}

#[test]
fn reset_rejects_an_absent_or_ambiguous_enable_mask_before_io() {
    let mut bus = Bus::new(Mode::Reset {
        delay: 0,
        timeout: false,
    });
    for mask in [0, 3] {
        assert_eq!(
            reset(
                &mut bus,
                &mut ResetFields::default(),
                ResetInputs {
                    enable_mask: mask,
                    boot0: 0,
                    interrupt_managed: false
                },
                true
            ),
            Err(ResetError::EnableMask)
        );
        assert!(bus.events.is_empty());
    }
    bus.fail = Some(1);
    bus.fail_status = NvStatus::INVALID_ARGUMENT;
    assert_eq!(
        reset(
            &mut bus,
            &mut ResetFields::default(),
            ResetInputs {
                enable_mask: 1 << 14,
                boot0: 0,
                interrupt_managed: false,
            },
            true
        ),
        Err(ResetError::Service(NvStatus::INVALID_ARGUMENT))
    );
    assert_eq!(bus.events.len(), 1);
}

struct FaultBus {
    fault_at: Option<u32>,
    bad: u32,
    enabled: bool,
    only_while_disabled: bool,
    fault_after_write_3c0: bool,
    saw_write_3c0: bool,
    events: Vec<(&'static str, u32, u32)>,
}

impl FaultBus {
    fn enabled(fault_at: u32, bad: u32) -> Self {
        Self {
            fault_at: Some(fault_at),
            bad,
            enabled: true,
            only_while_disabled: false,
            fault_after_write_3c0: false,
            saw_write_3c0: false,
            events: Vec::new(),
        }
    }

    fn disabled(fault_at: Option<u32>, bad: u32) -> Self {
        Self {
            fault_at,
            bad,
            enabled: false,
            only_while_disabled: true,
            fault_after_write_3c0: false,
            saw_write_3c0: false,
            events: Vec::new(),
        }
    }

    fn wrote(&self, address: u32) -> bool {
        self.events
            .iter()
            .any(|&(kind, addr, _)| kind == "w" && addr == address)
    }

    fn writes_at(&self, address: u32) -> Vec<u32> {
        self.events
            .iter()
            .filter(|&&(kind, addr, _)| kind == "w" && addr == address)
            .map(|&(_, _, value)| value)
            .collect()
    }
}

impl RegisterIo for FaultBus {
    fn read32(&mut self, address: u32) -> Result<u32, NvStatus> {
        let target_match = match self.fault_at {
            Some(addr) => address == addr,
            None => address >= BASE,
        };
        let fault_active = target_match
            && (!self.only_while_disabled || !self.enabled)
            && (!self.fault_after_write_3c0 || self.saw_write_3c0);
        let value = if fault_active {
            self.bad
        } else if address == 0x200 && self.enabled {
            1 << 14
        } else {
            0
        };
        self.events.push(("r", address, value));
        Ok(value)
    }

    fn write32(&mut self, address: u32, value: u32) -> Result<(), NvStatus> {
        self.events.push(("w", address, value));
        if address == 0x200 {
            self.enabled = value & (1 << 14) != 0;
        }
        if address == BASE + 0x3c0 {
            self.saw_write_3c0 = true;
        }
        Ok(())
    }
}

impl Io for FaultBus {
    type Timer = ();
    fn timeout_start(&mut self) -> Result<(), NvStatus> {
        Ok(())
    }
    fn timeout_check(&mut self, _: &mut (), _: u32) -> Result<NvStatus, NvStatus> {
        Ok(TIMEOUT)
    }
    fn delay_us(&mut self, _: u32) -> Result<(), NvStatus> {
        Ok(())
    }
}

#[test]
fn pri_fault_and_bus_loss_fail_closed_in_bind_reset_and_wait_halt() {
    let invalid = crate::rmapi::status::INVALID_STATE;
    let map = mapping(0x1_0000);
    for bad in [0xbadf_5040, 0xbad0_0050, u32::MAX] {
        // bind stops before writing BASE + 0x48 on PRI fault / bus loss.
        let mut bus = FaultBus::enabled(BASE + 0x48, bad);
        assert_eq!(bind(&mut bus, &map, true), Err(invalid));
        assert_eq!(bus.events, std::vec![("r", BASE + 0x48, bad)]);

        // bind_wait rejects faulting IRQSTAT / FBIF reads before timeout/ack.
        let mut bus = FaultBus::enabled(BASE + 8, bad);
        assert_eq!(bind(&mut bus, &map, false), Err(invalid));
        assert!(!bus.wrote(BASE + 4));

        // reset stops on HWCFG1 fault without setting capable/byte_5d5/byte_5d4.
        let mut bus = FaultBus::enabled(BASE + 0x12c, bad);
        let mut fields = ResetFields::default();
        let res = reset(
            &mut bus,
            &mut fields,
            ResetInputs {
                enable_mask: 1 << 14,
                boot0: 0x1234,
                interrupt_managed: false,
            },
            true,
        );
        assert_eq!(res, Err(ResetError::Service(invalid)));
        assert_eq!(fields, ResetFields::default());
        assert!(!bus.wrote(BASE + 0x84));

        // wait_halt never treats a faulting CPUCTL word as halted.
        let mut bus = FaultBus::enabled(BASE + 0x100, bad);
        assert_eq!(wait_halt(&mut bus), Err(invalid));
    }
}

#[test]
fn reset_fails_closed_on_sec2_fault_words_while_enabled() {
    let inputs = ResetInputs {
        enable_mask: 1 << 14,
        boot0: 0x1234,
        interrupt_managed: false,
    };
    let invalid = crate::rmapi::status::INVALID_STATE;
    for bad in [0xbadf_1200, u32::MAX] {
        for fault_at in [BASE + 0x3c0, BASE + 0x40, BASE + 0x10c] {
            let mut bus = FaultBus::enabled(fault_at, bad);
            let mut fields = ResetFields::default();
            assert_eq!(
                reset(&mut bus, &mut fields, inputs, true),
                Err(ResetError::Service(invalid))
            );
            if fault_at != BASE + 0x10c {
                assert!(
                    !bus.wrote(fault_at),
                    "unexpected write to {fault_at:#x} on {bad:#x}"
                );
            }
            assert!(!bus.wrote(BASE + 0x84));
        }
    }
}

#[test]
fn reset_skips_pri_error_writes_and_fails_on_bus_loss_while_disabled() {
    let inputs = ResetInputs {
        enable_mask: 1 << 14,
        boot0: 0x1234,
        interrupt_managed: false,
    };
    let invalid = crate::rmapi::status::INVALID_STATE;

    // Single-register PRI-error vs bus-loss checks on both enable and disable paths.
    // Include 0xbad0_0002 so DMACTL bits [2:1] are set if a PRI error word were misread as data.
    for fault_at in [BASE + 0x3c0, BASE + 0x40, BASE + 0x10c] {
        for pri_err in [0xbadf_1200, 0xbad0_0002] {
            // PRI error while disabled: skip faulted write / end scrub poll, never fabricate 0.
            let mut bus = FaultBus::disabled(Some(fault_at), pri_err);
            let mut fields = ResetFields::default();
            let status = reset(&mut bus, &mut fields, inputs, true).unwrap();
            assert_eq!(status.interface_scrub, Some(NvStatus::OK));
            assert!(bus.enabled);
            if fault_at == BASE + 0x3c0 {
                assert!(bus.writes_at(BASE + 0x3c0).is_empty());
            } else {
                assert_eq!(bus.writes_at(BASE + 0x3c0), std::vec![1, 0]);
            }
            if fault_at == BASE + 0x40 {
                // Only the post-enable scrub(io, true) writes BASE + 0x40; the disabled scrub skips it.
                assert_eq!(bus.writes_at(BASE + 0x40), std::vec![0]);
                let enable_pos = bus
                    .events
                    .iter()
                    .position(|&(k, a, v)| k == "w" && a == 0x200 && v & (1 << 14) != 0)
                    .unwrap();
                assert!(!bus.events[..enable_pos]
                    .iter()
                    .any(|&(k, a, _)| k == "w" && a == BASE + 0x40));
            }

            // Disable path (starts enabled, clears PMC bit 14, then calls pulse(io, false)).
            let mut bus = FaultBus::disabled(Some(fault_at), pri_err);
            bus.enabled = true;
            let mut fields = ResetFields::default();
            let status = reset(&mut bus, &mut fields, inputs, false).unwrap();
            assert_eq!(status.interface_scrub, Some(NvStatus::OK));
            assert!(!bus.enabled);
            if fault_at != BASE + 0x10c {
                assert!(!bus.wrote(fault_at));
            }
        }

        // Bus loss while disabled: fail closed unconditionally without returning OK.
        let mut bus = FaultBus::disabled(Some(fault_at), u32::MAX);
        let mut fields = ResetFields::default();
        assert_eq!(
            reset(&mut bus, &mut fields, inputs, true),
            Err(ResetError::Service(invalid))
        );
        assert!(!bus.enabled);
        if fault_at != BASE + 0x10c {
            assert!(!bus.wrote(fault_at));
        }

        let mut bus = FaultBus::disabled(Some(fault_at), u32::MAX);
        bus.enabled = true;
        let mut fields = ResetFields::default();
        assert_eq!(
            reset(&mut bus, &mut fields, inputs, false),
            Err(ResetError::Service(invalid))
        );
        if fault_at != BASE + 0x10c {
            assert!(!bus.wrote(fault_at));
        }
    }

    // If the first 0x3c0 read succeeds and the deassert read faults while disabled,
    // fail closed instead of fabricating 0 or leaving reset asserted silently.
    let mut bus = FaultBus::disabled(Some(BASE + 0x3c0), 0xbadf_1200);
    bus.fault_after_write_3c0 = true;
    let mut fields = ResetFields::default();
    assert_eq!(
        reset(&mut bus, &mut fields, inputs, true),
        Err(ResetError::Service(invalid))
    );
    assert_eq!(bus.writes_at(BASE + 0x3c0), std::vec![1]);
    assert!(!bus.enabled);

    // Full [true, false, true] reset sequence when all SEC2 registers return PRI error while disabled.
    let mut bus = FaultBus::disabled(None, 0xbadf_1200);
    let mut fields = ResetFields::default();
    for enable in [true, false, true] {
        let status = reset(&mut bus, &mut fields, inputs, enable).unwrap();
        assert_eq!(status.interface_scrub, Some(NvStatus::OK));
    }
    assert!(bus.enabled);
    assert!(bus.writes_at(BASE + 0x3c0).is_empty());
}
