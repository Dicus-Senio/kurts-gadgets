//! Network: speeds from the interface counters (GetIfTable2, 64-bit, physical
//! adapters only so a VPN tunnel isn't counted twice), the primary adapter and
//! its IP (GetAdaptersAddresses), Wi-Fi name and signal (WLAN API), firewall
//! state (COM), and the external IP (HTTPS, background thread).

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::Instant;

use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, HANDLE, NO_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
    GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, GetIfTable2, IP_ADAPTER_ADDRESSES_LH,
    MIB_IF_TABLE2,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::NetworkManagement::WiFi::{
    WLAN_CONNECTION_ATTRIBUTES, WLAN_INTERFACE_INFO_LIST, WLAN_INTF_OPCODE,
    WLAN_OPCODE_VALUE_TYPE, wlan_interface_state_connected, wlan_intf_opcode_current_connection,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{GUID, s, w};
use windows::Win32::NetworkManagement::WindowsFirewall::{
    INetFwPolicy2, NET_FW_PROFILE_TYPE2, NetFwPolicy2,
};
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR, SOCKADDR_IN};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};

use crate::util::log;

const IF_TYPE_ETHERNET: u32 = 6;
const IF_TYPE_LOOPBACK: u32 = 24;
const IF_TYPE_WIFI: u32 = 71;

/// The Wi-Fi API, loaded only if wlanapi.dll exists. Windows Server doesn't have it
/// unless the Wireless LAN feature is installed, and a normal (static) import would
/// stop the whole strip from starting there.
struct WlanApi {
    open: unsafe extern "system" fn(u32, *const c_void, *mut u32, *mut HANDLE) -> u32,
    enum_ifaces: unsafe extern "system" fn(HANDLE, *const c_void, *mut *mut WLAN_INTERFACE_INFO_LIST) -> u32,
    query: unsafe extern "system" fn(
        HANDLE,
        *const GUID,
        WLAN_INTF_OPCODE,
        *const c_void,
        *mut u32,
        *mut *mut c_void,
        *mut WLAN_OPCODE_VALUE_TYPE,
    ) -> u32,
    free: unsafe extern "system" fn(*const c_void),
}

fn wlan_api() -> Option<&'static WlanApi> {
    static API: OnceLock<Option<WlanApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let Ok(m) = LoadLibraryExW(w!("wlanapi.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
            log("Wi-Fi API not present on this PC (no wlanapi.dll): Wi-Fi details off");
            return None;
        };
        let open = GetProcAddress(m, s!("WlanOpenHandle"))?;
        let enum_ifaces = GetProcAddress(m, s!("WlanEnumInterfaces"))?;
        let query = GetProcAddress(m, s!("WlanQueryInterface"))?;
        let free = GetProcAddress(m, s!("WlanFreeMemory"))?;
        Some(WlanApi {
            open: std::mem::transmute(open),
            enum_ifaces: std::mem::transmute(enum_ifaces),
            query: std::mem::transmute(query),
            free: std::mem::transmute(free),
        })
    })
    .as_ref()
}

#[derive(Default, Clone)]
pub struct NetInfo {
    pub connected: bool,
    pub wifi: bool,
    /// Windows' name for the connection ("Ethernet", "Wi-Fi").
    pub adapter: String,
    /// The hardware, cleaned up ("Intel Ethernet Controller (3) I225-LM").
    pub model: String,
    pub ssid: Option<String>,
    pub signal: Option<u32>,
    pub link_mbps: Option<u64>,
    pub lan_ip: Option<String>,
    pub vpn: bool,
    pub firewall: Option<(bool, &'static str)>,
    /// Shown when hovering the Network panel (2026-11-21).
    pub mac: Option<String>,
    pub gateway: Option<String>,
    pub dns: Vec<String>,
}

pub struct Net {
    prev: HashMap<u64, (u64, u64)>,
    prev_t: Instant,
    hw: HashSet<u64>,
    link: HashMap<u64, u64>,
    /// Bytes per second over the last sample.
    pub down: f64,
    pub up: f64,
    pub info: NetInfo,
    wlan: Option<HANDLE>,
    wlan_logged: bool,
    fw: Option<INetFwPolicy2>,
}

impl Net {
    pub fn new() -> Self {
        let mut n = Net {
            prev: HashMap::new(),
            prev_t: Instant::now(),
            hw: HashSet::new(),
            link: HashMap::new(),
            down: 0.0,
            up: 0.0,
            info: NetInfo::default(),
            wlan: None,
            wlan_logged: false,
            fw: None,
        };
        n.sample_speeds();
        n.refresh_info();
        n.refresh_firewall();
        n
    }

