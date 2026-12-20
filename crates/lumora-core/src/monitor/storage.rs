//! Drives: every drive letter with its free space (Lumora reads these), and
//! each physical disk's model, temperature, health and life left (asked
//! straight from the drive, which needs admin rights: the helper does it).

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Volume {
    /// "C:".
    pub letter: String,
    pub label: String,
    pub filesystem: String,
    pub total: u64,
    pub free: u64,
    /// "fixed", "removable", "network" or "other".
    pub kind: &'static str,
    /// The physical disk it's on, when known.
    pub disk: Option<u32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct DiskHealth {
    pub number: u32,
    pub model: String,
    /// "NVMe", "SATA", "USB", …
    pub bus: String,
    pub size: u64,
    pub temp: Option<f32>,
    /// Percent of rated life left (NVMe drives report it).
    pub life_left: Option<u32>,
    /// "good", "warning" or "unknown".
    pub health: String,
    pub power_on_hours: Option<u64>,
    /// Data written over the drive's life, bytes (NVMe).
    pub written: Option<u64>,
}

/// Reads an NVMe health log (512 bytes) into `d`.
pub fn read_nvme_health(log: &[u8], d: &mut DiskHealth) {
    if log.len() < 144 {
        return;
    }
    let kelvin = u16::from_le_bytes([log[1], log[2]]);
    if kelvin > 200 {
        d.temp = Some(kelvin as f32 - 273.15);
    }
    d.life_left = Some(100u32.saturating_sub(log[5] as u32));
    d.health = if log[0] == 0 { "good" } else { "warning" }.into();
    let u64_at = |at: usize| u64::from_le_bytes(log[at..at + 8].try_into().unwrap_or_default());
    // Data units are 1000 sectors of 512 bytes.
    d.written = Some(u64_at(48).saturating_mul(512_000));
    d.power_on_hours = Some(u64_at(128));
}

/// Reads a SATA drive's SMART data and thresholds (512 bytes each) into `d`.
/// Attributes differ by maker; the common ones are tried in turn.
pub fn read_ata_smart(data: &[u8], thresholds: &[u8], d: &mut DiskHealth) {
    if data.len() < 362 {
        return;
    }
    // (value, raw) of each attribute, by id.
    let mut attrs = std::collections::HashMap::new();
    for i in 0..30 {
        let a = &data[2 + i * 12..2 + i * 12 + 12];
        if a[0] == 0 {
            continue;
        }
        let mut raw = [0u8; 8];
        raw[..6].copy_from_slice(&a[5..11]);
        attrs.insert(a[0], (a[3], u64::from_le_bytes(raw)));
    }
    if attrs.is_empty() {
        return;
    }
    let value = |id: u8| attrs.get(&id).map(|a| a.0);
    let raw = |id: u8| attrs.get(&id).map(|a| a.1);

    // Temperature: the low byte of 194, or of 190 (airflow).
    if d.temp.is_none() {
        d.temp = [194u8, 190]
            .iter()
            .filter_map(|&id| raw(id))
            .map(|r| (r & 0xff) as f32)
            .find(|&t| t > 0.0 && t < 120.0);
    }
    // Hours: the low 32 bits of 9 (some drives put minutes above).
    d.power_on_hours = raw(9).map(|r| r & 0xffff_ffff);
    // Life left: whichever percentage the maker reports.
    d.life_left = [231u8, 202, 177, 233, 169]
        .iter()
        .filter_map(|&id| value(id))
        .find(|&v| v > 0 && v <= 100)
        .map(|v| v as u32);
    // Written: 241 (sectors on most drives), else 246 (Crucial/Micron).
    let intel = d.model.to_ascii_uppercase().contains("INTEL");
    d.written = match (raw(241), raw(246)) {
        (Some(r), _) if intel => Some(r.saturating_mul(32 << 20)),
        (Some(r), _) if r > 0 => Some(r.saturating_mul(512)),
        (_, Some(r)) if r > 0 => Some(r.saturating_mul(512)),
        _ => None,
    };
    // Health: an attribute at or below its failure threshold, or worn
    // sectors (reallocated, pending, unreadable), is a warning.
    let mut failing = false;
    if thresholds.len() >= 362 {
        for i in 0..30 {
            let t = &thresholds[2 + i * 12..2 + i * 12 + 12];
            if t[0] != 0 && t[1] > 0 && value(t[0]).is_some_and(|v| v <= t[1]) {
                failing = true;
            }
        }
    }
    let worn = [5u8, 197, 198].iter().any(|&id| raw(id).is_some_and(|r| r > 0));
    d.health = if failing || worn { "warning" } else { "good" }.into();
}

pub fn bus_name(t: u32) -> &'static str {
    match t {
        0x11 => "NVMe",
        0x0B => "SATA",
        0x07 => "USB",
        0x03 => "ATA",
        0x01 => "SCSI",
        0x0A => "SAS",
        0x08 => "RAID",
        0x0C => "SD",
        0x0D => "MMC",
        0x0F => "Virtual",
        _ => "Disk",
    }
}

