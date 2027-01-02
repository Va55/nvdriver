// SPDX-License-Identifier: LicenseRef-MITNC-1.1
//! Offline query and validation interface over the 470.256.02 legacy-RM control
//! catalogue: class/ancestry lookup, exported-method lookup, caller/parameter-size
//! metadata checks, and an explicit "not ported" dispatch placeholder.
//!
//! This module is deliberately **not** wired into [`crate::rmapi::abi`]: the 580/GMC
//! selector `abi::current()` keeps its exact behaviour, no runtime dispatch path
//! calls this code, and no `-EOPNOTSUPP` path is unlocked. A later wiring package
//! can attach it to the top-level legacy-RM selector once that selector exists.
//!
//! What the 470 evidence establishes (see `tools/generate_kepler470_rm_tables.py`
//! for `nvidia.ko` function addresses and decoded fields):
//!
//! * A control key is `(object's class, full 32-bit method id)`. 470's
//!   `objGetExportedMethodDef` (`_nv032740rm`) walks the object's relative
//!   chain and compares the full method id at `NVOC_EXPORTED_METHOD_DEF +0x10`;
//!   the id's upper 16 bits are usually one of the class's external aliases but
//!   not a class selector (the channel class exports `0x506f0105`, whose high
//!   half is not an external alias at all). [`find_method`] therefore searches
//!   the catalogue's distinct ids, and class-scoped lookup must use
//!   [`find_method_for_class`] / [`find_method_in_class`].
//! * A class's own export table is searched first, then its NVOC cast-chain
//!   ancestors nearest first, exactly as the 580 `resControlLookup` walks the
//!   580 `ANCESTORS` table. The 470 `ancestors` list is that cast chain in
//!   order (`NVOC_CASTINFO` relatives, the class itself first).
//! * The 470 parameter-size gate (`_nv036045rm`, `0x75f110`): an unexported
//!   method returns `0x56` (`NV_ERR_NOT_SUPPORTED`); `parameterSize == 0` skips
//!   the size check; otherwise the request's parameter block size must equal
//!   `parameterSize` exactly or the call returns `0x3A`
//!   (`NV_ERR_INVALID_PARAM_STRUCT`).
//! * 470's `NVOC_EXPORTED_METHOD_DEF.flags` layout differs from 580's. Over the
//!   1,014 method ids shared with the 580 table, 470 bit `0x4` matches 580
//!   `PRIVILEGED` (`0x4`), 470 bit `0x10` matches 580 `NON_PRIVILEGED` (`0x8`,
//!   641/646 ids) and 470 bit `0x400` matches 580 `INTERNAL` (`0x80`, 89/93 ids);
//!   470 has no `0x8` or `0x80` bits. The 470 code site that executes these flag
//!   checks was not recovered in the bounded search; the bit names are the 580
//!   prologue's names carried over by that correlation, not a guess at values.
//!   `access_right` is `0` on 1,628 methods and `2` (`RS_ACCESS_NICE`) on five
//!   (`0xa06f0109`, `0xa06f0111`, `0xa06c0107`, `0xa06c0110`, `0x20801115`).
//!
//! Every exported handler body (1,633 functions) is **not** ported. There is no
//! handler table here and [`Kepler470RmApi::dispatch_offline`] never reports
//! success: it returns `NOT_SUPPORTED` for known and unknown commands alike, and
//! leaves the parameter buffer untouched. It never fills in 580/GV100 defaults
//! (power limits, temperatures, BIOS strings) for values it has not read; that
//! is the Fermi `#648` rule: a fabricated success is worse than an explicit
//! refusal.

use crate::rmapi::status;
use nv_rs_abi::NvStatus;

pub use super::kepler470_tables::{
    Kepler470Class, Kepler470ControlMethod, BY_ID, CLASSES, EXTERNAL_CLASSES, INPUT_JSON_SHA256,
    METHODS, SOURCE_KO_SHA256, SOURCE_KO_SIZE,
};

