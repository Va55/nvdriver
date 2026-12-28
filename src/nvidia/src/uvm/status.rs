//! NV_STATUS values used by the UVM paths of this module (nvstatuscodes.h names and
//! values of 580.178.04).
use nv_rs_abi::NvStatus;

pub const OK: NvStatus = NvStatus(0);
pub const BUFFER_TOO_SMALL: NvStatus = NvStatus(0x02);
pub const BUSY_RETRY: NvStatus = NvStatus(0x03);
pub const GPU_UUID_NOT_FOUND: NvStatus = NvStatus(0x12);
pub const ILLEGAL_ACTION: NvStatus = NvStatus(0x16);
pub const INSUFFICIENT_RESOURCES: NvStatus = NvStatus(0x1a);
pub const INSUFFICIENT_PERMISSIONS: NvStatus = NvStatus(0x1b);
pub const INVALID_ACCESS_TYPE: NvStatus = NvStatus(0x1d);
pub const INVALID_ADDRESS: NvStatus = NvStatus(0x1e);
pub const INVALID_ARGUMENT: NvStatus = NvStatus(0x1f);
pub const INVALID_BASE: NvStatus = NvStatus(0x20);
pub const INVALID_CHANNEL: NvStatus = NvStatus(0x21);
pub const INVALID_CLIENT: NvStatus = NvStatus(0x23);
pub const INVALID_DEVICE: NvStatus = NvStatus(0x26);
pub const INVALID_FLAGS: NvStatus = NvStatus(0x29);
pub const INVALID_LIMIT: NvStatus = NvStatus(0x2e);
pub const INVALID_LOCK_STATE: NvStatus = NvStatus(0x2f);
pub const INVALID_OBJECT: NvStatus = NvStatus(0x31);
pub const INVALID_OBJECT_HANDLE: NvStatus = NvStatus(0x33);
pub const INVALID_STATE: NvStatus = NvStatus(0x40);
pub const IN_USE: NvStatus = NvStatus(0x17);
pub const NO_MEMORY: NvStatus = NvStatus(0x51);
pub const NOT_COMPATIBLE: NvStatus = NvStatus(0x54);
pub const NOT_SUPPORTED: NvStatus = NvStatus(0x56);
pub const OBJECT_NOT_FOUND: NvStatus = NvStatus(0x57);
pub const OPERATING_SYSTEM: NvStatus = NvStatus(0x59);
pub const OTHER_DEVICE_FOUND: NvStatus = NvStatus(0x5a);
pub const OUT_OF_RANGE: NvStatus = NvStatus(0x5b);
pub const PAGE_TABLE_NOT_AVAIL: NvStatus = NvStatus(0x5d);
pub const RC_ERROR: NvStatus = NvStatus(0x60);
pub const UVM_ADDRESS_IN_USE: NvStatus = NvStatus(0x68);
pub const WARN_NOTHING_TO_DO: NvStatus = NvStatus(0x0001_0006);
