//! System samplers, all straight Windows calls (no WMI): per-core CPU, memory,
//! page file, clock speed, CPU name, the process list (Top Five), and drive
//! activity + free space.

use std::collections::HashMap;
use std::ffi::c_void;
use std::time::Instant;

use windows::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SYSTEM_INFORMATION_CLASS, SystemProcessInformation,
    SystemProcessorPerformanceInformation,
};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{DISK_PERFORMANCE, IOCTL_DISK_PERFORMANCE};
use windows::Win32::System::Power::{
    CallNtPowerInformation, GetSystemPowerStatus, PROCESSOR_POWER_INFORMATION, ProcessorInformation,
    SYSTEM_POWER_STATUS,
};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::SystemInformation::{
    GetSystemInfo, GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO,
};
use windows::Win32::System::WindowsProgramming::SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION;
use windows::core::{PCWSTR, w};

use crate::util::wide;

/// NtQuerySystemInformation class for page files (not in the public headers' enum).
const SYSTEM_PAGE_FILE_INFORMATION: SYSTEM_INFORMATION_CLASS = SYSTEM_INFORMATION_CLASS(18);
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
const DRIVE_FIXED: u32 = 3;

fn system_info() -> SYSTEM_INFO {
    let mut si = SYSTEM_INFO::default();
    unsafe { GetSystemInfo(&mut si) };
    si
}

pub fn logical_cpus() -> usize {
    (system_info().dwNumberOfProcessors as usize).max(1)
}

fn rd_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn rd_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}
fn rd_i64(b: &[u8], off: usize) -> i64 {
    i64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}
fn rd_usize(b: &[u8], off: usize) -> usize {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap()) as usize
}

// ---------------------------------------------------------------------------
// CPU: per-core busy from idle/kernel/user time deltas.
// ---------------------------------------------------------------------------

type Sppi = SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION;

pub struct Cpu {
    pub n: usize,
    prev: Vec<Sppi>,
}

impl Cpu {
    pub fn new() -> Self {
        let n = logical_cpus();
        Cpu { n, prev: Self::read(n) }
    }

    fn read(n: usize) -> Vec<Sppi> {
        let mut v = vec![Sppi::default(); n];
        let mut ret = 0u32;
        let st = unsafe {
            NtQuerySystemInformation(
                SystemProcessorPerformanceInformation,
                v.as_mut_ptr() as *mut c_void,
                (n * size_of::<Sppi>()) as u32,
                &mut ret,
            )
        };
        if st.0 < 0 { Vec::new() } else { v }
    }

    /// Busy fraction (0..1) per logical core since the last call.
    pub fn sample(&mut self) -> Vec<f32> {
        let cur = Self::read(self.n);
        if cur.is_empty() || self.prev.len() != cur.len() {
            self.prev = cur;
            return vec![0.0; self.n];
        }
        let out = cur
            .iter()
            .zip(&self.prev)
            .map(|(c, p)| {
                let idle = c.IdleTime - p.IdleTime;
                // KernelTime includes idle time.
                let total = (c.KernelTime - p.KernelTime) + (c.UserTime - p.UserTime);
                if total <= 0 {
                    0.0
                } else {
                    ((total - idle) as f64 / total as f64).clamp(0.0, 1.0) as f32
                }
            })
            .collect();
        self.prev = cur;
        out
    }
}

/// (total, available) physical memory in bytes.
pub fn memory() -> (u64, u64) {
    let mut m = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    match unsafe { GlobalMemoryStatusEx(&mut m) } {
        Ok(()) => (m.ullTotalPhys, m.ullAvailPhys),
        Err(_) => (0, 0),
    }
}

