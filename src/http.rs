//! Minimal HTTPS GET over WinHTTP (built into Windows, so there is no TLS
//! library to ship). Used only from background threads.

use std::ffi::c_void;

use windows::Win32::Foundation::GetLastError;
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetTimeouts,
};
use windows::core::{PCWSTR, w};

use crate::util::wide;

/// Generic user agent: no names or project details go to outside services.
/// (The National Weather Service API requires some User-Agent.)
const USER_AGENT: PCWSTR = w!("desktop-gauge-strip/0.1");

struct Handle(*mut c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// GET https://{host}{path}; returns the body on HTTP 200.
pub fn get(host: &str, path: &str, accept: &str) -> Result<String, String> {
    unsafe {
        let session = Handle(WinHttpOpen(
            USER_AGENT,
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        if session.0.is_null() {
            return Err(format!("WinHttpOpen failed ({})", GetLastError().0));
        }
        let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 10_000, 15_000);

        let host_w = wide(host);
        let conn = Handle(WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), 443, 0));
        if conn.0.is_null() {
            return Err(format!("connect to {host} failed ({})", GetLastError().0));
        }

        let path_w = wide(path);
        let req = Handle(WinHttpOpenRequest(
            conn.0,
            w!("GET"),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if req.0.is_null() {
            return Err(format!("open request to {host} failed ({})", GetLastError().0));
        }

        let header: Vec<u16> = format!("Accept: {accept}").encode_utf16().collect();
        let _ = WinHttpAddRequestHeaders(req.0, &header, WINHTTP_ADDREQ_FLAG_ADD);

        WinHttpSendRequest(req.0, None, None, 0, 0, 0).map_err(|e| format!("send to {host}: {e}"))?;
        WinHttpReceiveResponse(req.0, std::ptr::null_mut())
            .map_err(|e| format!("no response from {host}: {e}"))?;

        let mut code: u32 = 0;
        let mut len: u32 = 4;
        let mut index: u32 = 0;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut code as *mut u32 as *mut c_void),
            &mut len,
            &mut index,
        )
        .map_err(|e| format!("status from {host}: {e}"))?;

        let mut body: Vec<u8> = Vec::new();
        loop {
            let mut avail = 0u32;
            WinHttpQueryDataAvailable(req.0, &mut avail).map_err(|e| format!("read from {host}: {e}"))?;
            if avail == 0 {
                break;
            }
            let start = body.len();
            body.resize(start + avail as usize, 0);
            let mut read = 0u32;
            WinHttpReadData(req.0, body[start..].as_mut_ptr() as *mut c_void, avail, &mut read)
                .map_err(|e| format!("read from {host}: {e}"))?;
            body.truncate(start + read as usize);
            if body.len() > 4 * 1024 * 1024 {
                return Err(format!("response from {host} too large"));
            }
        }
        if code != 200 {
            return Err(format!("{host}{path}: HTTP {code}"));
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    }
}
