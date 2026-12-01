//! Win32 for the launcher: the global hotkey, the clipboard, the
//! one-resident-per-session lock, and the light/dark theme. The only `unsafe`
//! code in this crate.

use std::ffi::c_void;
use std::ptr::{copy_nonoverlapping, null, null_mut};
use std::sync::mpsc;

use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HANDLE, POINT, SIZE,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDIBits, GetObjectW, HBITMAP,
};
use windows_sys::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_QUERY_CONTENT_LENGTH,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest,
};
use windows_sys::Win32::Security::Cryptography::{BCRYPT_SHA256_ALG_HANDLE, BCryptHash};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey,
    RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, RegSetKeyValueW,
};
use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_AppsFolder, KF_FLAG_DEFAULT, SHCreateItemInKnownFolder, SIIGBF_BIGGERSIZEOK,
    SIIGBF_ICONONLY, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, FindWindowW, GetCursorPos, GetForegroundWindow,
    GetMessageW, HWND_BROADCAST, HWND_TOPMOST, IsWindowVisible, MSG, PostMessageW,
    PostThreadMessageW, RegisterWindowMessageW, SMTO_ABORTIFHUNG, SW_HIDE, SW_SHOWNORMAL,
    SWP_SHOWWINDOW, SendMessageTimeoutW, SetForegroundWindow, SetWindowPos, ShowWindow, WM_HOTKEY,
    WM_QUIT, WM_SETTINGCHANGE,
};
use windows_sys::core::{GUID, HRESULT};

const PERSONALIZE: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

/// `IShellItemImageFactory`: the shell's own icon for any item, Store apps
/// included. windows-sys has no COM wrappers, so its vtable is spelled out.
const IID_ISHELL_ITEM_IMAGE_FACTORY: GUID = GUID::from_u128(0xbcc18b79_ba16_442f_80c4_8a59c30c463b);

#[repr(C)]
struct ImageFactoryVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    get_image: unsafe extern "system" fn(
        this: *mut c_void,
        size: SIZE,
        flags: i32,
        bitmap: *mut HBITMAP,
    ) -> HRESULT,
}

/// Opens `url` in the default browser.
pub fn open_url(url: &str) -> bool {
    let (verb, url) = (wide("open"), wide(url));
    // SAFETY: NUL-terminated strings; ShellExecuteW returns a value above 32
    // on success.
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            url.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    result as isize > 32
}

/// Starts `exe` elevated, with `params` as its command line, through the
/// UAC prompt. False when it did not start, including when the user said no.
pub fn run_as_admin(exe: &std::path::Path, params: &str, dir: &std::path::Path) -> bool {
    let verb = wide("runas");
    let exe = wide(&exe.to_string_lossy());
    let params = wide(params);
    let dir = wide(&dir.to_string_lossy());
    // SAFETY: NUL-terminated strings; ShellExecuteW returns a value above 32
    // on success.
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            exe.as_ptr(),
            params.as_ptr(),
            dir.as_ptr(),
            SW_SHOWNORMAL,
        )
    };
    result as isize > 32
}

/// The installed WSL distributions, by name, as `wsl -l` lists them.
pub fn wsl_distros() -> Vec<String> {
    const LXSS: &str = r"Software\Microsoft\Windows\CurrentVersion\Lxss";
    let path = wide(LXSS);
    let mut key: HKEY = null_mut();
    // SAFETY: `path` is NUL-terminated and `key` receives an open handle,
    // closed below.
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_READ, &mut key) }
        != ERROR_SUCCESS
    {
        return Vec::new();
    }
    let value = wide("DistributionName");
    let mut names = Vec::new();
    for index in 0.. {
        let mut sub = [0u16; 256];
        let mut len = sub.len() as u32;
        // SAFETY: `sub` holds `len` characters; the other outputs are unused.
        let status = unsafe {
            RegEnumKeyExW(
                key,
                index,
                sub.as_mut_ptr(),
                &mut len,
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            break;
        }
        let mut data = [0u16; 256];
        let mut size = (data.len() * 2) as u32;
        // SAFETY: `sub` was NUL-terminated by RegEnumKeyExW; `data` holds
        // `size` bytes and RRF_RT_REG_SZ NUL-terminates what it writes.
        let status = unsafe {
            RegGetValueW(
                key,
                sub.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                null_mut(),
                data.as_mut_ptr().cast::<c_void>(),
                &mut size,
            )
        };
        if status == ERROR_SUCCESS {
            let end = data.iter().position(|&c| c == 0).unwrap_or(data.len());
            let name = String::from_utf16_lossy(&data[..end]);
            // Docker Desktop's distros are its own machinery, not shells.
            if !name.is_empty() && !name.starts_with("docker-desktop") {
                names.push(name);
            }
        }
    }
    // SAFETY: `key` was opened above and is closed once.
    unsafe { RegCloseKey(key) };
    names
}

/// Hides the window of class `class` when it is in front; otherwise moves it
/// to `rect` (x, y, width, height), shows it, and brings it forward. False
/// when there is no such window.
pub fn toggle_window(class: &str, (x, y, w, h): (i32, i32, i32, i32)) -> bool {
    let class = wide(class);
    // SAFETY: `class` is NUL-terminated; every call takes the window handle
    // FindWindowW returned, which a stale handle only makes fail.
    unsafe {
        let hwnd = FindWindowW(class.as_ptr(), null());
        if hwnd.is_null() {
            return false;
        }
        if IsWindowVisible(hwnd) != 0 && GetForegroundWindow() == hwnd {
            ShowWindow(hwnd, SW_HIDE);
        } else {
            SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_SHOWWINDOW);
            SetForegroundWindow(hwnd);
        }
    }
    true
}