/// (total, in use) page-file bytes, summed over all page files. Real page-file
/// usage, not commit charge.
pub fn pagefile() -> (u64, u64) {
    let page = system_info().dwPageSize as u64;
    let mut buf = vec![0u8; 4096];
    let mut ret = 0u32;
    let st = unsafe {
        NtQuerySystemInformation(
            SYSTEM_PAGE_FILE_INFORMATION,
            buf.as_mut_ptr() as *mut c_void,
            buf.len() as u32,
            &mut ret,
        )
    };
    if st.0 < 0 || ret == 0 {
        return (0, 0);
    }
    // SYSTEM_PAGEFILE_INFORMATION: NextEntryOffset u32, TotalSize u32 (pages),
    // TotalInUse u32, PeakUsage u32, PageFileName UNICODE_STRING.
    let (mut total, mut used, mut off) = (0u64, 0u64, 0usize);
    while off + 16 <= buf.len() {
        let next = rd_u32(&buf, off) as usize;
        total += rd_u32(&buf, off + 4) as u64 * page;
        used += rd_u32(&buf, off + 8) as u64 * page;
        if next == 0 {
            break;
        }
        off += next;
    }
    (total, used)
}

/// (average current MHz, max MHz) across logical cores.
pub fn clock_mhz(n: usize) -> (u32, u32) {
    let mut v = vec![PROCESSOR_POWER_INFORMATION::default(); n];
    let st = unsafe {
        CallNtPowerInformation(
            ProcessorInformation,
            None,
            0,
            Some(v.as_mut_ptr() as *mut c_void),
            (n * size_of::<PROCESSOR_POWER_INFORMATION>()) as u32,
        )
    };
    if st.0 < 0 {
        return (0, 0);
    }
    let cur = v.iter().map(|p| p.CurrentMhz as u64).sum::<u64>() / n.max(1) as u64;
    let max = v.iter().map(|p| p.MaxMhz).max().unwrap_or(0);
    (cur as u32, max)
}

/// CPU name with the brand clutter removed: "Ryzen 9 PRO 8945HS", "Xeon E-2314".
/// The CPU's full name as Windows has it ("AMD Ryzen 9 PRO 8945HS w/ Radeon 780M Graphics").
pub fn cpu_name_full() -> String {
    let mut buf = [0u16; 256];
    let mut len = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"),
            w!("ProcessorNameString"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut len),
        )
    };
    if r.0 != 0 {
        return "CPU".into();
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

pub fn cpu_name() -> String {
    let mut buf = [0u16; 256];
    let mut len = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"),
            w!("ProcessorNameString"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut len),
        )
    };
    if r.0 != 0 {
        return "CPU".into();
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let raw = String::from_utf16_lossy(&buf[..end]);
    let raw = raw.split(" w/ ").next().unwrap_or("");
    let raw = raw.split(" @ ").next().unwrap_or("");
    let cleaned = raw.replace("(R)", "").replace("(TM)", "").replace("(tm)", "");
    let words: Vec<&str> = cleaned
        .split_whitespace()
        .filter(|w| !matches!(*w, "AMD" | "Intel" | "Processor" | "CPU"))
        .collect();
    if words.is_empty() { "CPU".into() } else { words.join(" ") }
}

// ---------------------------------------------------------------------------
// Processes (Top Five): one NtQuerySystemInformation snapshot, CPU-time deltas.
// ---------------------------------------------------------------------------

pub struct Procs {
    prev: HashMap<(usize, i64), i64>,
    prev_t: Option<Instant>,
    buf: Vec<u8>,
    ncpu: usize,
}

impl Procs {
    pub fn new() -> Self {
        Procs { prev: HashMap::new(), prev_t: None, buf: vec![0; 512 * 1024], ncpu: logical_cpus() }
    }

