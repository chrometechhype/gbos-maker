//! Raw Windows plumbing: enumerate removable USB drives, map them to \\.\PhysicalDriveN,
//! and stream an image file straight onto the device. All IOCTL constants are spelled out
//! as raw values so no bulky crate features are needed.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

pub struct DriveInfo {
    pub device: String,
    pub letter: String,
    pub label: String,
    pub size_bytes: u64,
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Volume label of a drive root like "E:\\", or None if the drive has no volume.
pub fn volume_label(root: &str) -> Option<String> {
    let root_w: Vec<u16> = OsStr::new(root).encode_wide().chain(std::iter::once(0)).collect();
    let mut label_buf = [0u16; 256];
    let ok = unsafe {
        GetVolumeInformationW(
            root_w.as_ptr(),
            label_buf.as_mut_ptr(),
            label_buf.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        None
    } else {
        Some(from_wide(&label_buf))
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLogicalDrives() -> u32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn GetVolumeInformationW(
        root: *const u16,
        name: *mut u16,
        name_len: u32,
        serial: *mut u32,
        max_comp: *mut u32,
        flags: *mut u32,
        fs: *mut u16,
        fs_len: u32,
    ) -> i32;
    fn DeviceIoControl(
        h: isize,
        code: u32,
        in_buf: *mut u8,
        in_size: u32,
        out_buf: *mut u8,
        out_size: u32,
        returned: *mut u32,
        overlapped: isize,
    ) -> i32;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: isize,
        disposition: u32,
        flags: u32,
        template: isize,
    ) -> isize;
    fn CloseHandle(h: isize) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn IsUserAnAdmin() -> i32;
}

const INVALID_HANDLE: isize = -1;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
const OPEN_EXISTING: u32 = 3;
const DRIVE_REMOVABLE: u32 = 2;

// CTL_CODE(FileDeviceDisk=7, 0x14, METHOD_BUFFERED=0, FILE_ANY_ACCESS=0)
const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;
// CTL_CODE(FileDeviceDisk=7, 0x0A, METHOD_BUFFERED=0, FILE_READ_ACCESS=1)
const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D_1080;
// CTL_CODE(FileDeviceFileSystem=9, 0x06, METHOD_BUFFERED=0, FILE_ANY_ACCESS=0)
const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
// CTL_CODE(FileDeviceFileSystem=9, 0x08, METHOD_BUFFERED=0, FILE_ANY_ACCESS=0)
const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;

fn open_raw(path: &str, access: u32) -> Result<File, std::io::Error> {
    OpenOptions::new()
        .read(access & GENERIC_READ != 0)
        .write(access & GENERIC_WRITE != 0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)
}

fn ioctl_disk_number(handle: &File) -> Option<u32> {
    let mut out = [0u8; 12]; // STORAGE_DEVICE_NUMBER { DeviceType, DeviceNumber, PartitionNumber }
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle() as isize,
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            std::ptr::null_mut(),
            0,
            out.as_mut_ptr(),
            out.len() as u32,
            &mut returned,
            0,
        )
    };
    if ok == 0 {
        None
    } else {
        Some(u32::from_le_bytes(out[4..8].try_into().ok()?))
    }
}

fn ioctl_disk_length(handle: &File) -> Option<u64> {
    let mut out = [0u8; 8]; // LARGE_INTEGER
    let mut returned: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle() as isize,
            IOCTL_DISK_GET_LENGTH_INFO,
            std::ptr::null_mut(),
            0,
            out.as_mut_ptr(),
            out.len() as u32,
            &mut returned,
            0,
        )
    };
    if ok == 0 {
        None
    } else {
        Some(u64::from_le_bytes(out.try_into().ok()?))
    }
}

fn lock_and_dismount(handle: &File) -> bool {
    let mut returned: u32 = 0;
    let locked = unsafe {
        DeviceIoControl(
            handle.as_raw_handle() as isize,
            FSCTL_LOCK_VOLUME,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            0,
        ) != 0
    };
    unsafe {
        DeviceIoControl(
            handle.as_raw_handle() as isize,
            FSCTL_DISMOUNT_VOLUME,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            0,
        );
    }
    locked
}