/// Lets a process this one starts take the foreground, as a hotkey press
/// lets this one.
pub fn allow_foreground() {
    // SAFETY: no preconditions.
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
}

/// Prepares the calling thread for [`app_icon`]. Call once per thread.
pub fn init_com() {
    // SAFETY: plain initialization; a second call on the same thread only
    // returns S_FALSE.
    unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
}

/// The Start menu icon of an app, `size` pixels square, as the shell draws it.
/// Takes a few to tens of milliseconds: call it on a background thread that
/// called [`init_com`].
pub fn app_icon(id: &str, size: u32) -> Option<Icon> {
    let id = wide(id);
    let mut factory: *mut c_void = null_mut();
    // SAFETY: `id` is NUL-terminated and `factory` receives the requested
    // interface, released below.
    let hr = unsafe {
        SHCreateItemInKnownFolder(
            &FOLDERID_AppsFolder,
            KF_FLAG_DEFAULT as u32,
            id.as_ptr(),
            &IID_ISHELL_ITEM_IMAGE_FACTORY,
            &mut factory,
        )
    };
    if hr < 0 || factory.is_null() {
        return None;
    }
    // SAFETY: a COM object's first field points at its vtable, which for this
    // interface starts with the layout above.
    let vtbl = unsafe { &**(factory as *mut *const ImageFactoryVtbl) };
    let mut bitmap: HBITMAP = null_mut();
    let side = size as i32;
    // SAFETY: `factory` is live; `bitmap` receives an HBITMAP we delete.
    let hr = unsafe {
        (vtbl.get_image)(
            factory,
            SIZE { cx: side, cy: side },
            SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK,
            &mut bitmap,
        )
    };
    // SAFETY: balances the reference SHCreateItemInKnownFolder handed out.
    unsafe { (vtbl.release)(factory) };
    if hr < 0 || bitmap.is_null() {
        return None;
    }
    let icon = bitmap_pixels(bitmap);
    // SAFETY: the bitmap is ours and no longer used.
    unsafe { DeleteObject(bitmap) };
    icon
}

/// Reads a 32-bit shell bitmap as premultiplied `0xAARRGGBB`, top row first.
fn bitmap_pixels(bitmap: HBITMAP) -> Option<Icon> {
    // SAFETY: BITMAP and BITMAPINFO are plain data; GetObjectW and GetDIBits
    // write at most their sizes, and `pixels` holds width * height u32s.
    unsafe {
        let mut info: BITMAP = std::mem::zeroed();
        if GetObjectW(
            bitmap,
            size_of::<BITMAP>() as i32,
            (&mut info as *mut BITMAP).cast(),
        ) == 0
        {
            return None;
        }
        let (width, height) = (info.bmWidth, info.bmHeight.abs());
        if width <= 0 || height <= 0 || width > 256 || height > 256 {
            return None;
        }
        let mut header: BITMAPINFO = std::mem::zeroed();
        header.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        header.bmiHeader.biWidth = width;
        header.bmiHeader.biHeight = -height; // top-down rows
        header.bmiHeader.biPlanes = 1;
        header.bmiHeader.biBitCount = 32;
        header.bmiHeader.biCompression = BI_RGB;
        let mut pixels = vec![0u32; (width * height) as usize];
        let dc = CreateCompatibleDC(null_mut());
        let rows = GetDIBits(
            dc,
            bitmap,
            0,
            height as u32,
            pixels.as_mut_ptr().cast(),
            &mut header,
            DIB_RGB_COLORS,
        );
        DeleteDC(dc);
        (rows == height).then_some(Icon {
            width: width as u32,
            height: height as u32,
            pixels,
        })
    }
}

/// Whether apps use the light theme. `None` when Windows has no setting yet.
pub fn light_theme() -> Option<bool> {
    let (key, value) = (wide(PERSONALIZE), wide("AppsUseLightTheme"));
    let mut data = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: the strings are NUL-terminated and `data` holds the DWORD
    // RRF_RT_REG_DWORD restricts the read to.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut data as *mut u32).cast::<c_void>(),
            &mut size,
        )
    };
    (status == ERROR_SUCCESS).then_some(data != 0)
}

/// Sets both the apps' and the system's (taskbar, Start) theme, the way the
/// Settings app does, then tells every window so they repaint without a
/// sign-out. Blocks for up to a few hundred ms on unresponsive windows: call
/// it off the UI thread.
pub fn set_light_theme(light: bool) -> bool {
    let key = wide(PERSONALIZE);
    let data = u32::from(light);
    let mut ok = true;
    for name in ["AppsUseLightTheme", "SystemUsesLightTheme"] {
        let name = wide(name);
        // SAFETY: NUL-terminated strings and a 4-byte DWORD, as REG_DWORD needs.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_DWORD,
                (&data as *const u32).cast::<c_void>(),
                size_of::<u32>() as u32,
            )
        };
        ok &= status == ERROR_SUCCESS;
    }
    let area = wide("ImmersiveColorSet");
    // SAFETY: `area` outlives the call; SMTO_ABORTIFHUNG keeps a hung window
    // from stalling the broadcast past its timeout.
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            area.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            200,
            null_mut(),
        );
    }
    ok
}