pub use imp::{disk_health, volumes};

#[cfg(windows)]
mod imp {
    use super::{bus_name, read_ata_smart, read_nvme_health, DiskHealth, Volume};
    use crate::monitor::win::{from_wide, wide};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDriveStringsW,
        GetVolumeInformationW, FILE_SHARE_READ, FILE_SHARE_WRITE,
        IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Ioctl::IOCTL_STORAGE_QUERY_PROPERTY;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;

    struct File(HANDLE);
    impl Drop for File {
        fn drop(&mut self) {
            // SAFETY: our own handle.
            unsafe { CloseHandle(self.0) };
        }
    }

    fn open(path: &str, access: u32) -> Option<File> {
        let p = wide(path);
        // SAFETY: opening a device for queries only.
        let h = unsafe {
            CreateFileW(
                p.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        (h != INVALID_HANDLE_VALUE && !h.is_null()).then_some(File(h))
    }

    fn ioctl(f: &File, code: u32, input: &[u8], out_len: usize) -> Option<Vec<u8>> {
        let mut out = vec![0u8; out_len];
        let mut got = 0u32;
        // SAFETY: buffers as long as we say.
        let ok = unsafe {
            DeviceIoControl(
                f.0,
                code,
                input.as_ptr().cast(),
                input.len() as u32,
                out.as_mut_ptr().cast(),
                out.len() as u32,
                &mut got,
                std::ptr::null_mut(),
            )
        } != 0;
        ok.then(|| {
            out.truncate(got as usize);
            out
        })
    }

    fn disk_of(letter: &str) -> Option<u32> {
        let f = open(&format!("\\\\.\\{letter}"), 0)?;
        let out = ioctl(&f, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], 256)?;
        // { count, pad, { DiskNumber, pad, start, length }… }
        (out.len() >= 12).then(|| u32::from_le_bytes([out[8], out[9], out[10], out[11]]))
    }

    pub fn volumes() -> Vec<Volume> {
        let mut buf = vec![0u16; 512];
        // SAFETY: a buffer as long as we say.
        let n = unsafe { GetLogicalDriveStringsW(buf.len() as u32, buf.as_mut_ptr()) } as usize;
        let roots: Vec<String> = buf[..n.min(buf.len())]
            .split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect();
        roots
            .into_iter()
            .filter_map(|root| {
                let w = wide(&root);
                // SAFETY: valid root path.
                let kind = match unsafe { GetDriveTypeW(w.as_ptr()) } {
                    3 => "fixed",
                    2 => "removable",
                    4 => "network",
                    5 => return None, // CD/DVD
                    _ => "other",
                };
                let (mut free, mut total, mut _all_free) = (0u64, 0u64, 0u64);
                // SAFETY: valid root path.
                if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut free, &mut total, &mut _all_free) }
                    == 0
                {
                    return None;
                }
                let mut label = vec![0u16; 261];
                let mut fs = vec![0u16; 64];
                // SAFETY: buffers as long as we say.
                unsafe {
                    GetVolumeInformationW(
                        w.as_ptr(),
                        label.as_mut_ptr(),
                        label.len() as u32,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        fs.as_mut_ptr(),
                        fs.len() as u32,
                    )
                };
                let letter = root.trim_end_matches('\\').to_string();
                Some(Volume {
                    disk: if kind == "network" {
                        None
                    } else {
                        disk_of(&letter)
                    },
                    letter,
                    label: from_wide(&label),
                    filesystem: from_wide(&fs),
                    total,
                    free,
                    kind,
                })
            })
            .collect()
    }

    fn query(property: u32, extra: &[u8]) -> Vec<u8> {
        let mut q = Vec::with_capacity(8 + extra.len());
        q.extend_from_slice(&property.to_le_bytes());
        q.extend_from_slice(&0u32.to_le_bytes()); // PropertyStandardQuery
        q.extend_from_slice(extra);
        if extra.is_empty() {
            q.extend_from_slice(&[0u8; 4]);
        }
        q
    }

    fn cstr_at(b: &[u8], off: usize) -> String {
        if off == 0 || off >= b.len() {
            return String::new();
        }
        let end = b[off..]
            .iter()
            .position(|&c| c == 0)
            .map_or(b.len(), |e| off + e);
        String::from_utf8_lossy(&b[off..end]).trim().to_string()
    }

    /// A SMART command (`feature` 0xD0 reads the data, 0xD1 the
    /// thresholds) to a SATA drive; 512 bytes back.
    fn ata_smart(f: &File, feature: u8) -> Option<Vec<u8>> {
        const SMART_RCV_DRIVE_DATA: u32 = 0x0007_C088;
        // SENDCMDINPARAMS without its one-byte buffer: size, the ATA
        // registers, the drive number and reserved space.
        let mut input = vec![0u8; 32];
        input[0..4].copy_from_slice(&512u32.to_le_bytes());
        input[4..12].copy_from_slice(&[feature, 1, 1, 0x4F, 0xC2, 0xA0, 0xB0, 0]);
        // SENDCMDOUTPARAMS: size, driver status (12 bytes), then the data.
        let out = ioctl(f, SMART_RCV_DRIVE_DATA, &input, 16 + 512)?;
        let data = out.get(16..16 + 512)?.to_vec();
        data.iter().any(|&b| b != 0).then_some(data)
    }

    /// The same through a USB adapter that speaks SAT (ATA PASS-THROUGH
    /// wrapped in a SCSI command). Many adapters don't; then nothing.
    fn sat_smart(f: &File, feature: u8) -> Option<Vec<u8>> {
        const IOCTL_SCSI_PASS_THROUGH: u32 = 0x0004_D004;
        // SCSI_PASS_THROUGH (56 bytes on 64-bit), sense (32), data (512).
        let mut b = vec![0u8; 56 + 32 + 512];
        b[0..2].copy_from_slice(&56u16.to_le_bytes());
        b[6] = 12; // CDB length
        b[7] = 32; // sense length
        b[8] = 1; // data in
        b[12..16].copy_from_slice(&512u32.to_le_bytes());
        b[16..20].copy_from_slice(&5u32.to_le_bytes()); // seconds
        b[24..32].copy_from_slice(&88u64.to_le_bytes()); // data offset
        b[32..36].copy_from_slice(&56u32.to_le_bytes()); // sense offset
        // ATA PASS-THROUGH (12): PIO data in, length in the sector count.
        b[36..48].copy_from_slice(&[0xA1, 4 << 1, 0x0E, feature, 1, 0, 0x4F, 0xC2, 0xA0, 0xB0, 0, 0]);
        let out = ioctl(f, IOCTL_SCSI_PASS_THROUGH, &b, b.len())?;
        // A SCSI status other than "good" means the adapter said no.
        if out.get(2).copied().unwrap_or(1) != 0 {
            return None;
        }
        let data = out.get(88..88 + 512)?.to_vec();
        data.iter().any(|&b| b != 0).then_some(data)
    }

    /// Every physical disk's details (needs admin rights for health).
    pub fn disk_health() -> Vec<DiskHealth> {
        let mut out = Vec::new();
        for n in 0..16u32 {
            let path = format!("\\\\.\\PhysicalDrive{n}");
            let Some(f) = open(&path, GENERIC_READ | GENERIC_WRITE).or_else(|| open(&path, 0))
            else {
                continue;
            };
            let mut d = DiskHealth {
                number: n,
                health: "unknown".into(),
                ..Default::default()
            };
            // StorageDeviceProperty: model and bus.
            if let Some(b) = ioctl(&f, IOCTL_STORAGE_QUERY_PROPERTY, &query(0, &[]), 1024) {
                if b.len() >= 32 {
                    let at = |i: usize| {
                        u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize
                    };
                    let vendor = cstr_at(&b, at(12));
                    let product = cstr_at(&b, at(16));
                    d.model = if vendor.is_empty() || product.starts_with(&vendor) {
                        product
                    } else {
                        format!("{vendor} {product}")
                    };
                    d.bus = bus_name(at(28) as u32).into();
                }
            }
            if let Some(b) = ioctl(&f, IOCTL_DISK_GET_LENGTH_INFO, &[], 8) {
                if b.len() == 8 {
                    d.size = u64::from_le_bytes(b.try_into().unwrap_or_default());
                }
            }
            // StorageDeviceTemperatureProperty: any drive that reports one.
            if let Some(b) = ioctl(&f, IOCTL_STORAGE_QUERY_PROPERTY, &query(48, &[]), 256) {
                if b.len() >= 28 && u16::from_le_bytes([b[12], b[13]]) > 0 {
                    let t = i16::from_le_bytes([b[26], b[27]]);
                    if t > -40 && t < 150 {
                        d.temp = Some(t as f32);
                    }
                }
            }
            // StorageDeviceProtocolSpecificProperty: the NVMe health log.
            if d.bus == "NVMe" {
                let mut spec = Vec::new();
                for v in [3u32, 2, 2, 0, 40, 512, 0, 0, 0, 0] {
                    spec.extend_from_slice(&v.to_le_bytes());
                }
                let mut input = query(50, &spec);
                input.resize(8 + 40 + 512, 0);
                if let Some(b) = ioctl(&f, IOCTL_STORAGE_QUERY_PROPERTY, &input, 8 + 40 + 512) {
                    if b.len() >= 8 + 40 {
                        let off = u32::from_le_bytes([b[24], b[25], b[26], b[27]]) as usize;
                        if let Some(log) = b.get(8 + off..8 + off + 512) {
                            read_nvme_health(log, &mut d);
                        }
                    }
                }
            }
            // SATA drives (and USB ones whose adapter passes the question
            // on): their SMART data and thresholds.
            if d.bus != "NVMe" {
                let usb = d.bus == "USB";
                let read = |feature: u8| if usb { sat_smart(&f, feature) } else { ata_smart(&f, feature) };
                if let Some(data) = read(0xD0) {
                    let thresholds = read(0xD1).unwrap_or_default();
                    read_ata_smart(&data, &thresholds, &mut d);
                }
            }
            if !d.model.is_empty() || d.size > 0 {
                out.push(d);
            }
        }
        out
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{DiskHealth, Volume};
    pub fn volumes() -> Vec<Volume> {
        Vec::new()
    }
    pub fn disk_health() -> Vec<DiskHealth> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attr(buf: &mut [u8], slot: usize, id: u8, value: u8, raw: u64) {
        let a = &mut buf[2 + slot * 12..2 + slot * 12 + 12];
        a[0] = id;
        a[3] = value;
        a[5..11].copy_from_slice(&raw.to_le_bytes()[..6]);
    }

    #[test]
    fn reads_sata_smart_data() {
        // A Samsung 870 EVO: wear leveling (177) is the life left.
        let mut data = vec![0u8; 512];
        attr(&mut data, 0, 9, 99, 4210);
        attr(&mut data, 1, 177, 97, 12);
        attr(&mut data, 2, 190, 64, 36);
        attr(&mut data, 3, 241, 99, 2_000_000_000);
        attr(&mut data, 4, 5, 100, 0);
        let mut thresholds = vec![0u8; 512];
        thresholds[2] = 177;
        thresholds[3] = 0;
        let mut d = DiskHealth { model: "Samsung SSD 870 EVO 1TB".into(), ..Default::default() };
        read_ata_smart(&data, &thresholds, &mut d);
        assert_eq!(d.power_on_hours, Some(4210));
        assert_eq!(d.life_left, Some(97));
        assert_eq!(d.temp, Some(36.0));
        assert_eq!(d.written, Some(1_024_000_000_000));
        assert_eq!(d.health, "good");
        // A reallocated sector makes it a warning.
        attr(&mut data, 4, 5, 100, 3);
        read_ata_smart(&data, &thresholds, &mut d);
        assert_eq!(d.health, "warning");
    }

    #[test]
    fn crucial_life_and_writes() {
        let mut data = vec![0u8; 512];
        attr(&mut data, 0, 202, 94, 6);
        attr(&mut data, 1, 246, 100, 1000);
        attr(&mut data, 2, 194, 100, 0x0028_0016_0029);
        let mut d = DiskHealth::default();
        read_ata_smart(&data, &[], &mut d);
        assert_eq!(d.life_left, Some(94));
        assert_eq!(d.written, Some(512_000));
        assert_eq!(d.temp, Some(41.0));
    }

    #[test]
    fn reads_an_nvme_health_log() {
        let mut log = vec![0u8; 512];
        log[1..3].copy_from_slice(&(273u16 + 41).to_le_bytes());
        log[5] = 7; // 7 % used
        log[48..56].copy_from_slice(&1000u64.to_le_bytes());
        log[128..136].copy_from_slice(&4321u64.to_le_bytes());
        let mut d = DiskHealth::default();
        read_nvme_health(&log, &mut d);
        assert_eq!(d.temp.map(|t| t.round()), Some(41.0));
        assert_eq!(d.life_left, Some(93));
        assert_eq!(d.health, "good");
        assert_eq!(d.power_on_hours, Some(4321));
        assert_eq!(d.written, Some(512_000_000));
        log[0] = 1;
        read_nvme_health(&log, &mut d);
        assert_eq!(d.health, "warning");
    }
}