/// Letters of every logical drive that lives on the given physical disk.
fn letters_on_disk(physical_number: u32) -> Vec<String> {
    let mask = unsafe { GetLogicalDrives() };
    let mut found = Vec::new();
    for i in 0..26 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = format!("{}:", (b'A' + i) as char);
        let root = wide(&format!("\\\\.\\{}", letter));
        if let Ok(vol) = open_raw(&String::from_utf16_lossy(&root), GENERIC_READ) {
            if ioctl_disk_number(&vol) == Some(physical_number) {
                found.push(letter);
            }
        }
    }
    found
}

pub fn list_removable_drives() -> Result<Vec<DriveInfo>, std::io::Error> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = format!("{}:", (b'A' + i) as char);
        let root = wide(&format!("{}\\", letter));
        if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_REMOVABLE {
            continue;
        }
        let vol = match open_raw(&format!(r"\\.\{}", letter), GENERIC_READ) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let number = match ioctl_disk_number(&vol) {
            Some(n) => n,
            None => continue,
        };
        // Volume size works without elevation; the raw disk open below is admin-only, so it is
        // best effort — the drive is still shown, just with the volume size as the fallback.
        let vol_size = ioctl_disk_length(&vol);
        drop(vol);

        let phys = format!("\\\\.\\PhysicalDrive{}", number);
        let phys_w = wide(&phys);
        let handle = unsafe {
            CreateFileW(
                phys_w.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                0,
                OPEN_EXISTING,
                0,
                0,
            )
        };
        let size = if handle == INVALID_HANDLE {
            vol_size
        } else {
            unsafe {
                let mut out = [0u8; 8];
                let mut returned: u32 = 0;
                let ok = DeviceIoControl(
                    handle,
                    IOCTL_DISK_GET_LENGTH_INFO,
                    std::ptr::null_mut(),
                    0,
                    out.as_mut_ptr(),
                    8,
                    &mut returned,
                    0,
                );
                CloseHandle(handle);
                if ok == 0 {
                    vol_size
                } else {
                    Some(u64::from_le_bytes(out.try_into().unwrap()))
                }
            }
        };
        let Some(size_bytes) = size else { continue };

        let mut name_buf = [0u16; 128];
        let label = unsafe {
            if GetVolumeInformationW(
                root.as_ptr(),
                name_buf.as_mut_ptr(),
                name_buf.len() as u32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            ) != 0
            {
                from_wide(&name_buf)
            } else {
                String::new()
            }
        };

        out.push(DriveInfo {
            device: phys,
            letter,
            label: if label.is_empty() { "USB-накопитель".into() } else { label },
            size_bytes,
        });
    }
    Ok(out)
}

pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

/// Step-by-step trace of the enumeration for the debug probe binary.
pub fn probe_drives() -> Vec<String> {
    let mut log = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    log.push(format!("logical drive mask = {mask:#010x}"));
    for i in 0..26 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = format!("{}:", (b'A' + i) as char);
        let dtype = unsafe { GetDriveTypeW(wide(&format!("{}\\", letter)).as_ptr()) };
        log.push(format!(
            "{letter} drive_type={dtype}{}",
            if dtype == DRIVE_REMOVABLE { " (removable)" } else { "" }
        ));
        if dtype != DRIVE_REMOVABLE {
            continue;
        }
        let vol_path = format!("\\\\.\\{letter}");
        match open_raw(&vol_path, GENERIC_READ) {
            Ok(vol) => {
                log.push(format!("  open {vol_path}: OK"));
                log.push(format!("  device_number = {:?}", ioctl_disk_number(&vol)));
                log.push(format!("  volume_length = {:?}", ioctl_disk_length(&vol)));
                drop(vol);
            }
            Err(e) => log.push(format!("  open {vol_path}: FAIL {e}")),
        }
    }
    match list_removable_drives() {
        Ok(drives) => {
            log.push(format!("list_removable_drives: {} item(s)", drives.len()));
            for d in drives {
                log.push(format!(
                    "RESULT: {} {} {} {}",
                    d.letter, d.label, d.device, d.size_bytes
                ));
            }
        }
        Err(e) => log.push(format!("list_removable_drives: ERR {e}")),
    }
    log
}