use crate::{Hotkey, Icon};

const CF_UNICODETEXT: u32 = 13;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Registers `hotkey` for the whole session and calls `on_press` from a
/// dedicated thread on every press. Fails when another app already owns it.
///
/// The hotkey belongs to the thread that registered it and arrives as a
/// thread message, which winit's loop would drop, so it gets its own loop.
pub fn listen(
    hotkey: Hotkey,
    on_press: impl Fn() + Send + 'static,
) -> Result<HotkeyListener, String> {
    let (registered, result) = mpsc::channel();
    std::thread::Builder::new()
        .name("hotkey".into())
        .spawn(move || {
            // SAFETY: a null window binds the hotkey to this thread's queue.
            let ok = unsafe {
                RegisterHotKey(null_mut(), 1, hotkey.modifiers | MOD_NOREPEAT, hotkey.key)
            };
            // SAFETY: no preconditions.
            let thread = unsafe { GetCurrentThreadId() };
            let _ = registered.send((ok != 0).then_some(thread));
            if ok == 0 {
                return;
            }
            // SAFETY: MSG is plain data; GetMessageW fills it.
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            // SAFETY: `msg` is valid for writes; a null window reads this
            // thread's messages, which is where WM_HOTKEY arrives.
            while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
                if msg.message == WM_HOTKEY {
                    on_press();
                }
            }
            // SAFETY: releases the registration this thread made.
            unsafe { UnregisterHotKey(null_mut(), 1) };
        })
        .map_err(|e| e.to_string())?;
    match result.recv() {
        Ok(Some(thread)) => Ok(HotkeyListener { thread }),
        _ => Err(format!("{hotkey} is already used by another app")),
    }
}

/// A registered hotkey. Dropping it ends its thread and frees the keys, so a
/// changed hotkey can be registered while the resident keeps running.
pub struct HotkeyListener {
    thread: u32,
}

impl Drop for HotkeyListener {
    fn drop(&mut self) {
        // SAFETY: WM_QUIT ends the listener's GetMessageW loop.
        unsafe { PostThreadMessageW(self.thread, WM_QUIT, 0, 0) };
    }
}

/// The resident's hidden tray window, which terminals find by class.
/// Development builds use their own, so a debug terminal talks to a debug
/// resident and never to an installed one.
const TRAY_CLASS: &str = if cfg!(debug_assertions) {
    "AeonTrayDev"
} else {
    "AeonTray"
};

/// The message a terminal sends the resident; the command travels in wParam.
const RESIDENT_COMMAND: &str = "AeonResidentCommand";

/// Sends `command` to the running resident. `false` when none runs.
pub fn send_to_resident(command: crate::ResidentCommand) -> bool {
    let (class, message) = (wide(TRAY_CLASS), wide(RESIDENT_COMMAND));
    // SAFETY: NUL-terminated strings; posting to a window that vanished in
    // between only fails.
    unsafe {
        let window = FindWindowW(class.as_ptr(), null());
        !window.is_null()
            && PostMessageW(
                window,
                RegisterWindowMessageW(message.as_ptr()),
                command as usize,
                0,
            ) != 0
    }
}

/// Tells a running resident to re-read config.toml.
pub fn notify_settings_changed() {
    send_to_resident(crate::ResidentCommand::SettingsChanged);
}

/// Marks the `WM_COPYDATA` a terminal sends the resident to show a
/// notification, so no other copied data is mistaken for one.
const NOTIFY_DATA: usize = 0xAE01;

/// Shows a Windows notification from the resident's icon: the terminal has
/// no icon of its own. `false` when no resident runs.
pub fn notify_through_resident(title: &str, text: &str) -> bool {
    let class = wide(TRAY_CLASS);
    let payload: Vec<u16> = title
        .encode_utf16()
        .chain(Some(0))
        .chain(text.encode_utf16())
        .collect();
    let data = windows_sys::Win32::System::DataExchange::COPYDATASTRUCT {
        dwData: NOTIFY_DATA,
        cbData: (payload.len() * 2) as u32,
        lpData: payload.as_ptr() as *mut c_void,
    };
    // SAFETY: `data` and `payload` outlive the synchronous send; a hung
    // resident makes the call return at once instead of blocking.
    unsafe {
        let window = FindWindowW(class.as_ptr(), null());
        if window.is_null() {
            return false;
        }
        let mut result = 0;
        SendMessageTimeoutW(
            window,
            windows_sys::Win32::UI::WindowsAndMessaging::WM_COPYDATA,
            0,
            &data as *const _ as isize,
            SMTO_ABORTIFHUNG,
            500,
            &mut result,
        ) != 0
    }
}