    /// Updates down/up speeds. Returns the bytes (down, up) moved since the last call.
    pub fn sample_speeds(&mut self) -> (u64, u64) {
        unsafe {
            let mut t: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
            if GetIfTable2(&mut t) != NO_ERROR || t.is_null() {
                return (0, 0);
            }
            let rows = std::slice::from_raw_parts((*t).Table.as_ptr(), (*t).NumEntries as usize);
            let now = Instant::now();
            let dt = now.duration_since(self.prev_t).as_secs_f64();
            let mut cur = HashMap::new();
            let mut hw = HashSet::new();
            let (mut din, mut dout) = (0u64, 0u64);
            for r in rows {
                let flags = r.InterfaceAndOperStatusFlags._bitfield;
                let hardware = flags & 0x01 != 0;
                let filter = flags & 0x02 != 0;
                if !hardware || filter || (r.Type != IF_TYPE_ETHERNET && r.Type != IF_TYPE_WIFI) {
                    continue;
                }
                let luid = r.InterfaceLuid.Value;
                hw.insert(luid);
                self.link.insert(luid, r.TransmitLinkSpeed);
                if r.OperStatus != IfOperStatusUp {
                    continue;
                }
                cur.insert(luid, (r.InOctets, r.OutOctets));
                // Only adapters seen last time too, so plugging one in never spikes.
                if let Some(&(pi, po)) = self.prev.get(&luid) {
                    din += r.InOctets.saturating_sub(pi);
                    dout += r.OutOctets.saturating_sub(po);
                }
            }
            FreeMibTable(t as *const c_void);
            if dt > 0.2 {
                self.down = din as f64 / dt;
                self.up = dout as f64 / dt;
            }
            self.prev = cur;
            self.prev_t = now;
            self.hw = hw;
            (din, dout)
        }
    }

    /// Primary adapter, LAN IP, VPN, Wi-Fi. Cheap enough for every 10 s.
    pub fn refresh_info(&mut self) {
        let mut info = NetInfo { firewall: self.info.firewall, ..Default::default() };
        unsafe {
            // DNS servers included since 2026-11-21 (the hover details show them).
            let flags = GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST;
            let mut size: u32 = 16 * 1024;
            let mut buf: Vec<u64> = Vec::new();
            let mut ret;
            let mut tries = 0;
            loop {
                buf.resize((size as usize + 7) / 8, 0);
                ret = GetAdaptersAddresses(
                    AF_INET.0 as u32,
                    flags,
                    None,
                    Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                    &mut size,
                );
                tries += 1;
                if ret == ERROR_BUFFER_OVERFLOW.0 && tries < 4 {
                    continue;
                }
                break;
            }
            if ret == 0 {
                let mut best: Option<(u32, *const IP_ADAPTER_ADDRESSES_LH)> = None;
                let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
                while !p.is_null() {
                    let a = &*p;
                    let up = a.OperStatus == IfOperStatusUp;
                    let has_gw = !a.FirstGatewayAddress.is_null();
                    let hw = self.hw.contains(&a.Luid.Value);
                    if up && has_gw && hw && best.map_or(true, |(m, _)| a.Ipv4Metric < m) {
                        best = Some((a.Ipv4Metric, p));
                    }
                    // A virtual adapter with its own default gateway = a VPN tunnel
                    // (GlobalProtect here). Hyper-V switches don't count.
                    if up && has_gw && !hw && a.IfType != IF_TYPE_LOOPBACK {
                        let d = a.Description.to_string().unwrap_or_default();
                        if !d.contains("Hyper-V") {
                            info.vpn = true;
                        }
                    }
                    p = a.Next;
                }
                if let Some((_, p)) = best {
                    let a = &*p;
                    info.connected = true;
                    info.wifi = a.IfType == IF_TYPE_WIFI;
                    info.adapter = a.FriendlyName.to_string().unwrap_or_default();
                    info.model = a
                        .Description
                        .to_string()
                        .unwrap_or_default()
                        .replace("(R)", "")
                        .replace("(TM)", "")
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    info.lan_ip = first_ipv4(a);
                    info.link_mbps = self.link.get(&a.Luid.Value).map(|b| b / 1_000_000);
                    let n = (a.PhysicalAddressLength as usize).min(8);
                    if n > 0 {
                        info.mac = Some(
                            a.PhysicalAddress[..n].iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join("-"),
                        );
                    }
                    if !a.FirstGatewayAddress.is_null() {
                        info.gateway = sockaddr_v4((*a.FirstGatewayAddress).Address.lpSockaddr);
                    }
                    let mut d = a.FirstDnsServerAddress;
                    while !d.is_null() {
                        if let Some(ip) = sockaddr_v4((*d).Address.lpSockaddr) {
                            info.dns.push(ip);
                        }
                        d = (*d).Next;
                    }
                }
            }
        }
        if info.wifi {
            let (ssid, signal) = self.wifi();
            info.ssid = ssid;
            info.signal = signal;
        }
        self.info = info;
    }

