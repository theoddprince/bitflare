//! How Bitflare was installed, and uninstalling it from the About dialog.
//!
//! The Windows installer records its ProductCode under `HKLM\SOFTWARE\Bitflare`. When it is
//! there, "Uninstall Bitflare" runs the standard Windows uninstaller (`msiexec /x`) and the
//! app closes so its files can be removed. Portable copies and source builds have no entry,
//! and the button is hidden.

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;

    /// HKEY_LOCAL_MACHINE, a predefined handle (sign-extended on 64-bit).
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002_u32 as i32 as isize;
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;
    /// Read the 64-bit registry view, where the x64 installer writes.
    const RRF_SUBKEY_WOW6464KEY: u32 = 0x0001_0000;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(key: isize, subkey: *const u16, value: *const u16, flags: u32, kind: *mut u32, data: *mut c_void, size: *mut u32) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    pub fn product_code() -> Option<String> {
        let (key, name) = (wide(r"SOFTWARE\Bitflare"), wide("ProductCode"));
        let mut buf = [0u16; 64];
        let mut size = (buf.len() * 2) as u32;
        let r = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut c_void,
                &mut size,
            )
        };
        if r != 0 {
            return None;
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let code = String::from_utf16_lossy(&buf[..n]);
        // A ProductCode looks like {8-4-4-4-12 hex digits}.
        (code.len() == 38 && code.starts_with('{') && code.ends_with('}')).then_some(code)
    }

    pub fn start_uninstall(code: &str) -> std::io::Result<()> {
        let system = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
        std::process::Command::new(system.join("System32").join("msiexec.exe")).args(["/x", code]).spawn().map(|_| ())
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn product_code() -> Option<String> {
        None
    }

    pub fn start_uninstall(_code: &str) -> std::io::Result<()> {
        Err(std::io::Error::other("uninstalling from the app is only available on Windows"))
    }
}

pub use imp::{product_code, start_uninstall};

/// Opens a web page in the default browser.
pub fn open_url(url: &str) {
    #[cfg(windows)]
    let r = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(url).spawn();
    let _ = r;
}