/// 470 `RMCTRL_FLAGS` bit for a PRIVILEGED control (same bit position as 580).
pub const FLAG_PRIVILEGED: u32 = 0x4;
/// 470 `RMCTRL_FLAGS` bit for a NON_PRIVILEGED control (580 uses `0x8`).
pub const FLAG_NON_PRIVILEGED: u32 = 0x10;
/// 470 `RMCTRL_FLAGS` bit for an INTERNAL control (580 uses `0x80`).
pub const FLAG_INTERNAL: u32 = 0x400;
/// `access_right` value `RS_ACCESS_NICE` in the 470 catalogue.
pub const ACCESS_RIGHT_NICE: u32 = 2;

/// No special caller right: an unprivileged user-space client.
pub const CALLER_USER: u32 = 0;
/// The caller has administrator rights (`RS_PRIV_LEVEL_USER_ROOT`).
pub const CALLER_ADMIN: u32 = 0x1;
/// The caller is RM itself / in-kernel (`RS_PRIV_LEVEL_KERNEL` and above).
pub const CALLER_KERNEL: u32 = 0x2;

/// The methods this class exports itself, in method-id order.
pub fn methods_of(class: &Kepler470Class) -> &'static [Kepler470ControlMethod] {
    let first = class.first_method as usize;
    let end = first + class.method_count as usize;
    match METHODS.get(first..end) {
        Some(methods) => methods,
        None => &[],
    }
}

/// Look up an internal NVOC class definition by its internal class id.
pub fn find_class_by_internal(internal_class_id: u32) -> Option<&'static Kepler470Class> {
    let index = CLASSES
        .binary_search_by(|class| class.internal_class_id.cmp(&internal_class_id))
        .ok()?;
    CLASSES.get(index)
}

/// Look up a class definition by one of its external class ids (e.g. `0xa06f`).
pub fn find_class(external_class_id: u32) -> Option<&'static Kepler470Class> {
    let index = EXTERNAL_CLASSES
        .binary_search_by(|entry| entry.0.cmp(&external_class_id))
        .ok()?;
    let class_index = EXTERNAL_CLASSES.get(index)?.1 as usize;
    CLASSES.get(class_index)
}

/// The NVOC cast-chain ancestors of an internal class, nearest first.
pub fn ancestors_of(internal_class_id: u32) -> &'static [u32] {
    match find_class_by_internal(internal_class_id) {
        Some(class) => class.ancestors,
        None => &[],
    }
}

/// Look up a method by its full 32-bit id in the whole catalogue.
///
/// The 470 ids are distinct (1,633 ids for 1,633 methods), so this is a valid
/// global lookup; class-scoped resolution must use [`find_method_for_class`]
/// or [`find_method_in_class`]. Returns `None` for a command the catalogue
/// does not export.
pub fn find_method(id: u32) -> Option<&'static Kepler470ControlMethod> {
    let mut lo = 0usize;
    let mut hi = BY_ID.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let index = BY_ID[mid] as usize;
        let method = METHODS.get(index)?;
        if method.id == id {
            return Some(method);
        }
        if method.id < id {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}

/// Search only the class's own export table.
fn method_in_class(class: &Kepler470Class, cmd: u32) -> Option<&'static Kepler470ControlMethod> {
    let methods = methods_of(class);
    let index = methods
        .binary_search_by(|method| method.id.cmp(&cmd))
        .ok()?;
    methods.get(index)
}

/// Look up a method on an internal class: its own table first, then its
/// ancestors in `ancestors` order (nearest first), as `resControlLookup` walks
/// them. Ancestors outside the recorded 108 class definitions export no
/// methods in this catalogue and are skipped.
pub fn find_method_in_class(
    internal_class_id: u32,
    cmd: u32,
) -> Option<&'static Kepler470ControlMethod> {
    let class = find_class_by_internal(internal_class_id)?;
    if let Some(method) = method_in_class(class, cmd) {
        return Some(method);
    }
    for ancestor in class.ancestors {
        if let Some(ancestor_class) = find_class_by_internal(*ancestor) {
            if let Some(method) = method_in_class(ancestor_class, cmd) {
                return Some(method);
            }
        }
    }
    None
}