    fn wifi(&mut self) -> (Option<String>, Option<u32>) {
        let Some(api) = wlan_api() else {
            return (None, None);
        };
        unsafe {
            if self.wlan.is_none() {
                let mut ver = 0u32;
                let mut h = HANDLE::default();
                if (api.open)(2, std::ptr::null(), &mut ver, &mut h) != 0 {
                    return (None, None);
                }
                self.wlan = Some(h);
            }
            let h = self.wlan.unwrap();
            let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
            if (api.enum_ifaces)(h, std::ptr::null(), &mut list) != 0 || list.is_null() {
                return (None, None);
            }
            let items = std::slice::from_raw_parts(
                (*list).InterfaceInfo.as_ptr(),
                (*list).dwNumberOfItems as usize,
            );
            let mut out = (None, None);
            for it in items {
                if it.isState != wlan_interface_state_connected {
                    continue;
                }
                let mut size = 0u32;
                let mut data: *mut c_void = std::ptr::null_mut();
                let r = (api.query)(
                    h,
                    &it.InterfaceGuid,
                    wlan_intf_opcode_current_connection,
                    std::ptr::null(),
                    &mut size,
                    &mut data,
                    std::ptr::null_mut(),
                );
                if r == 0 && !data.is_null() {
                    let at = &*(data as *const WLAN_CONNECTION_ATTRIBUTES);
                    let s = &at.wlanAssociationAttributes.dot11Ssid;
                    let len = (s.uSSIDLength as usize).min(32);
                    let ssid = String::from_utf8_lossy(&s.ucSSID[..len]).to_string();
                    out = (
                        if ssid.is_empty() { None } else { Some(ssid) },
                        Some(at.wlanAssociationAttributes.wlanSignalQuality),
                    );
                    (api.free)(data);
                } else if !self.wlan_logged {
                    // Windows 11 24H2+ hides the Wi-Fi name from apps unless location access is on.
                    log(&format!("Wi-Fi details unavailable (WlanQueryInterface error {r})"));
                    self.wlan_logged = true;
                }
                break;
            }
            (api.free)(list as *const c_void);
            out
        }
    }

    pub fn refresh_firewall(&mut self) {
        unsafe {
            if self.fw.is_none() {
                self.fw = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER).ok();
            }
            let Some(fw) = &self.fw else {
                self.info.firewall = None;
                return;
            };
            let Ok(types) = fw.CurrentProfileTypes() else {
                self.info.firewall = None;
                return;
            };
            let (bit, name) = if types & 1 != 0 {
                (1, "Domain")
            } else if types & 2 != 0 {
                (2, "Private")
            } else {
                (4, "Public")
            };
            self.info.firewall = fw
                .get_FirewallEnabled(NET_FW_PROFILE_TYPE2(bit))
                .ok()
                .map(|v| (v.0 != 0, name));
        }
    }
}

/// "192.168.1.1" from an IPv4 socket address (None for anything else).
unsafe fn sockaddr_v4(sa: *const SOCKADDR) -> Option<String> {
    unsafe {
        if sa.is_null() || (*sa).sa_family != AF_INET {
            return None;
        }
        let b = (*(sa as *const SOCKADDR_IN)).sin_addr.S_un.S_addr.to_ne_bytes();
        Some(format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]))
    }
}

unsafe fn first_ipv4(a: &IP_ADAPTER_ADDRESSES_LH) -> Option<String> {
    unsafe {
        let mut u = a.FirstUnicastAddress;
        while !u.is_null() {
            let sa = (*u).Address.lpSockaddr;
            if !sa.is_null() && (*sa).sa_family == AF_INET {
                let sin = sa as *const SOCKADDR_IN;
                let b = (*sin).sin_addr.S_un.S_addr.to_ne_bytes();
                return Some(format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]));
            }
            u = (*u).Next;
        }
        None
    }
}

// ---------------------------------------------------------------------------
// External IP: https://api.ipify.org (free, no key), on a background thread.
// ---------------------------------------------------------------------------

pub static EXT_IP: Mutex<Option<String>> = Mutex::new(None);
pub static EXT_IP_GEN: AtomicU64 = AtomicU64::new(0);
static EXT_IP_BUSY: AtomicBool = AtomicBool::new(false);

pub fn ext_ip_busy() -> bool {
    EXT_IP_BUSY.load(SeqCst)
}

pub fn request_ext_ip() {
    if EXT_IP_BUSY.swap(true, SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        let ip = match crate::http::get("api.ipify.org", "/", "text/plain") {
            Ok(s) => {
                let s = s.trim().to_string();
                let looks_ok = !s.is_empty()
                    && s.len() <= 45
                    && s.chars().all(|c| c.is_ascii_hexdigit() || c == '.' || c == ':');
                if looks_ok { s } else { "unavailable".to_string() }
            }
            Err(e) => {
                log(&format!("external IP lookup failed: {e}"));
                "unavailable".to_string()
            }
        };
        *EXT_IP.lock().unwrap() = Some(ip);
        EXT_IP_GEN.fetch_add(1, SeqCst);
        EXT_IP_BUSY.store(false, SeqCst);
        crate::post_data();
    });
}