/// GETs an https `url`, following redirects, through the system proxy, and
/// returns the HTTP status. Only a 200's body is read: `on_chunk` receives
/// it piece by piece and `on_progress(done, total)` reports bytes, `total`
/// being the length when the server gives it. Blocks: call it on a
/// background thread.
pub fn http_get(
    url: &str,
    mut on_chunk: impl FnMut(&[u8]) -> Result<(), String>,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<u32, String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("not an https URL: {url}"))?;
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let path = if path.is_empty() { "/" } else { path };

    /// Closes a WinHTTP handle on every path out.
    struct Handle(*mut c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: a handle WinHTTP returned, closed once.
                unsafe { WinHttpCloseHandle(self.0) };
            }
        }
    }
    let fail = |what: &str| format!("{what} failed (error {})", std::io::Error::last_os_error());

    let agent = wide(&format!("Aeon/{}", env!("CARGO_PKG_VERSION")));
    let (host, path, get) = (wide(host), wide(path), wide("GET"));
    // SAFETY: every string is NUL-terminated and outlives the calls; handles
    // are checked before use and closed by `Handle`.
    unsafe {
        let session = Handle(WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        ));
        if session.0.is_null() {
            return Err(fail("WinHttpOpen"));
        }
        let connection = Handle(WinHttpConnect(session.0, host.as_ptr(), 443, 0));
        if connection.0.is_null() {
            return Err(fail("connecting"));
        }
        let request = Handle(WinHttpOpenRequest(
            connection.0,
            get.as_ptr(),
            path.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ));
        if request.0.is_null() {
            return Err(fail("opening the request"));
        }
        if WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) == 0
            || WinHttpReceiveResponse(request.0, null_mut()) == 0
        {
            return Err(fail("the request"));
        }
        let number = |info: u32| {
            let mut value = 0u32;
            let mut size = size_of::<u32>() as u32;
            let ok = WinHttpQueryHeaders(
                request.0,
                info | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&mut value as *mut u32).cast(),
                &mut size,
                null_mut(),
            );
            (ok != 0).then_some(value)
        };
        let status = number(WINHTTP_QUERY_STATUS_CODE).unwrap_or(0);
        if status != 200 {
            return Ok(status);
        }
        let total = number(WINHTTP_QUERY_CONTENT_LENGTH).map(u64::from);
        let mut buf = vec![0u8; 64 * 1024];
        let mut done = 0u64;
        loop {
            let mut read = 0u32;
            if WinHttpReadData(
                request.0,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut read,
            ) == 0
            {
                return Err(fail("reading"));
            }
            if read == 0 {
                return Ok(status);
            }
            on_chunk(&buf[..read as usize])?;
            done += u64::from(read);
            on_progress(done, total);
        }
    }
}

/// Lowercase hex SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> Result<String, String> {
    let mut digest = [0u8; 32];
    // SAFETY: the pseudo-handle needs no setup; input and output buffers are
    // valid for the lengths given.
    let status = unsafe {
        BCryptHash(
            BCRYPT_SHA256_ALG_HANDLE,
            null(),
            0,
            data.as_ptr(),
            data.len() as u32,
            digest.as_mut_ptr(),
            digest.len() as u32,
        )
    };
    if status < 0 {
        return Err(format!("hashing failed (status {status:#x})"));
    }
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// Returns `false` when another process already holds `name`. The lock lasts
/// until this process exits.
pub fn single_instance(name: &str) -> bool {
    let name = wide(name);
    // SAFETY: `name` is NUL-terminated. The handle is deliberately leaked so
    // the mutex lives as long as the process.
    unsafe {
        let handle: HANDLE = CreateMutexW(null(), 0, name.as_ptr());
        !handle.is_null() && GetLastError() != ERROR_ALREADY_EXISTS
    }
}

/// The mouse position in physical screen pixels, to open on the monitor
/// the user is working on.
pub fn cursor_position() -> Option<(i32, i32)> {
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: `point` is valid for writes.
    (unsafe { GetCursorPos(&mut point) } != 0).then_some((point.x, point.y))
}

/// Puts `text` on the clipboard. `owner` must be a window of this process:
/// with no owner, Windows makes `SetClipboardData` fail.
pub fn set_clipboard(owner: isize, text: &str) -> bool {
    let text = wide(text);
    let bytes = text.len() * 2;
    // SAFETY: the clipboard is opened and closed on every path. Ownership of
    // the global allocation passes to the clipboard on success.
    unsafe {
        if OpenClipboard(owner as _) == 0 {
            return false;
        }
        let mut ok = false;
        if EmptyClipboard() != 0 {
            let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
            let target = GlobalLock(memory);
            if !target.is_null() {
                copy_nonoverlapping(text.as_ptr().cast::<u8>(), target.cast(), bytes);
                GlobalUnlock(memory);
                ok = !SetClipboardData(CF_UNICODETEXT, memory).is_null();
            }
        }
        CloseClipboard();
        ok
    }
}