/// Look up a method on an object whose external class id is `class` (e.g.
/// `0xa06f`): the class's own methods first, then its cast-chain ancestors.
pub fn find_method_for_class(class: u32, cmd: u32) -> Option<&'static Kepler470ControlMethod> {
    let class = find_class(class)?;
    find_method_in_class(class.internal_class_id, cmd)
}

/// Offline metadata check of the 470 control prologue rules.
///
/// `caller_access` is a bit mask of [`CALLER_ADMIN`] and [`CALLER_KERNEL`]
/// ([`CALLER_USER`] for an unprivileged user). The flag positions are 470's
/// (`0x4` PRIVILEGED, `0x10` NON_PRIVILEGED, `0x400` INTERNAL); `access_right`
/// `2` is `RS_ACCESS_NICE`. Order follows the 580 prologue: INTERNAL first
/// (kernel callers pass), then privilege flags (a kernel-only control needs a
/// kernel caller), then the access right (a non-zero right needs an
/// administrator or kernel caller). The 470 parameter-size rule follows: a
/// `param_size` of 0 skips the check, a non-zero size must equal `params_len`
/// exactly or the call fails with `INVALID_PARAM_STRUCT` (`0x3A`).
///
/// The relative order of the privilege check and the size check inside 470 was
/// not recovered; a request that is both unauthorised and wrongly sized
/// therefore reports the privilege error here.
pub const fn check_method_access(
    method: &Kepler470ControlMethod,
    caller_access: u32,
    params_len: usize,
) -> Result<(), NvStatus> {
    let kernel = caller_access & CALLER_KERNEL != 0;
    let admin = caller_access & CALLER_ADMIN != 0 || kernel;
    if !kernel {
        if method.flags & FLAG_INTERNAL != 0 {
            return Err(status::NOT_SUPPORTED);
        }
        if method.flags & FLAG_PRIVILEGED != 0 && !admin {
            return Err(status::INSUFFICIENT_PERMISSIONS);
        }
        if method.flags & (FLAG_PRIVILEGED | FLAG_NON_PRIVILEGED) == 0 {
            return Err(status::INSUFFICIENT_PERMISSIONS);
        }
        if method.access_right != 0 && !admin {
            return Err(status::INSUFFICIENT_PERMISSIONS);
        }
    }
    if method.param_size != 0 && params_len != method.param_size as usize {
        return Err(status::INVALID_PARAM_STRUCT);
    }
    Ok(())
}

/// Offline 470.256.02 legacy-RM interface: catalogue queries plus the
/// metadata checks, with no ported handler behind any command.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kepler470RmApi;

impl Kepler470RmApi {
    pub const fn new() -> Self {
        Self
    }