/// Relaunch the current exe elevated (UAC prompt) and return to the caller, which should exit.
pub fn elevate(exe: &Path) -> Result<(), String> {
    let exe = exe.as_os_str().to_string_lossy().replace('"', "");
    use std::os::windows::process::CommandExt;
    let status = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            &format!("Start-Process -FilePath '{}' -Verb RunAs", exe),
        ])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .status()
        .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err("Пользователь отменил запрос прав администратора".into())
    }
}

pub fn write_image_to_drive<F>(
    device: &str,
    image_path: &str,
    report_every: u64,
    mut progress: F,
) -> Result<(), String>
where
    F: FnMut(u64, u64),
{
    if !is_admin() {
        return Err("Нужны права администратора для записи на диск".into());
    }
    let image = File::open(image_path).map_err(|e| format!("Не удалось открыть образ: {}", e))?;
    let total = image.metadata().map_err(|e| e.to_string())?.len();

    let mut disk = open_raw(device, GENERIC_READ | GENERIC_WRITE)
        .map_err(|e| format!("Не удалось открыть {} (нужны права администратора): {}", device, e))?;
    let disk_size = ioctl_disk_length(&disk).ok_or("Не удалось определить размер диска")?;
    if total > disk_size {
        return Err(format!(
            "Образ ({:.1} ГБ) больше флешки ({:.1} ГБ)",
            total as f64 / 1e9,
            disk_size as f64 / 1e9
        ));
    }

    // Kick every mounted volume off the disk so Windows does not hold sectors busy.
    // Retries matter: Explorer or antivirus can grab the volume right back.
    let kick_volumes = |letters: &[String]| {
        for letter in letters {
            let vol_path = format!(r"\\.\{}", letter);
            for _ in 0..5 {
                if let Ok(vol) = open_raw(&vol_path, GENERIC_READ | GENERIC_WRITE) {
                    if lock_and_dismount(&vol) {
                        break;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    };
    let disk_letters = device
        .rsplit("PhysicalDrive")
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .map(letters_on_disk)
        .unwrap_or_default();
    kick_volumes(&disk_letters);

    const CHUNK: usize = 4 * 1024 * 1024;
    let mut buffer = vec![0u8; CHUNK];
    let mut reader = image.take(total);
    let mut written: u64 = 0;
    let mut next_report: u64 = report_every;

    loop {
        let n = reader
            .read(&mut buffer)
            .map_err(|e| format!("Ошибка чтения образа на смещении {}: {}", written, e))?;
        if n == 0 {
            break;
        }
        // A stuck Explorer/AV handle can deny access mid-stream: re-kick the
        // volumes and retry the chunk a few times before giving up.
        let mut attempt = 0;
        loop {
            attempt += 1;
            match disk.write_all(&buffer[..n]) {
                Ok(()) => break,
                Err(_e) if attempt < 4 => {
                    kick_volumes(&disk_letters);
                    std::thread::sleep(std::time::Duration::from_millis(400 * attempt as u64));
                }
                Err(e) => {
                    return Err(format!(
                        "Ошибка записи на смещении {} ({:.0} МБ): {}",
                        written,
                        written as f64 / 1e6,
                        e
                    ));
                }
            }
        }
        written += n as u64;
        if written >= next_report {
            next_report += report_every;
            progress(written, total);
        }
    }
    disk.flush().map_err(|e| e.to_string())?;
    disk.sync_all().map_err(|e| e.to_string())?;
    progress(total, total);
    Ok(())
}