    /// Every process with its share of the whole machine's CPU (0..100) since the last
    /// call, its private memory and its handle count. `have_cpu` is false on the first
    /// call (no earlier snapshot to measure CPU against). (2026-11-21: was "top n by CPU";
    /// Top Five can now rank by Memory or Handles too.)
    pub fn sample_all(&mut self) -> (Vec<ProcRow>, bool) {
        loop {
            let mut ret = 0u32;
            let st = unsafe {
                NtQuerySystemInformation(
                    SystemProcessInformation,
                    self.buf.as_mut_ptr() as *mut c_void,
                    self.buf.len() as u32,
                    &mut ret,
                )
            };
            if st.0 == STATUS_INFO_LENGTH_MISMATCH {
                self.buf.resize(ret as usize + 64 * 1024, 0);
                continue;
            }
            if st.0 < 0 {
                return (Vec::new(), false);
            }
            break;
        }
        let now = Instant::now();
        let elapsed_100ns = self.prev_t.map(|t| now.duration_since(t).as_nanos() as f64 / 100.0).filter(|e| *e > 0.0);

        // SYSTEM_PROCESS_INFORMATION (x64): NextEntryOffset u32 @0, WorkingSetPrivateSize
        // i64 @8 (Task Manager's "Memory"), CreateTime i64 @32, UserTime i64 @40,
        // KernelTime i64 @48, ImageName UNICODE_STRING @56 (Length u16, Buffer ptr @64),
        // UniqueProcessId @80, HandleCount u32 @96.
        let base = self.buf.as_ptr() as usize;
        let mut cur = HashMap::with_capacity(self.prev.len() + 16);
        let mut rows: Vec<ProcRow> = Vec::new();
        let mut off = 0usize;
        while off + 104 <= self.buf.len() {
            let b = &self.buf;
            let next = rd_u32(b, off) as usize;
            let create = rd_i64(b, off + 32);
            let cpu = rd_i64(b, off + 40) + rd_i64(b, off + 48);
            let pid = rd_usize(b, off + 80);
            if pid != 0 {
                let key = (pid, create);
                let d = self.prev.get(&key).map_or(0, |&p| (cpu - p).max(0));
                let name_len = rd_u16(b, off + 56) as usize / 2;
                let name_ptr = rd_usize(b, off + 64);
                let name = if name_ptr >= base && name_ptr + name_len * 2 <= base + b.len() {
                    let s = name_ptr - base;
                    let units: Vec<u16> = (0..name_len).map(|i| rd_u16(b, s + i * 2)).collect();
                    String::from_utf16_lossy(&units)
                } else {
                    format!("pid {pid}")
                };
                let cpu_pct = elapsed_100ns.map_or(0.0, |el| (d as f64 / (el * self.ncpu as f64) * 100.0).min(100.0) as f32);
                rows.push(ProcRow {
                    name: name.strip_suffix(".exe").unwrap_or(&name).to_string(),
                    pid,
                    cpu: cpu_pct,
                    mem: rd_i64(b, off + 8).max(0) as u64,
                    handles: rd_u32(b, off + 96),
                });
                cur.insert(key, cpu);
            }
            if next == 0 {
                break;
            }
            off += next;
        }
        self.prev = cur;
        self.prev_t = Some(now);
        (rows, elapsed_100ns.is_some())
    }
}

/// One process in a Top Five snapshot.
#[derive(Clone)]
pub struct ProcRow {
    pub name: String,
    pub pid: usize,
    /// Share of the whole machine's CPU since the last snapshot, 0..100.
    pub cpu: f32,
    /// Private working set in bytes (Task Manager's "Memory" column).
    pub mem: u64,
    pub handles: u32,
}

/// Seconds since Windows started (2026-11-21, for the CPU panel's "Up 3d 4h": the
/// OneDrive handle leak that slowed the HP only clears on a restart).
pub fn uptime_secs() -> u64 {
    unsafe { GetTickCount64() / 1000 }
}

/// The laptop battery, or None on a machine without one (a desktop or server).
#[derive(Clone, Copy, PartialEq)]
pub struct Battery {
    pub pct: Option<u8>,
    pub on_ac: bool,
    pub charging: bool,
    /// Seconds of charge left on battery power (Windows' estimate), if known.
    pub secs_left: Option<u32>,
    pub saver: bool,
}

pub fn battery() -> Option<Battery> {
    let mut s = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut s) }.ok()?;
    // BatteryFlag: 128 = no system battery, 255 = unknown status.
    if s.BatteryFlag & 128 != 0 || s.BatteryFlag == 255 {
        return None;
    }
    Some(Battery {
        pct: (s.BatteryLifePercent <= 100).then_some(s.BatteryLifePercent),
        on_ac: s.ACLineStatus == 1,
        charging: s.BatteryFlag & 8 != 0,
        secs_left: (s.BatteryLifeTime != u32::MAX).then_some(s.BatteryLifeTime),
        saver: s.SystemStatusFlag == 1,
    })
}