pub fn get_clipboard() -> Option<String> {
    // SAFETY: as above; the clipboard owns the data, which is only read while
    // locked and before the clipboard closes.
    unsafe {
        if OpenClipboard(null_mut()) == 0 {
            return None;
        }
        let mut text = None;
        let memory = GetClipboardData(CF_UNICODETEXT);
        if !memory.is_null() {
            let data = GlobalLock(memory).cast::<u16>();
            if !data.is_null() {
                let mut len = 0;
                while *data.add(len) != 0 {
                    len += 1;
                }
                text = Some(String::from_utf16_lossy(std::slice::from_raw_parts(
                    data, len,
                )));
                GlobalUnlock(memory);
            }
        }
        CloseClipboard();
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_hotkey_can_be_registered_again() {
        // An unusual combination, so the test never fights a real app for it.
        let hotkey: Hotkey = "Ctrl+Alt+Shift+F19".parse().unwrap();
        let first = listen(hotkey, || {}).expect("first registration");
        assert!(listen(hotkey, || {}).is_err(), "a hotkey has one owner");
        drop(first);
        // The listener thread unregisters asynchronously after WM_QUIT.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match listen(hotkey, || {}) {
                Ok(_) => break,
                Err(e) if std::time::Instant::now() > deadline => panic!("{e}"),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
    }

    #[test]
    fn sha256_matches_the_standard_vector() {
        assert_eq!(
            sha256(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn second_holder_of_a_lock_is_refused() {
        let name = format!("Local\\aeon-test-{}", std::process::id());
        assert!(single_instance(&name));
        assert!(!single_instance(&name));
    }
}

/// The resident's icon in the notification area ("hidden icons"), with its
/// click and menu, on a thread of its own: like the hotkey, its messages go
/// to a window winit does not know about.
mod tray {
    use std::cell::RefCell;
    use std::ptr::{null, null_mut};
    use std::sync::mpsc;

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
        DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, HICON, IMAGE_ICON,
        LR_DEFAULTCOLOR, LoadImageW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, RegisterClassW,
        RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON, SetForegroundWindow, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_LBUTTONUP, WM_NULL,
        WM_RBUTTONUP, WNDCLASSW,
    };

    use super::wide;
    use crate::TrayCommand;

    const CALLBACK: u32 = WM_APP + 1;
    const ICON_ID: u32 = 1;

    /// What the tray window procedure needs; it runs on the tray thread only.
    struct State {
        on_command: Box<dyn Fn(TrayCommand)>,
        /// Explorer broadcasts this after restarting; the icon must be re-added.
        taskbar_created: u32,
        /// Commands from terminals; see `send_to_resident`.
        command_message: u32,
        hwnd: HWND,
        icon: HICON,
        tooltip: String,
        launcher_label: String,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    /// Removes the icon when dropped, so it does not linger after Aeon exits.
    pub struct Tray {
        hwnd: usize,
    }

    impl Tray {
        /// Shows a notification from the icon, such as "Update ready".
        pub fn notify(&self, title: &str, text: &str) {
            balloon(self.hwnd as HWND, title, text);
        }
    }

    fn balloon(hwnd: HWND, title: &str, text: &str) {
        {
            let mut data = notify_data(hwnd, null_mut(), "");
            data.uFlags = NIF_INFO;
            data.dwInfoFlags = NIIF_INFO;
            for (slot, unit) in data
                .szInfoTitle
                .iter_mut()
                .zip(title.encode_utf16().take(63))
            {
                *slot = unit;
            }
            for (slot, unit) in data.szInfo.iter_mut().zip(text.encode_utf16().take(255)) {
                *slot = unit;
            }
            // SAFETY: modifies our own icon by window and id.
            unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
        }
    }

    impl Drop for Tray {
        fn drop(&mut self) {
            let data = notify_data(self.hwnd as HWND, null_mut(), "");
            // SAFETY: deleting by window and id; harmless if already gone.
            unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
        }
    }

    fn notify_data(hwnd: HWND, icon: HICON, tooltip: &str) -> NOTIFYICONDATAW {
        // SAFETY: NOTIFYICONDATAW is plain data; all-zero is its empty state.
        let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = ICON_ID;
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = CALLBACK;
        data.hIcon = icon;
        for (slot, unit) in data.szTip.iter_mut().zip(tooltip.encode_utf16().take(127)) {
            *slot = unit;
        }
        data
    }

    fn add_icon(state: &State) -> bool {
        let data = notify_data(state.hwnd, state.icon, &state.tooltip);
        // SAFETY: `data` is a complete NOTIFYICONDATAW for our window.
        unsafe { Shell_NotifyIconW(NIM_ADD, &data) != 0 }
    }

    /// Shows the icon and calls `on_command` from the tray thread when the
    /// user clicks it (`OpenLauncher`) or picks a menu item. `launcher_label`
    /// names the menu's first item, hotkey included.
    pub fn show(
        tooltip: &str,
        launcher_label: &str,
        on_command: impl Fn(TrayCommand) + Send + 'static,
    ) -> Result<Tray, String> {
        let (ready, result) = mpsc::channel();
        let (tooltip, launcher_label) = (tooltip.to_owned(), launcher_label.to_owned());
        std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || {
                let class = wide(super::TRAY_CLASS);
                let title = wide("Aeon");
                // SAFETY: a plain window class and a hidden top-level window
                // owned by this thread; the icon is the exe's resource 1.
                let (hwnd, icon) = unsafe {
                    let instance = GetModuleHandleW(null());
                    // SAFETY (zeroed): WNDCLASSW is plain data.
                    let mut wc: WNDCLASSW = std::mem::zeroed();
                    wc.lpfnWndProc = Some(window_proc);
                    wc.hInstance = instance;
                    wc.lpszClassName = class.as_ptr();
                    RegisterClassW(&wc);
                    let hwnd = CreateWindowExW(
                        0,
                        class.as_ptr(),
                        title.as_ptr(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        null_mut(),
                        null_mut(),
                        instance,
                        null(),
                    );
                    let icon = LoadImageW(
                        instance,
                        // MAKEINTRESOURCE(1): resource ids travel as pointer values.
                        std::ptr::without_provenance::<u16>(1),
                        IMAGE_ICON,
                        GetSystemMetrics(SM_CXSMICON),
                        GetSystemMetrics(SM_CYSMICON),
                        LR_DEFAULTCOLOR,
                    ) as HICON;
                    (hwnd, icon)
                };
                if hwnd.is_null() {
                    let _ = ready.send(Err("could not create the tray window".to_owned()));
                    return;
                }
                let taskbar_created = {
                    let name = wide("TaskbarCreated");
                    // SAFETY: NUL-terminated name.
                    unsafe { RegisterWindowMessageW(name.as_ptr()) }
                };
                let state = State {
                    on_command: Box::new(on_command),
                    taskbar_created,
                    command_message: {
                        let name = wide(super::RESIDENT_COMMAND);
                        // SAFETY: NUL-terminated name.
                        unsafe { RegisterWindowMessageW(name.as_ptr()) }
                    },
                    hwnd,
                    icon,
                    tooltip,
                    launcher_label,
                };
                let added = add_icon(&state);
                STATE.with(|s| *s.borrow_mut() = Some(state));
                let _ = ready.send(if added {
                    Ok(hwnd as usize)
                } else {
                    Err("the notification area refused the icon".to_owned())
                });
                // SAFETY: MSG is plain data; the loop pumps this thread's queue.
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                // SAFETY: `msg` is valid for writes; a null window reads every
                // message for this thread's windows.
                while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
                    // SAFETY: `msg` came from GetMessageW.
                    unsafe {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let hwnd = result
            .recv()
            .map_err(|_| "the tray thread stopped".to_owned())??;
        Ok(Tray { hwnd })
    }

    const MENU_LAUNCHER: usize = 1;
    const MENU_TERMINAL: usize = 2;
    const MENU_SETTINGS: usize = 3;
    const MENU_QUIT: usize = 4;

    /// Shows the context menu at the mouse and returns the picked command.
    fn menu(hwnd: HWND, launcher_label: &str) -> Option<TrayCommand> {
        let items = [
            (MENU_LAUNCHER, launcher_label),
            (MENU_TERMINAL, "New terminal"),
            (MENU_SETTINGS, "Open settings"),
            (0, ""),
            (MENU_QUIT, "Quit Aeon"),
        ];
        // SAFETY: the menu is created, shown and destroyed here; the strings
        // outlive AppendMenuW, which copies them.
        let picked = unsafe {
            let menu = CreatePopupMenu();
            for (id, label) in items {
                if id == 0 {
                    AppendMenuW(menu, MF_SEPARATOR, 0, null());
                } else {
                    let label = wide(label);
                    AppendMenuW(menu, MF_STRING, id, label.as_ptr());
                }
            }
            let mut point = POINT { x: 0, y: 0 };
            GetCursorPos(&mut point);
            // Without this the menu stays open when the user clicks elsewhere.
            SetForegroundWindow(hwnd);
            let picked = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                0,
                hwnd,
                null(),
            ) as usize;
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            picked
        };
        match picked {
            MENU_LAUNCHER => Some(TrayCommand::OpenLauncher),
            MENU_TERMINAL => Some(TrayCommand::NewTerminal),
            MENU_SETTINGS => Some(TrayCommand::OpenSettings),
            MENU_QUIT => Some(TrayCommand::Quit),
            _ => None,
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let handled = STATE.with(|cell| {
            let state = cell.borrow();
            let state = state.as_ref()?;
            if msg == CALLBACK {
                let command = match lparam as u32 {
                    WM_LBUTTONUP => Some(TrayCommand::OpenLauncher),
                    WM_RBUTTONUP => menu(hwnd, &state.launcher_label),
                    _ => None,
                };
                if let Some(command) = command {
                    (state.on_command)(command);
                }
                return Some(0);
            }
            if msg == state.taskbar_created {
                add_icon(state);
                return Some(0);
            }
            if msg == state.command_message {
                if let Some(command) = crate::ResidentCommand::from_code(wparam) {
                    (state.on_command)(command.tray_command());
                }
                return Some(0);
            }
            if msg == windows_sys::Win32::UI::WindowsAndMessaging::WM_COPYDATA {
                // SAFETY: for WM_COPYDATA, lParam points at a COPYDATASTRUCT
                // whose data stays valid for the duration of this call.
                let text = unsafe {
                    let data = &*(lparam
                        as *const windows_sys::Win32::System::DataExchange::COPYDATASTRUCT);
                    if data.dwData != super::NOTIFY_DATA || data.lpData.is_null() {
                        return None;
                    }
                    let units = std::slice::from_raw_parts(
                        data.lpData as *const u16,
                        data.cbData as usize / 2,
                    );
                    String::from_utf16_lossy(units)
                };
                let (title, body) = text.split_once('\0').unwrap_or((&text, ""));
                balloon(hwnd, title, body);
                return Some(1);
            }
            None
        });
        // SAFETY: default handling for everything this procedure ignores.
        handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
    }
}

pub use tray::{Tray, show as show_tray};

/// One screen: its monitor handle and its area without the taskbar.
struct Screen {
    monitor: windows_sys::Win32::Graphics::Gdi::HMONITOR,
    work: crate::screens::Rect,
    primary: bool,
}

/// The screens, left to right.
fn screens() -> Vec<Screen> {
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

    unsafe extern "system" fn add(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        list: LPARAM,
    ) -> windows_sys::core::BOOL {
        // SAFETY: MONITORINFO is plain data, for which all zeroes is valid.
        let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
        info.cbSize = size_of::<MONITORINFO>() as u32;
        // SAFETY: `list` is the Vec that `screens` passed below, alive for the
        // whole enumeration; `info` has its size set as the call requires.
        unsafe {
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                (*(list as *mut Vec<Screen>)).push(Screen {
                    monitor,
                    work: rect(info.rcWork),
                    primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
                });
            }
        }
        1
    }

    let mut list: Vec<Screen> = Vec::new();
    // SAFETY: the callback only runs during the call, while `list` is alive.
    unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(add),
            &mut list as *mut Vec<Screen> as LPARAM,
        );
    }
    list.sort_by_key(|s| (s.work.left, s.work.top));
    list
}

fn rect(r: windows_sys::Win32::Foundation::RECT) -> crate::screens::Rect {
    crate::screens::Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn win_rect(r: crate::screens::Rect) -> windows_sys::Win32::Foundation::RECT {
    windows_sys::Win32::Foundation::RECT {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

/// The windows a person would call open: visible top-level windows that are
/// not tool windows, not cloaked (hidden apps, other virtual desktops), and
/// not the desktop or the taskbar. Front first.
fn open_windows() -> Vec<windows_sys::Win32::Foundation::HWND> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GWL_EXSTYLE, GetClassNameW, GetWindowLongPtrW, WS_EX_APPWINDOW,
        WS_EX_TOOLWINDOW,
    };

    unsafe extern "system" fn add(hwnd: HWND, list: LPARAM) -> windows_sys::core::BOOL {
        // SAFETY: `hwnd` comes from EnumWindows; `list` is the Vec
        // `open_windows` passed, alive for the whole enumeration; the class
        // buffer's length is what GetClassNameW is told.
        unsafe {
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if ex & WS_EX_TOOLWINDOW != 0 && ex & WS_EX_APPWINDOW == 0 {
                return 1;
            }
            let mut cloaked = 0u32;
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED as u32,
                (&mut cloaked as *mut u32).cast(),
                size_of::<u32>() as u32,
            );
            if cloaked != 0 {
                return 1;
            }
            let mut class = [0u16; 64];
            let n = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
            let class = String::from_utf16_lossy(&class[..n.max(0) as usize]);
            if matches!(
                class.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return 1;
            }
            (*(list as *mut Vec<HWND>)).push(hwnd);
        }
        1
    }

    let mut list: Vec<HWND> = Vec::new();
    // SAFETY: the callback only runs during the call, while `list` is alive.
    unsafe { EnumWindows(Some(add), &mut list as *mut Vec<HWND> as LPARAM) };
    list
}

/// Moves every open window to the next screen (with two screens, they swap),
/// keeping its place and size relative to the screen: maximized windows stay
/// maximized and minimized ones restore on their new screen. Windows of
/// programs running as administrator cannot be moved from here and stay.
/// Returns how many windows moved. Call it off the UI thread: maximized and
/// minimized windows are moved with a call that waits on their program.
pub fn swap_screens() -> usize {
    use crate::screens::{Rect, map, next};
    use windows_sys::Win32::Graphics::Gdi::{
        MONITOR_DEFAULTTONEAREST, MonitorFromRect, MonitorFromWindow,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowPlacement, GetWindowRect, HWND_TOP, IsHungAppWindow, IsIconic, IsZoomed,
        SW_SHOWMAXIMIZED, SW_SHOWMINNOACTIVE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SWP_NOZORDER, SetWindowPlacement, WINDOWPLACEMENT,
    };

    let screens = screens();
    if screens.len() < 2 {
        return 0;
    }
    // A window's restore position is in workspace coordinates: relative to
    // the primary screen's area without the taskbar.
    let (dx, dy) = screens
        .iter()
        .find(|s| s.primary)
        .map_or((0, 0), |s| (s.work.left, s.work.top));
    let shift = |r: Rect, dx: i32, dy: i32| Rect {
        left: r.left + dx,
        top: r.top + dy,
        right: r.right + dx,
        bottom: r.bottom + dy,
    };

    let windows = open_windows();
    // SAFETY: no preconditions.
    let foreground = unsafe { GetForegroundWindow() };
    let mut moved = Vec::new();
    let mut raised = false;
    for &hwnd in &windows {
        // SAFETY: every call takes a window handle EnumWindows gave, which a
        // window closing meanwhile only makes fail. WINDOWPLACEMENT and RECT
        // are plain data, for which all zeroes is valid, and `placement` has
        // its length set as GetWindowPlacement requires.
        unsafe {
            if IsHungAppWindow(hwnd) != 0 {
                continue;
            }
            let mut placement: WINDOWPLACEMENT = std::mem::zeroed();
            placement.length = size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(hwnd, &mut placement) == 0 {
                continue;
            }
            let iconic = IsIconic(hwnd) != 0;
            let zoomed = IsZoomed(hwnd) != 0;
            let normal = shift(rect(placement.rcNormalPosition), dx, dy);
            let monitor = if iconic {
                MonitorFromRect(&win_rect(normal), MONITOR_DEFAULTTONEAREST)
            } else {
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
            };
            let Some(i) = screens.iter().position(|s| s.monitor == monitor) else {
                continue;
            };
            let (from, to) = (screens[i].work, screens[next(screens.len(), i)].work);
            let ok = if iconic || zoomed {
                // A maximized window stays where it is when only its restore
                // position changes: move its frame to the new screen first,
                // so that maximizing again keeps it there.
                let mut r = std::mem::zeroed();
                if zoomed && GetWindowRect(hwnd, &mut r) != 0 {
                    let r = map(rect(r), from, to);
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        r.left,
                        r.top,
                        r.width(),
                        r.height(),
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                placement.rcNormalPosition = win_rect(shift(map(normal, from, to), -dx, -dy));
                placement.showCmd = if iconic {
                    SW_SHOWMINNOACTIVE as u32
                } else {
                    SW_SHOWMAXIMIZED as u32
                };
                raised |= zoomed;
                SetWindowPlacement(hwnd, &placement) != 0
            } else {
                let mut r = std::mem::zeroed();
                if GetWindowRect(hwnd, &mut r) == 0 {
                    continue;
                }
                let r = map(rect(r), from, to);
                // Asynchronous: every window moves at once, and a slow
                // program cannot hold the others up.
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    r.left,
                    r.top,
                    r.width(),
                    r.height(),
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                ) != 0
            };
            if ok {
                moved.push(hwnd);
            }
        }
    }
    // Maximizing a window activates it and brings it forward: stack the
    // windows as they were, back to front, and give the focus back.
    if raised {
        for &hwnd in moved.iter().rev() {
            // SAFETY: as above.
            unsafe {
                SetWindowPos(
                    hwnd,
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        // SAFETY: a stale handle only makes the call fail.
        unsafe { SetForegroundWindow(foreground) };
    }
    moved.len()
}

/// The default speakers' volume control, through Core Audio. windows-sys has
/// no COM wrappers, so the three interfaces' vtables are spelled out, up to
/// the methods used.
const CLSID_MM_DEVICE_ENUMERATOR: GUID = GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
const IID_IMM_DEVICE_ENUMERATOR: GUID = GUID::from_u128(0xa95664d2_9614_4f35_a746_de8db63617e6);
const IID_IAUDIO_ENDPOINT_VOLUME: GUID = GUID::from_u128(0x5cdf2c82_841e_4546_9722_0cf74078229a);

#[repr(C)]
struct DeviceEnumeratorVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    enum_audio_endpoints: usize,
    get_default_audio_endpoint: unsafe extern "system" fn(
        this: *mut c_void,
        flow: i32,
        role: i32,
        device: *mut *mut c_void,
    ) -> HRESULT,
}

#[repr(C)]
struct DeviceVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    activate: unsafe extern "system" fn(
        this: *mut c_void,
        iid: *const GUID,
        context: u32,
        params: *const c_void,
        out: *mut *mut c_void,
    ) -> HRESULT,
}

#[repr(C)]
struct EndpointVolumeVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    register_control_change_notify: usize,
    unregister_control_change_notify: usize,
    get_channel_count: usize,
    set_master_volume_level: usize,
    set_master_volume_level_scalar: usize,
    get_master_volume_level: usize,
    get_master_volume_level_scalar: usize,
    set_channel_volume_level: usize,
    set_channel_volume_level_scalar: usize,
    get_channel_volume_level: usize,
    get_channel_volume_level_scalar: usize,
    set_mute: unsafe extern "system" fn(
        this: *mut c_void,
        mute: windows_sys::core::BOOL,
        context: *const GUID,
    ) -> HRESULT,
}

/// Runs `f` on the default speakers' volume control, releasing everything
/// after. `None` when there are no speakers. The calling thread must have
/// called [`init_com`].
fn with_endpoint_volume<T>(f: impl FnOnce(*mut c_void, &EndpointVolumeVtbl) -> T) -> Option<T> {
    use windows_sys::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
    const RENDER: i32 = 0;
    const MULTIMEDIA: i32 = 1;

    let mut enumerator: *mut c_void = null_mut();
    // SAFETY: the GUIDs are valid and `enumerator` receives the requested
    // interface, released below.
    let hr = unsafe {
        CoCreateInstance(
            &CLSID_MM_DEVICE_ENUMERATOR,
            null_mut(),
            CLSCTX_ALL,
            &IID_IMM_DEVICE_ENUMERATOR,
            &mut enumerator,
        )
    };
    if hr < 0 || enumerator.is_null() {
        return None;
    }
    // SAFETY: a COM object's first field points at its vtable, which for each
    // interface here starts with the layout above. Every pointer is used only
    // while its object is live and released once, after its last use.
    unsafe {
        let enumerator_vtbl = &**(enumerator as *mut *const DeviceEnumeratorVtbl);
        let mut device: *mut c_void = null_mut();
        let hr = (enumerator_vtbl.get_default_audio_endpoint)(
            enumerator,
            RENDER,
            MULTIMEDIA,
            &mut device,
        );
        (enumerator_vtbl.release)(enumerator);
        if hr < 0 || device.is_null() {
            return None;
        }
        let device_vtbl = &**(device as *mut *const DeviceVtbl);
        let mut volume: *mut c_void = null_mut();
        let hr = (device_vtbl.activate)(
            device,
            &IID_IAUDIO_ENDPOINT_VOLUME,
            CLSCTX_ALL,
            null(),
            &mut volume,
        );
        (device_vtbl.release)(device);
        if hr < 0 || volume.is_null() {
            return None;
        }
        let volume_vtbl = &**(volume as *mut *const EndpointVolumeVtbl);
        let out = f(volume, volume_vtbl);
        (volume_vtbl.release)(volume);
        Some(out)
    }
}

/// Mutes or unmutes the default speakers, as the volume flyout does; the
/// volume level is kept for unmuting. Returns whether it worked. Call it on a
/// thread that called [`init_com`].
pub fn set_muted(muted: bool) -> bool {
    with_endpoint_volume(|volume, vtbl| {
        // SAFETY: `volume` is live for the call; a null context is allowed.
        unsafe { (vtbl.set_mute)(volume, i32::from(muted), null()) >= 0 }
    })
    .unwrap_or(false)
}
