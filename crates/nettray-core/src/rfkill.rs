// SPDX-License-Identifier: MIT
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};

const RFKILL_DEVICE: &str = "/dev/rfkill";
const SYS_CLASS_RFKILL: &str = "/sys/class/rfkill";

#[repr(C, packed)]
struct rfkill_event {
    idx: u32,
    type_: u8,
    op: u8,
    soft: u8,
    hard: u8,
}

// RFKILL_OP_CHANGE = 2 (kernel's include/uapi/linux/rfkill.h)
// For writes to /dev/rfkill, the kernel requires op to be
// RFKILL_OP_CHANGE (2) or RFKILL_OP_CHANGE_ALL (3).
const RFKILL_OP_CHANGE: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RfkillType {
    Wlan,
}

impl RfkillType {
    const WLAN_KERNEL_TYPE: u8 = 1;

    pub fn as_u8(&self) -> u8 {
        match self {
            RfkillType::Wlan => Self::WLAN_KERNEL_TYPE,
        }
    }

    pub fn as_u16(&self) -> u16 {
        u16::from(self.as_u8())
    }

    fn from_sysfs(value: &str) -> Option<Self> {
        match value {
            "wlan" => Some(Self::Wlan),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RfkillDevice {
    pub index: u32,
    pub kind: RfkillType,
    pub soft: bool,
    pub hard: bool,
}

/// Operations required by airplane mode. This keeps rfkill behavior injectable
/// for hardware-independent tests.
pub trait RfkillOps: Send + Sync {
    fn list(&self) -> io::Result<Vec<RfkillDevice>>;

    /// Change one rfkill device's software block state. It never changes a
    /// hardware block.
    fn set_soft_block(&self, index: u32, blocked: bool) -> io::Result<()>;
}

pub struct RfkillClient {
    fd: File,
}

impl RfkillClient {
    pub fn new() -> io::Result<Self> {
        // Open /dev/rfkill for write access (block/unblock operations).
        // Reads are no longer performed on this fd - listing uses sysfs.
        let fd = OpenOptions::new().write(true).open(RFKILL_DEVICE)?;
        Ok(Self { fd })
    }
}

impl RfkillOps for RfkillClient {
    /// Enumerate rfkill devices via sysfs.
    ///
    /// Reading from `/dev/rfkill` with `read()` blocks until an rfkill event
    /// occurs (state change). On a fresh open with no recent events, it blocks
    /// forever. Using sysfs avoids this entirely — it gives us the *current*
    /// state of all devices as simple file reads.
    fn list(&self) -> io::Result<Vec<RfkillDevice>> {
        let mut devices = Vec::new();
        let entries = fs::read_dir(SYS_CLASS_RFKILL)?;

        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();

            let index = match name.strip_prefix("rfkill").and_then(|s| s.parse().ok()) {
                Some(index) => index,
                None => continue,
            };

            let type_name = match fs::read_to_string(path.join("type")) {
                Ok(value) => value.trim().to_string(),
                Err(_) => continue,
            };

            let kind = match RfkillType::from_sysfs(&type_name) {
                Some(kind) => kind,
                None => continue,
            };

            let soft = read_sysfs_flag(&path.join("soft"))?;
            let hard = match fs::read_to_string(path.join("hard")) {
                Ok(value) => parse_sysfs_flag(&value)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return Err(error),
            };

            devices.push(RfkillDevice {
                index,
                kind,
                soft,
                hard,
            });
        }

        devices.sort_by_key(|device| device.index);
        Ok(devices)
    }

    fn set_soft_block(&self, index: u32, blocked: bool) -> io::Result<()> {
        let event = rfkill_event {
            idx: index,
            type_: RfkillType::Wlan.as_u8(),
            op: RFKILL_OP_CHANGE,
            soft: u8::from(blocked),
            hard: 0,
        };
        self.write_event(&event)
    }
}

fn read_sysfs_flag(path: &std::path::Path) -> io::Result<bool> {
    let value = fs::read_to_string(path)?;
    parse_sysfs_flag(&value)
}

fn parse_sysfs_flag(value: &str) -> io::Result<bool> {
    match value.trim() {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid rfkill flag: {value:?}"),
        )),
    }
}

impl RfkillClient {
    fn write_event(&self, event: &rfkill_event) -> io::Result<()> {
        let buf: [u8; std::mem::size_of::<rfkill_event>()] = unsafe {
            std::slice::from_raw_parts(
                event as *const _ as *const u8,
                std::mem::size_of::<rfkill_event>(),
            )
            .try_into()
            .unwrap()
        };
        self.fd.try_clone()?.write_all(&buf)?;
        Ok(())
    }
}