// ---------------------------------------------------------------------------
// Drives: activity = "% disk time" = time spent servicing reads + writes / elapsed
// (the measure the old Drive Activity gadget used), plus free space.
// 2026-11-20: switched from 1 - idle/elapsed. On this NVMe drive a 724 MB/s write
// showed only 20% idle-based (a 2 px sliver on the chart) vs 49% disk time; Task
// Manager's physical-disk "Active time" said 54%.
// ---------------------------------------------------------------------------

pub struct Drive {
    pub letter: char,
    /// Volume name ("Windows", "Data"), may be empty. Shown when hovering a drive.
    pub label: String,
    prev: Option<(i64, i64)>,
    pub perf_ok: bool,
    pub busy: Option<f32>,
    pub free: u64,
    pub total: u64,
}

pub struct Disks {
    pub drives: Vec<Drive>,
}

pub fn fixed_drive_letters() -> Vec<char> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26u32)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| (b'A' + i as u8) as char)
        .filter(|c| {
            let root = wide(&format!("{c}:\\"));
            unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_FIXED }
        })
        .collect()
}

impl Disks {
    pub fn new() -> Self {
        let mut d = Disks {
            drives: fixed_drive_letters()
                .into_iter()
                .map(|letter| Drive { letter, label: volume_label(letter), prev: None, perf_ok: false, busy: None, free: 0, total: 0 })
                .collect(),
        };
        d.refresh_space();
        d.sample();
        d
    }

    /// Re-check which fixed drives exist. Returns true if the list changed.
    pub fn rescan(&mut self) -> bool {
        let letters = fixed_drive_letters();
        if letters == self.drives.iter().map(|d| d.letter).collect::<Vec<_>>() {
            return false;
        }
        *self = Disks::new();
        true
    }

    pub fn sample(&mut self) {
        for d in &mut self.drives {
            let perf = volume_perf(d.letter);
            d.perf_ok = perf.is_some();
            match perf {
                Some((io_time, query)) => {
                    if let Some((pi, pq)) = d.prev {
                        let dq = query - pq;
                        if dq > 0 {
                            d.busy = Some(((io_time - pi) as f64 / dq as f64).clamp(0.0, 1.0) as f32);
                        }
                    }
                    d.prev = Some((io_time, query));
                }
                None => d.busy = None,
            }
        }
    }

    pub fn refresh_space(&mut self) {
        for d in &mut self.drives {
            let root = wide(&format!("{}:\\", d.letter));
            let (mut avail, mut total) = (0u64, 0u64);
            if unsafe { GetDiskFreeSpaceExW(PCWSTR(root.as_ptr()), Some(&mut avail), Some(&mut total), None) }
                .is_ok()
            {
                d.free = avail;
                d.total = total;
            }
        }
    }
}

fn volume_label(letter: char) -> String {
    let root = wide(&format!("{letter}:\\"));
    let mut name = [0u16; 64];
    let ok = unsafe { GetVolumeInformationW(PCWSTR(root.as_ptr()), Some(&mut name), None, None, None, None) }.is_ok();
    if !ok {
        return String::new();
    }
    let n = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    String::from_utf16_lossy(&name[..n])
}

/// (ReadTime + WriteTime, QueryTime) for a volume via IOCTL_DISK_PERFORMANCE, in
/// 100 ns units. The handle is opened with no access rights and closed straight
/// away, so it never blocks volume operations (tested: a reopened handle reads the
/// same counters as a kept-open one).
fn volume_perf(letter: char) -> Option<(i64, i64)> {
    let path = wide(&format!("\\\\.\\{letter}:"));
    unsafe {
        let h = CreateFileW(
            PCWSTR(path.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
        .ok()?;
        let mut dp = DISK_PERFORMANCE::default();
        let mut ret = 0u32;
        let r = DeviceIoControl(
            h,
            IOCTL_DISK_PERFORMANCE,
            None,
            0,
            Some(&mut dp as *mut DISK_PERFORMANCE as *mut c_void),
            size_of::<DISK_PERFORMANCE>() as u32,
            Some(&mut ret),
            None,
        );
        let _ = CloseHandle(h);
        r.ok()?;
        Some((dp.ReadTime + dp.WriteTime, dp.QueryTime))
    }
}