    /// Global lookup by full method id; see [`find_method`].
    pub fn find_method(&self, cmd: u32) -> Option<&'static Kepler470ControlMethod> {
        find_method(cmd)
    }

    /// Class-scoped lookup by external class id; see [`find_method_for_class`].
    pub fn find_method_for_class(
        &self,
        class: u32,
        cmd: u32,
    ) -> Option<&'static Kepler470ControlMethod> {
        find_method_for_class(class, cmd)
    }

    /// Metadata-only caller and parameter-size check; see
    /// [`check_method_access`].
    pub fn check_method_access(
        &self,
        method: &Kepler470ControlMethod,
        caller_access: u32,
        params_len: usize,
    ) -> Result<(), NvStatus> {
        check_method_access(method, caller_access, params_len)
    }

    /// Offline dispatch placeholder. Every exported handler body is unported,
    /// so this returns `Err(NvStatus::NOT_SUPPORTED)` for every command and
    /// never changes `_params`.
    ///
    /// Both cases are `0x56` for different reasons: 470's `_nv036045rm` returns
    /// `NV_ERR_NOT_SUPPORTED` when the method is not exported (lookup miss),
    /// and a known method is a handler this package does not implement. It
    /// must never return `Ok(())` or write a default (power, temperature, BIOS
    /// string) into the parameter block: that would fabricate state the
    /// hardware never reported (the Fermi `#648` lesson).
    pub fn dispatch_offline(&self, cmd: u32, _params: &mut [u8]) -> Result<(), NvStatus> {
        let _known = find_method(cmd);
        Err(status::NOT_SUPPORTED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::chip_arch::{
        kepler_class_set, primary_classes_for_chip, ArchFamily, KeplerClassSet,
    };

    fn method(id: u32) -> &'static Kepler470ControlMethod {
        match find_method(id) {
            Some(method) => method,
            None => panic!("catalogue missing method {id:#x}"),
        }
    }

    #[test]
    fn catalogue_has_expected_totals() {
        assert_eq!(METHODS.len(), 1633);
        assert_eq!(CLASSES.len(), 108);
        assert_eq!(BY_ID.len(), 1633);
        assert_eq!(EXTERNAL_CLASSES.len(), 216);
        assert_eq!(INPUT_JSON_SHA256.len(), 64);
        assert_eq!(SOURCE_KO_SHA256.len(), 64);
        assert_eq!(SOURCE_KO_SIZE, 42_732_736);

        let exporting = CLASSES.iter().filter(|c| c.method_count != 0).count();
        assert_eq!(exporting, 49);
        let total: usize = CLASSES.iter().map(|c| c.method_count as usize).sum();
        assert_eq!(total, METHODS.len());

        // BY_ID is sorted by method id and covers every method exactly once.
        for pair in BY_ID.windows(2) {
            assert!(pair[0] != pair[1]);
            let left = METHODS[pair[0] as usize].id;
            let right = METHODS[pair[1] as usize].id;
            assert!(left < right, "{left:#x} !< {right:#x}");
        }
        let mut seen = 0usize;
        for class in CLASSES.iter() {
            let first = class.first_method as usize;
            let end = first + class.method_count as usize;
            assert!(end <= METHODS.len());
            seen += class.method_count as usize;
        }
        assert_eq!(seen, METHODS.len());
    }

    #[test]
    fn class_method_ranges_and_sorting_are_consistent() {
        for class in CLASSES.iter() {
            let methods = methods_of(class);
            assert_eq!(methods.len(), class.method_count as usize);
            for pair in methods.windows(2) {
                assert!(
                    pair[0].id < pair[1].id,
                    "class {:#x} methods unsorted",
                    class.internal_class_id
                );
            }
            for method in methods {
                assert_eq!(method.class, class.internal_class_id);
            }
        }
    }

    #[test]
    fn lookup_matches_known_samples_and_boundaries() {
        // Boundary ids of the whole catalogue.
        let min = METHODS.iter().map(|m| m.id).min().unwrap();
        let max = METHODS.iter().map(|m| m.id).max().unwrap();
        assert_eq!(min, 0x101);
        assert_eq!(max, 0xc763_0103);
        assert_eq!(method(min).handler, 14_814);
        assert_eq!(method(min).class, 0x37a701);
        assert_eq!(method(min).flags, 0x811);
        assert_eq!(method(min).access_right, 0);
        assert_eq!(method(min).param_size, 40);
        assert_eq!(method(max).handler, 40_714);
        assert_eq!(method(max).class, 0xebb6da);
        assert_eq!(method(max).flags, 0x0);
        assert_eq!(method(max).param_size, 536);

        // Cross-class samples read from the JSON catalogue.
        let channel = method(0x506f_0105);
        assert_eq!(channel.handler, 28_794);
        assert_eq!(channel.class, 0x5d8d70);
        assert_eq!(channel.flags, 0x10);
        assert_eq!(channel.param_size, 8);
        let channel_start = method(0x906f_0101);
        assert_eq!(channel_start.handler, 28_771);
        assert_eq!(channel_start.param_size, 16);
        let channel_multi = method(0xa06c_0101);
        assert_eq!(channel_multi.handler, 12_790);
        assert_eq!(channel_multi.param_size, 2);
        let subdevice = method(0x2080_0801);
        assert_eq!(subdevice.handler, 38_606);
        assert_eq!(subdevice.class, 0x4b01b3);
        assert_eq!(subdevice.param_size, 16);
        let display = method(0x73_0101);
        assert_eq!(display.handler, 18_833);
        assert_eq!(display.class, 0x41f4f2);
        let device = method(0x80_0102);
        assert_eq!(device.handler, 16_529);
        assert_eq!(device.class, 0xe0ac20);
        let vaspace = method(0x90f1_0101);
        assert_eq!(vaspace.handler, 40_157);
        assert_eq!(vaspace.class, 0xcd048b);
        let private = method(0x83de_0403);
        assert_eq!(private.handler, 38_206);
        assert_eq!(private.class, 0x9afab7);
        let profiler_base = method(0xb0cc_0101);
        assert_eq!(profiler_base.handler, 35_602);
        assert_eq!(profiler_base.class, 0x4976fc);
    }

    #[test]
    fn class_scoped_lookup_resolves_external_and_internal_ids() {
        let channel = match find_class(0xa06f) {
            Some(class) => class,
            None => panic!("channel class missing"),
        };
        assert_eq!(channel.internal_class_id, 0x5d8d70);
        assert_eq!(
            find_method_for_class(0xa06f, 0x906f_0101).unwrap().handler,
            28_771
        );
        assert_eq!(
            find_method_for_class(0xa06f, 0x506f_0105).unwrap().handler,
            28_794
        );
        // The same internal class is reached through every generation alias.
        for alias in [
            0x906f, 0xa06f, 0xa16f, 0xb06f, 0xc06f, 0xc36f, 0xc46f, 0xc56f,
        ] {
            let found = find_method_for_class(alias, 0x906f_0101);
            assert_eq!(found.map(|m| m.handler), Some(28_771), "alias {alias:#x}");
        }
        assert_eq!(find_method_in_class(0x5d8d70, 0xa06c_0101), None);
        // The high 16 bits are not a class selector: 0x506f is no external id.
        assert!(find_class(0x506f).is_none());
        assert_eq!(find_method(0x506f_0105).unwrap().class, 0x5d8d70);
    }

    #[test]
    fn ancestry_falls_back_from_class_to_nearest_ancestor() {
        // Class 0x76 (external 0x76) exports nothing itself; all 7 methods come
        // from ancestor 0x4789f2 (the only JSON-recorded ancestor that exports).
        let consumer = find_class(0x76).unwrap();
        assert_eq!(consumer.internal_class_id, 0xaac69e);
        assert_eq!(consumer.method_count, 0);
        assert_eq!(ancestors_of(0xaac69e)[0], 0x4789f2);
        let inherited = find_method_for_class(0x76, 0x410112).unwrap();
        assert_eq!(inherited.handler, 29_529);
        assert_eq!(inherited.class, 0x4789f2);
        assert_eq!(
            find_method_in_class(0xaac69e, 0x410112).unwrap().handler,
            29_529
        );

        // A class with both own and inherited methods: own table first, then
        // ancestors. 0x9170 owns 0x50700101 and inherits 0x50700115 from 0x999839.
        let own = find_method_for_class(0x9170, 0x5070_0101).unwrap();
        assert_eq!(own.handler, 19_506);
        assert_eq!(own.class, 0x6de38f);
        let inherited = find_method_for_class(0x9170, 0x5070_0115).unwrap();
        assert_eq!(inherited.handler, 18_951);
        assert_eq!(inherited.class, 0x999839);
    }

    /// The 470 catalogue has no class that re-declares an ancestor's method id
    /// (checked here across all 108 classes). So no "child overrides parent"
    /// sample can be built from committed data; what is checked instead is that
    /// every own method of a class that also inherits resolves to the own table
    /// first, and that every inheritable ancestor method resolves to the first
    /// ancestor in cast order that exports it.
    #[test]
    fn own_methods_take_precedence_and_inheritance_order_is_stable() {
        let mut classes_with_own_and_inherited = 0usize;
        let mut inherited_total = 0usize;
        for class in CLASSES.iter() {
            let own = methods_of(class);
            for method in own {
                let resolved = find_method_in_class(class.internal_class_id, method.id)
                    .expect("own method must resolve");
                assert_eq!(resolved.handler, method.handler);
                assert_eq!(resolved.class, class.internal_class_id);
            }
            let mut inherited_here = 0usize;
            for ancestor in class.ancestors {
                let ancestor_class = match find_class_by_internal(*ancestor) {
                    Some(ancestor_class) => ancestor_class,
                    None => continue,
                };
                for method in methods_of(ancestor_class) {
                    // No class re-declares an ancestor's id: the 470 data has
                    // no override case to exercise.
                    assert!(
                        own.iter().all(|own_method| own_method.id != method.id),
                        "unexpected override {:#x}",
                        method.id
                    );
                    let resolved = find_method_in_class(class.internal_class_id, method.id)
                        .expect("inherited method must resolve");
                    assert_eq!(resolved.handler, method.handler);
                    assert_eq!(resolved.class, ancestor_class.internal_class_id);
                    inherited_here += 1;
                }
            }
            inherited_total += inherited_here;
            if !own.is_empty() && inherited_here != 0 {
                classes_with_own_and_inherited += 1;
            }
        }
        assert_eq!(classes_with_own_and_inherited, 3);
        assert!(inherited_total >= 58, "inherited total {inherited_total}");
    }

    #[test]
    fn unknown_class_and_method_return_none() {
        assert_eq!(find_method(0), None);
        assert_eq!(find_method(0xffff_ffff), None);
        assert_eq!(find_method(0x1234_5678), None);
        assert_eq!(find_method_for_class(0xa06f, 0xdead_beef), None);
        assert_eq!(find_method_for_class(0xffff_ffff, 0x906f_0101), None);
        assert_eq!(find_method_in_class(0xffff_ffff, 0x101), None);
        assert_eq!(find_class(0xffff_ffff), None);
        assert_eq!(find_class_by_internal(0xffff_ffff), None);
        assert!(ancestors_of(0xffff_ffff).is_empty());
    }

    #[test]
    fn privilege_flag_matrix_follows_470_bits() {
        // NON_PRIVILEGED 0x10, access 0, no fixed size: every caller passes.
        let nonpriv = method(0xf0101);
        assert_eq!(
            nonpriv.flags & (FLAG_PRIVILEGED | FLAG_NON_PRIVILEGED),
            FLAG_NON_PRIVILEGED
        );
        for caller in [CALLER_USER, CALLER_ADMIN, CALLER_KERNEL] {
            assert_eq!(check_method_access(nonpriv, caller, 0), Ok(()));
        }

        // PRIVILEGED 0x4, access 0: user denied, admin/kernel allowed.
        let priv_method = method(0x13c);
        assert_eq!(priv_method.flags & FLAG_PRIVILEGED, FLAG_PRIVILEGED);
        assert_eq!(
            check_method_access(priv_method, CALLER_USER, 1),
            Err(status::INSUFFICIENT_PERMISSIONS)
        );
        assert_eq!(check_method_access(priv_method, CALLER_ADMIN, 1), Ok(()));
        assert_eq!(check_method_access(priv_method, CALLER_KERNEL, 1), Ok(()));

        // Kernel-only (neither privilege bit): even an administrator is denied.
        let kernel_only = method(0x20101);
        assert_eq!(
            kernel_only.flags & (FLAG_PRIVILEGED | FLAG_NON_PRIVILEGED),
            0
        );
        assert_eq!(
            check_method_access(kernel_only, CALLER_USER, 40),
            Err(status::INSUFFICIENT_PERMISSIONS)
        );
        assert_eq!(
            check_method_access(kernel_only, CALLER_ADMIN, 40),
            Err(status::INSUFFICIENT_PERMISSIONS)
        );
        assert_eq!(check_method_access(kernel_only, CALLER_KERNEL, 40), Ok(()));

        // INTERNAL 0x400: a user caller gets NOT_SUPPORTED before privilege.
        let internal = method(0x802002);
        assert_eq!(internal.flags & FLAG_INTERNAL, FLAG_INTERNAL);
        assert_eq!(
            check_method_access(internal, CALLER_USER, 32),
            Err(status::NOT_SUPPORTED)
        );
        assert_eq!(
            check_method_access(internal, CALLER_ADMIN, 32),
            Err(status::NOT_SUPPORTED)
        );
        assert_eq!(check_method_access(internal, CALLER_KERNEL, 32), Ok(()));
        // A kernel caller still gets the exact size check.
        assert_eq!(
            check_method_access(internal, CALLER_KERNEL, 31),
            Err(status::INVALID_PARAM_STRUCT)
        );
    }

    #[test]
    fn access_right_requires_admin_or_kernel() {
        for id in [
            0xa06f_0109u32,
            0xa06f_0111,
            0xa06c_0107,
            0xa06c_0110,
            0x2080_1115,
        ] {
            let method = method(id);
            assert_eq!(method.access_right, ACCESS_RIGHT_NICE, "{id:#x}");
            assert_eq!(
                check_method_access(method, CALLER_USER, method.param_size as usize),
                Err(status::INSUFFICIENT_PERMISSIONS),
                "{id:#x}"
            );
            assert_eq!(
                check_method_access(method, CALLER_ADMIN, method.param_size as usize),
                Ok(()),
                "{id:#x}"
            );
            assert_eq!(
                check_method_access(method, CALLER_KERNEL, method.param_size as usize),
                Ok(()),
                "{id:#x}"
            );
        }
        let nice_count = METHODS.iter().filter(|m| m.access_right != 0).count();
        assert_eq!(nice_count, 5);
    }

    #[test]
    fn parameter_size_must_match_exactly_unless_zero() {
        // param_size 12 (0x110): exact only.
        let sized = method(0x110);
        assert_eq!(sized.param_size, 12);
        assert_eq!(sized.flags, 0x10);
        assert_eq!(check_method_access(sized, CALLER_USER, 12), Ok(()));
        assert_eq!(
            check_method_access(sized, CALLER_USER, 11),
            Err(status::INVALID_PARAM_STRUCT)
        );
        assert_eq!(
            check_method_access(sized, CALLER_USER, 13),
            Err(status::INVALID_PARAM_STRUCT)
        );
        assert_eq!(
            check_method_access(sized, CALLER_KERNEL, 0),
            Err(status::INVALID_PARAM_STRUCT)
        );

        // param_size 0 skips the check for every length.
        let no_fixed_size = method(0x704);
        assert_eq!(no_fixed_size.param_size, 0);
        for len in [0usize, 1, 4096] {
            assert_eq!(check_method_access(no_fixed_size, CALLER_USER, len), Ok(()));
        }
    }

    #[test]
    fn dispatch_offline_refuses_every_command_and_leaves_params_untouched() {
        let api = Kepler470RmApi::new();
        let snapshot = [0xa5u8; 37];
        for method in METHODS.iter() {
            let mut params = snapshot;
            let result = api.dispatch_offline(method.id, &mut params);
            assert_eq!(result, Err(status::NOT_SUPPORTED), "{:#x}", method.id);
            assert_eq!(params, snapshot, "{:#x}", method.id);
        }
        for cmd in [0u32, 1, 0xffff_ffff, 0x1234_5678, 0xdead_beef] {
            let mut params = snapshot;
            let result = api.dispatch_offline(cmd, &mut params);
            assert_eq!(result, Err(status::NOT_SUPPORTED), "{cmd:#x}");
            assert_eq!(params, snapshot, "{cmd:#x}");
        }
        // An empty parameter block is also never touched.
        let mut empty: [u8; 0] = [];
        assert_eq!(
            api.dispatch_offline(0x2080_0801, &mut empty),
            Err(status::NOT_SUPPORTED)
        );
    }

    #[test]
    fn kepler_primary_classes_exist_in_the_470_catalogue() {
        // The 470 tuple table gives GK104/GK106/GK107 (arch 0x0e, impl 4/6/7)
        // the generation-A class set; `chip_arch` must agree with the catalogue.
        for impl_id in [4u32, 6, 7] {
            assert_eq!(kepler_class_set(0x0e, impl_id), KeplerClassSet::GenerationA);
            let classes = primary_classes_for_chip(ArchFamily::Kepler, 0x0e, impl_id);
            assert_eq!(classes.compute, 0xa0c0);
            assert_eq!(classes.graphics, 0xa097);
            assert_eq!(classes.channel, 0xa06f);
            assert_eq!(classes.copy, 0xa0b5);
            for class_id in [
                classes.compute,
                classes.graphics,
                classes.channel,
                classes.copy,
            ] {
                assert!(
                    find_class(class_id as u32).is_some(),
                    "external class {class_id:#x} missing from the 470 catalogue"
                );
            }
        }

        // Compute and graphics share internal class 0x97648; copy is 0x56ca55;
        // channel is 0x5d8d70. The first two and copy export no methods of
        // their own in 470 (their cast-chain ancestors outside the 108 recorded
        // definitions export none either), so only channel offers methods here.
        let compute = find_class(0xa0c0).unwrap();
        let graphics = find_class(0xa097).unwrap();
        let channel = find_class(0xa06f).unwrap();
        let copy = find_class(0xa0b5).unwrap();
        assert_eq!(compute.internal_class_id, 0x97648);
        assert_eq!(graphics.internal_class_id, 0x97648);
        assert_eq!(channel.internal_class_id, 0x5d8d70);
        assert_eq!(copy.internal_class_id, 0x56ca55);
        assert_eq!(compute.method_count, 0);
        assert_eq!(graphics.method_count, 0);
        assert_eq!(copy.method_count, 0);
        assert_eq!(channel.method_count, 42);
        assert_eq!(compute.create, 3256);
        assert_eq!(copy.create, 3192);
        assert_eq!(find_method_for_class(0xa0c0, 0x906f_0101), None);

        // The other Kepler tuples' primary classes are also in the catalogue.
        assert_eq!(kepler_class_set(0x0f, 0), KeplerClassSet::GenerationB);
        let gen_b = primary_classes_for_chip(ArchFamily::Kepler, 0x0f, 0);
        assert_eq!(
            (gen_b.compute, gen_b.graphics, gen_b.channel, gen_b.copy),
            (0xa1c0, 0xa197, 0xa16f, 0xa0b5)
        );
        assert_eq!(
            kepler_class_set(0x10, 6),
            KeplerClassSet::GenerationBWithGenerationAChannel
        );
        let gen_b_a_channel = primary_classes_for_chip(ArchFamily::Kepler, 0x10, 6);
        assert_eq!(
            (
                gen_b_a_channel.compute,
                gen_b_a_channel.graphics,
                gen_b_a_channel.channel,
                gen_b_a_channel.copy,
            ),
            (0xa1c0, 0xa197, 0xa06f, 0xa0b5)
        );
        for class_id in [
            gen_b.compute,
            gen_b.graphics,
            gen_b.channel,
            gen_b.copy,
            gen_b_a_channel.compute,
            gen_b_a_channel.graphics,
            gen_b_a_channel.channel,
        ] {
            assert!(
                find_class(class_id as u32).is_some(),
                "external class {class_id:#x} missing from the 470 catalogue"
            );
        }
    }

    #[test]
    fn abi_tables_are_not_changed_by_this_module() {
        // This module adds no `Abi` variant and edits no selector: 470-only
        // methods must not appear in the 580 default table, and the 470 tables
        // stay separate from `abi::tables`.
        let tables = crate::rmapi::abi::tables(crate::rmapi::abi::Abi::R580);
        assert_eq!(tables.methods.len(), 2107);
        assert!(tables.methods.iter().all(|method| method.id != 0x101));
        assert_eq!(find_method(0x101).unwrap().flags, 0x811);
        assert_eq!(Kepler470RmApi::new(), Kepler470RmApi);
    }
}
