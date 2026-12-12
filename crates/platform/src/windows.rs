//! The Windows layer: Win32, COM and WinRT behind the neutral types of the crate root. Each
//! module wraps one part of the system (the Recycle Bin, the shell's menus, network shares...);
//! the plain system queries are here.

pub mod app_id;
pub(crate) mod bin_evict;
pub(crate) mod bin_usage;
pub mod cloud;
pub mod devnotify;
pub mod dll;
pub mod dragimage;
pub mod e_hook;
pub mod eject;
pub mod elevation;
pub mod external_pipe;
pub mod fast_copy;
pub(crate) mod fast_move;
pub mod fast_recycle;
pub mod fileops;
pub mod folder_visit;
pub mod hotkey;
pub mod http;
pub mod icons;
pub(crate) mod inuse;
pub mod jumplist;
pub mod long_path;
pub mod media_info;
pub mod menu;
pub mod menu_parts;
pub mod net;
pub mod open_together;
pub mod open_with;
pub mod openinfolder;
pub mod optical;
pub mod packaged;
pub mod pdf;
pub mod picker;
pub(crate) mod power;
pub mod process;
pub mod program_drop;
pub(crate) mod purge;
pub mod quick_access;
pub mod recycle;
pub mod redirection_guard;
pub mod registry;
pub mod shell_drop;
pub mod shell_new;
pub mod shell_notify;
pub mod takeover;
pub mod text;
pub mod to_explorer;
pub mod tray;
pub mod video;
pub mod viewsite;
pub mod virtual_drop;

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arke_core::wide;
use windows::Win32::Globalization::{
    GetUserDefaultLocaleName, GetUserDefaultUILanguage, LCIDToLocaleName,
};
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, QueryDosDeviceW};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
};
use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::core::PCWSTR;

use crate::types::WindowRef;

/// `GetDriveTypeW`: a fixed disk.
const DRIVE_FIXED: u32 = 3;

/// Lowers this thread's I/O, CPU and memory priority so index builds don't compete for the disk.
pub fn lower_io_priority() {
    use windows::Win32::System::Threading::{
        SetThreadInformation, THREAD_POWER_THROTTLING_CURRENT_VERSION,
        THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
        THREAD_PRIORITY_LOWEST, ThreadPowerThrottling,
    };
    // Background mode lowers I/O and memory priority only, so CPU is lowered separately; EcoQoS
    // keeps the thread on efficiency cores. Each is a hint: the index builds either way.
    // SAFETY: GetCurrentThread returns a pseudo handle that needs no closing.
    let thread = unsafe { GetCurrentThread() };
    // SAFETY: thread is this thread's pseudo handle; only this thread changes.
    if let Err(err) = unsafe { SetThreadPriority(thread, THREAD_MODE_BACKGROUND_BEGIN) } {
        log::debug!("could not lower I/O priority: {err}");
    }
    // SAFETY: as above.
    if let Err(err) = unsafe { SetThreadPriority(thread, THREAD_PRIORITY_LOWEST) } {
        log::debug!("could not lower CPU priority: {err}");
    }
    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    };
    // SAFETY: as above; state is a valid THREAD_POWER_THROTTLING_STATE of the size passed.
    let throttled = unsafe {
        SetThreadInformation(
            thread,
            ThreadPowerThrottling,
            (&raw const state).cast(),
            u32::try_from(size_of::<THREAD_POWER_THROTTLING_STATE>()).unwrap_or(12),
        )
    };
    if let Err(err) = throttled {
        log::debug!("could not turn on EcoQoS: {err}");
    }
}

/// Whether heavy background work (rebuilding the search index) is OK now: memory isn't low and
/// Windows isn't saving energy (`windows/power.rs`). Cheap system query; called from a background
/// thread.
pub fn background_work_ok() -> bool {
    use windows::Win32::System::Memory::{
        CreateMemoryResourceNotification, LowMemoryResourceNotification,
        QueryMemoryResourceNotification,
    };
    // Created once and kept; the system picks the threshold.
    static LOW_MEMORY: std::sync::OnceLock<Option<isize>> = std::sync::OnceLock::new();
    let handle = *LOW_MEMORY.get_or_init(|| {
        // SAFETY: creates a system memory notification; the handle lives until the process exits.
        unsafe { CreateMemoryResourceNotification(LowMemoryResourceNotification) }
            .ok()
            .map(|h| h.0 as isize)
    });
    if let Some(handle) = handle {
        let mut low = windows::core::BOOL::from(false);
        // SAFETY: handle is the notification created above and still open; low is an out param.
        let asked = unsafe {
            QueryMemoryResourceNotification(
                windows::Win32::Foundation::HANDLE(handle as *mut core::ffi::c_void),
                &raw mut low,
            )
        };
        if asked.is_ok() && low.as_bool() {
            return false;
        }
    }
    !crate::windows::power::saving_energy()
}

/// Why [`run_elevated`] did not get an exit code.
#[derive(Debug, thiserror::Error)]
pub enum ElevateError {
    /// The program could not be started, including a declined UAC prompt.
    #[error("{}", .0.message())]
    Launch(#[from] windows::core::Error),
    /// Windows started it but returned no process handle.
    #[error("no process")]
    NoProcess,
    /// It did not exit within two minutes.
    #[error("timed out")]
    TimedOut,
}

/// Runs `exe` elevated (UAC prompt) and waits for it to exit.
/// Returns the exit code; a cancelled prompt is `Err`. Call from a background thread.
pub fn run_elevated(exe: &Path, args: &str) -> Result<u32, ElevateError> {
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows::Win32::UI::Shell::SEE_MASK_NOCLOSEPROCESS;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::Owned;
    debug_assert!(!arke_core::fs::is_ui_thread());
    let verb = wide("runas");
    let file = wide(exe.as_os_str());
    let params = wide(args);
    // SAFETY: initializes STA on this background thread; ShellExecuteEx needs COM.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: the string pointers in info stay valid for the call.
    let started = unsafe { ShellExecuteExW(&raw mut info) };
    if com.is_ok() {
        // SAFETY: pairs with the successful CoInitializeEx above.
        unsafe { CoUninitialize() };
    }
    started?;
    // SAFETY: ShellExecuteExW handed this process handle to us (NOCLOSEPROCESS); Owned closes it
    // once, on every path out of here. An invalid one is not closed.
    let process = unsafe { Owned::new(info.hProcess) };
    if process.is_invalid() {
        return Err(ElevateError::NoProcess);
    }
    // SAFETY: process is a valid process handle, open until it drops.
    let waited = unsafe { WaitForSingleObject(*process, 120_000) };
    let mut code = 1u32;
    // SAFETY: as above; code is a valid out pointer.
    let ok =
        waited == WAIT_OBJECT_0 && unsafe { GetExitCodeProcess(*process, &raw mut code) }.is_ok();
    ok.then_some(code).ok_or(ElevateError::TimedOut)
}

/// Whether Windows animation effects are on (Settings > Accessibility > Visual effects).
/// Assumes on if the query fails. Reads one system parameter, fine on the UI thread.
pub fn animations_enabled() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    let mut on = windows::core::BOOL::from(true);
    // SAFETY: on is a correctly sized out param.
    let asked = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut on).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    asked.is_err() || on.as_bool()
}

/// The system double-click time (Settings > Bluetooth & devices > Mouse); 500 ms by default.
pub fn double_click_time() -> std::time::Duration {
    // SAFETY: no arguments, no side effects.
    let ms = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() };
    std::time::Duration::from_millis(u64::from(if ms == 0 { 500 } else { ms }))
}

/// How long the pointer must rest on an item to select it in single-click mode (Settings >
/// Mouse; `SPI_GETMOUSEHOVERTIME`, 400 ms by default). Reads one system parameter, fine on the
/// UI thread.
pub fn mouse_hover_time() -> std::time::Duration {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETMOUSEHOVERTIME, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    let mut ms = 0u32;
    // SAFETY: ms is a correctly sized out param.
    let asked = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSEHOVERTIME,
            0,
            Some((&raw mut ms).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    std::time::Duration::from_millis(if asked.is_err() || ms == 0 {
        400
    } else {
        u64::from(ms)
    })
}

/// Windows accent color as 0xRRGGBB, as Settings shows it. One registry value, so cheap enough for
/// the UI thread. DWM's own color is only the fallback: it is the accent blended for window
/// frames, far darker with some accents (#958).
pub fn system_accent() -> Option<u32> {
    use windows::Win32::Graphics::Dwm::DwmGetColorizationColor;
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;
    const DWM: &str = r"Software\Microsoft\Windows\DWM";
    if let Some(abgr) = read_reg_dword(HKEY_CURRENT_USER, DWM, "AccentColor") {
        return Some(rgb_of_abgr(abgr));
    }
    let mut color = 0u32;
    let mut opaque = windows::core::BOOL::default();
    // SAFETY: both are correctly sized out params.
    unsafe { DwmGetColorizationColor(&raw mut color, &raw mut opaque) }.ok()?;
    Some(color & 0x00ff_ffff)
}

/// `0xAABBGGRR`, as Windows stores a color, as 0xRRGGBB.
const fn rgb_of_abgr(abgr: u32) -> u32 {
    let [red, green, blue, _alpha] = abgr.to_le_bytes();
    u32::from_be_bytes([0, red, green, blue])
}

/// Sets a dark or light window frame (title bar, Mica). Needed when the app theme differs from
/// the system's, otherwise Mica keeps the system color and looks washed out. Per window only.
pub fn set_dark_frame(window: WindowRef, dark: bool) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    let hwnd = window.raw();
    let value = windows::core::BOOL::from(dark);
    // SAFETY: hwnd is Arke's own live window; value is valid and correctly sized for the call.
    let set = unsafe {
        DwmSetWindowAttribute(
            HWND(hwnd as *mut _),
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const value).cast(),
            u32::try_from(size_of::<windows::core::BOOL>()).unwrap_or(4),
        )
    };
    // The frame then keeps the system's color; logged, as it explains a washed-out title bar.
    if let Err(err) = set {
        log::debug!("could not set a dark ({dark}) window frame: {err}");
    }
}

/// The window's backdrop material, as [`set_backdrop`] takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backdrop {
    /// No material: the window draws its own colors.
    Solid,
    /// Mica (`DWMSBT_MAINWINDOW`), or Mica Alt (`DWMSBT_TABBEDWINDOW`).
    Mica {
        /// Mica Alt: the same material, tinted more by what is behind the window.
        alt: bool,
    },
    /// Acrylic (`DWMSBT_TRANSIENTWINDOW`).
    Acrylic,
    /// A plain blur behind the window: the one material Windows 10 has.
    Blur,
}

/// `DWMWA_SYSTEMBACKDROP_TYPE` and the `DWMSBT_*` values it takes (Windows 11 22H2+).
const DWMWA_SYSTEMBACKDROP_TYPE: i32 = 38;
const DWMSBT_NONE: u32 = 1;
const DWMSBT_MAINWINDOW: u32 = 2;
const DWMSBT_TRANSIENTWINDOW: u32 = 3;
const DWMSBT_TABBEDWINDOW: u32 = 4;
/// `DWMWA_WINDOW_CORNER_PREFERENCE` and `DWMWCP_*` (Windows 11 22000+).
const DWMWA_WINDOW_CORNER_PREFERENCE: i32 = 33;
const DWMWCP_DONOTROUND: u32 = 1;
const DWMWCP_ROUND: u32 = 2;
/// `SetWindowCompositionAttribute`'s attribute index and `ACCENT_*` states.
const WCA_ACCENT_POLICY: u32 = 0x13;
const ACCENT_DISABLED: u32 = 0;
const ACCENT_ENABLE_BLURBEHIND: u32 = 3;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;

/// How the accent policy draws the window's backdrop: Windows 10's only path, and the
/// fallback on Windows 11 before 22H2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Accent {
    /// No accent policy: the window draws its own colors.
    None,
    /// Plain blur behind. The cheapest of the three: a moved window only re-blurs.
    Blur,
    /// Acrylic: a noise layer over the blur. On Windows 10 a moved window re-composites it
    /// every frame, so it is kept for the material that asks for it by name.
    Acrylic,
}

impl Accent {
    const fn state(self) -> u32 {
        match self {
            Self::None => ACCENT_DISABLED,
            Self::Blur => ACCENT_ENABLE_BLURBEHIND,
            Self::Acrylic => ACCENT_ENABLE_ACRYLICBLURBEHIND,
        }
    }
}

/// What a window was last told its backdrop is: a DWM material, or an accent state and the
/// alpha over it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Applied {
    Dwm(u32),
    Accent(Accent, u8),
}

/// Slots of the cache below, picked from the window handle.
const SLOTS: usize = 8;
/// The window each slot holds; 0 is empty.
static SLOT_WINDOW: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
/// That window's backdrop, packed by [`pack`].
static SLOT_APPLIED: [AtomicU32; SLOTS] = [const { AtomicU32::new(0) }; SLOTS];

const fn pack(applied: Applied) -> u32 {
    match applied {
        Applied::Dwm(value) => 1 | ((value & 0xff) << 2),
        Applied::Accent(accent, alpha) => 2 | ((accent as u32) << 2) | ((alpha as u32) << 4),
    }
}

const fn unpack(packed: u32) -> Applied {
    match packed & 3 {
        1 => Applied::Dwm((packed >> 2) & 0xff),
        2 => Applied::Accent(
            match (packed >> 2) & 3 {
                1 => Accent::Blur,
                2 => Accent::Acrylic,
                _ => Accent::None,
            },
            ((packed >> 4) & 0xff) as u8,
        ),
        // Slots are only written with a real backdrop; anything else is stale.
        _ => Applied::Dwm(DWMSBT_NONE),
    }
}

/// The first Windows 11 build with `DWMWA_SYSTEMBACKDROP_TYPE`.
const BUILD_BACKDROP: u32 = 22621;
/// The first Windows 11 build at all (its rounded corners and blur); below it, Windows 10.
const BUILD_WINDOWS_11: u32 = 22000;

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

#[repr(C)]
struct WindowCompositionAttributeData {
    attrib: u32,
    data: *mut core::ffi::c_void,
    size: usize,
}

#[repr(C)]
struct AccentPolicy {
    state: u32,
    flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

/// Sets the window's material. Mica and Acrylic need `DWMWA_SYSTEMBACKDROP_TYPE` (Windows 11
/// 22H2 and later); everywhere else, and for [`Backdrop::Blur`], the undocumented
/// `SetWindowCompositionAttribute` draws it, with `alpha` (0..=255) as how much of the frame
/// color lies over what is behind. Per window only: call it again after the material changes.
pub fn set_backdrop(window: WindowRef, backdrop: Backdrop, alpha: u8) {
    let build = windows_version().map_or(0, |(_, _, build)| build);
    let hwnd = window.raw();
    let wanted = wanted_backdrop(backdrop, build, alpha);
    let slot = (hwnd as usize >> 4) % SLOTS;
    let same_window = SLOT_WINDOW[slot].load(Ordering::Relaxed) == hwnd as usize;
    let previous = same_window.then(|| unpack(SLOT_APPLIED[slot].load(Ordering::Relaxed)));
    if previous == Some(wanted) {
        // The common case: every theme apply asks for the same material again. Repeating the
        // Win32 calls would repaint the window, which the eye sees as the backdrop flashing.
        return;
    }
    SLOT_WINDOW[slot].store(hwnd as usize, Ordering::Relaxed);
    SLOT_APPLIED[slot].store(pack(wanted), Ordering::Relaxed);
    // Within one family the call replaces what is there; across families the other one has to
    // go first, or the two materials stack.
    let reset = previous.is_none_or(|prev| {
        matches!(
            (prev, wanted),
            (Applied::Dwm(_), Applied::Accent(..)) | (Applied::Accent(..), Applied::Dwm(_))
        )
    });
    match wanted {
        Applied::Dwm(value) => {
            if reset {
                // Leaving an acrylic blur under a DWM material tints it twice.
                compose(hwnd, None, ACCENT_DISABLED);
            }
            dwm_backdrop(hwnd, value);
        }
        Applied::Accent(accent, alpha) => {
            if reset {
                // The other way round: a DWM material left on would sit under the accent.
                dwm_backdrop(hwnd, DWMSBT_NONE);
            }
            compose(hwnd, Some((0, 0, 0, alpha)), accent.state());
        }
    }
}

/// What `backdrop` comes to on this Windows build.
fn wanted_backdrop(backdrop: Backdrop, build: u32, alpha: u8) -> Applied {
    // 0 hides the material altogether, so 1 is the thinnest that still shows.
    let alpha = alpha.max(1);
    match backdrop {
        Backdrop::Solid => Applied::Dwm(DWMSBT_NONE),
        Backdrop::Mica { alt } if build >= BUILD_BACKDROP => Applied::Dwm(if alt {
            DWMSBT_TABBEDWINDOW
        } else {
            DWMSBT_MAINWINDOW
        }),
        Backdrop::Acrylic if build >= BUILD_BACKDROP => Applied::Dwm(DWMSBT_TRANSIENTWINDOW),
        // Windows 10, and Windows 11 before 22H2: the accent policy is all there is. Blur keeps
        // the plain blur-behind, which a moved window does not re-composite; only Acrylic, the
        // material asked for by name, takes the acrylic accent (Windows 10 1809+).
        // Windows 10 has no Mica either; what the user asked for there is a blurred window, and
        // the acrylic accent re-composites the whole backdrop on every move, so a dragged window
        // stutters. Blur is the plain blur-behind, which a move does not redraw.
        Backdrop::Blur | Backdrop::Mica { .. } => Applied::Accent(Accent::Blur, alpha),
        Backdrop::Acrylic => Applied::Accent(
            if build >= 17763 {
                Accent::Acrylic
            } else {
                Accent::Blur
            },
            alpha,
        ),
    }
}

#[cfg(test)]
mod backdrop_tests {
    use super::{
        Accent, Applied, Backdrop, DWMSBT_MAINWINDOW, DWMSBT_NONE, DWMSBT_TABBEDWINDOW,
        DWMSBT_TRANSIENTWINDOW, pack, unpack, wanted_backdrop,
    };

    /// Windows 10 draws the accent policy, and Blur is the plain one there: acrylic
    /// re-composites on every window move, so only Acrylic itself asks for it.
    #[test]
    fn windows_10_blur_stays_the_plain_blur() {
        let build = 19045;
        let blur = wanted_backdrop(Backdrop::Blur, build, 255);
        assert_eq!(blur, Applied::Accent(Accent::Blur, 255));
        let acrylic = wanted_backdrop(Backdrop::Acrylic, build, 128);
        assert_eq!(acrylic, Applied::Accent(Accent::Acrylic, 128));
        // Mica has no system material there; the blur it stands for is the plain blur-behind,
        // which keeps a dragged window from re-compositing on every frame.
        let mica = wanted_backdrop(Backdrop::Mica { alt: true }, build, 200);
        assert_eq!(mica, Applied::Accent(Accent::Blur, 200));
    }

    /// Windows 11 22H2 draws Mica and Acrylic itself, and an alpha of 0 is raised to 1: 0 would
    /// hide the material altogether.
    #[test]
    fn windows_11_22h2_uses_the_dwm_materials() {
        let build = 22631;
        let mica = wanted_backdrop(Backdrop::Mica { alt: false }, build, 255);
        assert_eq!(mica, Applied::Dwm(DWMSBT_MAINWINDOW));
        let alt = wanted_backdrop(Backdrop::Mica { alt: true }, build, 255);
        assert_eq!(alt, Applied::Dwm(DWMSBT_TABBEDWINDOW));
        let acrylic = wanted_backdrop(Backdrop::Acrylic, build, 255);
        assert_eq!(acrylic, Applied::Dwm(DWMSBT_TRANSIENTWINDOW));
        let solid = wanted_backdrop(Backdrop::Solid, build, 255);
        assert_eq!(solid, Applied::Dwm(DWMSBT_NONE));
        let thinnest = wanted_backdrop(Backdrop::Blur, build, 0);
        assert_eq!(thinnest, Applied::Accent(Accent::Blur, 1));
    }

    /// The cache's packing round-trips: a wrong unpack would leave a window on a material it no
    /// longer has, or ask for one it already shows on every theme apply.
    #[test]
    fn packed_backdrops_come_back_unchanged() {
        for applied in [
            Applied::Dwm(DWMSBT_NONE),
            Applied::Dwm(DWMSBT_TABBEDWINDOW),
            Applied::Accent(Accent::None, 1),
            Applied::Accent(Accent::Blur, 255),
            Applied::Accent(Accent::Acrylic, 7),
        ] {
            assert_eq!(unpack(pack(applied)), applied);
        }
    }
}

fn dwm_backdrop(hwnd: isize, value: u32) {
    dwm_attribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, value);
}

fn dwm_attribute(hwnd: isize, attribute: i32, value: u32) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DWMWINDOWATTRIBUTE, DwmSetWindowAttribute};
    // SAFETY: hwnd is Arke's own live window; value is valid and correctly sized for the call.
    let set = unsafe {
        DwmSetWindowAttribute(
            HWND(hwnd as *mut _),
            DWMWINDOWATTRIBUTE(attribute),
            (&raw const value).cast(),
            u32::try_from(size_of::<u32>()).unwrap_or(4),
        )
    };
    if let Err(err) = set {
        // Constants, not text: the call fails on Windows versions that predate it.
        log::debug!("could not set window attribute {attribute} to {value}: {err}");
    }
}

/// `SetWindowCompositionAttribute`, reached through `GetProcAddress`: Windows has never
/// documented the attribute, so it is not in any import library.
fn compose(hwnd: isize, color: Option<(u8, u8, u8, u8)>, state: u32) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    use windows::core::PCSTR;
    type SetWindowCompositionAttribute =
        unsafe extern "system" fn(HWND, *mut WindowCompositionAttributeData) -> windows::core::BOOL;
    // SAFETY: the module name is a valid NUL-terminated string, and user32 is loaded already.
    let user32 = unsafe { GetModuleHandleA(PCSTR::from_raw(c"user32.dll".as_ptr().cast())) };
    let Ok(user32) = user32 else {
        return;
    };
    // SAFETY: user32 is live; a missing export comes back as the null pointer.
    let raw = unsafe {
        GetProcAddress(
            user32,
            PCSTR::from_raw(c"SetWindowCompositionAttribute".as_ptr().cast()),
        )
    };
    let Some(raw) = raw else {
        return;
    };
    // SAFETY: the export is that function, as Windows defines it.
    let set: SetWindowCompositionAttribute = unsafe { core::mem::transmute(raw) };
    let (red, green, blue, alpha) = color.unwrap_or((0, 0, 0, 0));
    let mut policy = AccentPolicy {
        state,
        flags: if state == ACCENT_ENABLE_ACRYLICBLURBEHIND {
            0
        } else {
            2
        },
        // 0xAABBGGRR, as Windows stores a color.
        gradient_color: u32::from(red)
            | (u32::from(green) << 8)
            | (u32::from(blue) << 16)
            | (u32::from(alpha) << 24),
        animation_id: 0,
    };
    let mut data = WindowCompositionAttributeData {
        attrib: WCA_ACCENT_POLICY,
        data: (&raw mut policy).cast(),
        size: size_of::<AccentPolicy>(),
    };
    // SAFETY: hwnd is Arke's own live window; data points at a policy of the size it says.
    let _ = unsafe { set(HWND(hwnd as *mut _), &raw mut data) };
}

/// Tells DWM what to do about the window's four corners. `None` leaves them to the system
/// (`DWMWCP_ROUND` on Windows 11: DWM's own 8 px, not a radius this could mirror); `Some(_)`
/// hands them to the window, which draws its own radius, so DWM has to stop drawing or the two
/// roundings fight over the same edge. Windows 10 has no such preference: there the window
/// always draws its own corners, with the anti-aliasing that clipping to a region never had.
pub fn set_window_corner(window: WindowRef, radius: Option<u8>) {
    if !windows_11() {
        return;
    }
    let preference = match radius {
        None => DWMWCP_ROUND,
        Some(_) => DWMWCP_DONOTROUND,
    };
    dwm_attribute(window.raw(), DWMWA_WINDOW_CORNER_PREFERENCE, preference);
}

/// Stops DWM drawing the window's frame, or lets it draw one again.
///
/// The frame is the 1 px highlight along the top edge and the resize border along the other
/// three that DWM paints over a window's edges. A window that draws its own perimeter has to
/// lose it: the highlight is pure white on Windows 10 whatever the frame's theme, and the
/// border it sits on is the one thing that shows outside a radius drawn in the client area.
/// A window that leaves its corners to the system keeps both, so that they meet its rounding.
pub fn set_window_frame_hidden(window: WindowRef, hidden: bool) {
    use windows::Win32::Graphics::Dwm::DWMWA_NCRENDERING_POLICY;
    // DWMNCRP_DISABLED (1) or DWMNCRP_USEWINDOWSTYLE (0): the default this restores.
    let policy = u32::from(hidden);
    dwm_attribute(window.raw(), DWMWA_NCRENDERING_POLICY.0, policy);
}

/// How far the client area sits inside the window along the left, right and bottom: the resize
/// frame the system draws there, and not along the top. Zero where the window has no such frame.
pub fn window_frame_inset(window: WindowRef) -> u8 {
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect};
    let hwnd = HWND(window.raw() as *mut _);
    let mut client = RECT::default();
    let mut whole = RECT::default();
    // SAFETY: hwnd is Arke's own live window; client is a valid out pointer of the right size.
    let no_client = unsafe { GetClientRect(hwnd, &raw mut client) }.is_err();
    // SAFETY: the same window; whole is a valid out pointer of the right size.
    let no_whole = unsafe { GetWindowRect(hwnd, &raw mut whole) }.is_err();
    if no_client || no_whole {
        return 0;
    }
    let mut origin = POINT { x: 0, y: 0 };
    // SAFETY: hwnd is Arke's own live window; origin is a valid in-out point.
    if !unsafe { ClientToScreen(hwnd, &raw mut origin) }.as_bool() {
        return 0;
    }
    u8::try_from((origin.x - whole.left).max(0)).unwrap_or(0)
}

/// Whether this is Windows 11 or later: its rounded corners, and the DWM materials.
pub fn windows_11() -> bool {
    windows_version().is_some_and(|(_, _, build)| build >= BUILD_WINDOWS_11)
}
/// Windows version (major, minor, build). RtlGetVersion ignores the compatibility manifest.
pub fn windows_version() -> Option<(u32, u32, u32)> {
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: u32::try_from(size_of::<OSVERSIONINFOW>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: info has its size set and is a valid out pointer.
    let status = unsafe { RtlGetVersion(&raw mut info) };
    status
        .is_ok()
        .then_some((info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber))
}

/// The HTTP transport WebDAV uses: WinHTTP. `None` when it can't be had (logged): without
/// winhttp.dll (a stripped Windows) opening it would be a failed delayed load.
pub fn webdav_transport() -> Option<Arc<dyn arke_remote::dav::Transport>> {
    match dll::system_dll("winhttp.dll").then(arke_remote::http::WinHttp::new) {
        Some(Ok(http)) => Some(Arc::new(http)),
        Some(Err(err)) => {
            log::error!("WinHTTP unavailable, WebDAV disabled: {err}");
            None
        }
        None => None,
    }
}

/// Whether a program has the file open: opening it without sharing then fails.
pub fn file_in_use(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(path)
        .is_err()
}

/// Sets all of a file's times to `when`, the creation time included (tests).
#[cfg(any(test, feature = "test-support"))]
pub fn set_file_times(path: &Path, when: std::time::SystemTime) -> std::io::Result<()> {
    use std::os::windows::fs::FileTimesExt as _;
    let file = std::fs::File::options().write(true).open(path)?;
    let times = std::fs::FileTimes::new()
        .set_accessed(when)
        .set_modified(when)
        .set_created(when);
    file.set_times(times)
}

/// Whether Windows is shutting down or restarting.
pub fn shutting_down() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};
    // SAFETY: no arguments to get wrong; it only reads a system flag.
    unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
}

/// Whether Windows says the connection costs by the byte, roams or is over its limit (Settings >
/// Network > "Metered connection").
pub fn connection_metered() -> bool {
    use windows::Networking::Connectivity::{NetworkCostType, NetworkInformation};
    let Ok(cost) = NetworkInformation::GetInternetConnectionProfile()
        .and_then(|profile| profile.GetConnectionCost())
    else {
        return false;
    };
    matches!(
        cost.NetworkCostType(),
        Ok(NetworkCostType::Fixed | NetworkCostType::Variable)
    ) || cost.Roaming().unwrap_or(false)
        || cost.OverDataLimit().unwrap_or(false)
}

/// This process's command line as the system passed it, before it was split into arguments.
pub fn raw_command_line() -> String {
    // SAFETY: GetCommandLineW returns this process's command line, valid for its life.
    let line = unsafe { windows::Win32::System::Environment::GetCommandLineW() };
    // SAFETY: as above, a NUL-terminated string that stays valid.
    unsafe { line.to_string() }.unwrap_or_default()
}

/// The class of Arke's normal windows (`third_party/gpui-pre-windows`).
const WINDOW_CLASS: &str = "ArkeWindow";

/// This process's `ArkeWindow`s (their HWNDs), front to back.
pub fn windows_front_to_back() -> Vec<isize> {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowThreadProcessId,
    };
    use windows::core::BOOL;

    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let mut pid = 0u32;
        // SAFETY: hwnd comes from EnumWindows; pid is a valid out pointer.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
        if pid != std::process::id() {
            return BOOL(1);
        }
        let mut class = [0u16; 64];
        // SAFETY: hwnd comes from EnumWindows; class is writable for its length.
        let len = unsafe { GetClassNameW(hwnd, &mut class) };
        let ours = usize::try_from(len)
            .ok()
            .and_then(|len| class.get(..len))
            .is_some_and(|name| String::from_utf16_lossy(name) == WINDOW_CLASS);
        if ours {
            // SAFETY: lparam is the &mut Vec passed below, valid until EnumWindows returns.
            let found = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
            found.push(hwnd.0 as isize);
        }
        BOOL(1)
    }

    let mut found: Vec<isize> = Vec::new();
    // Ignored: `each` never stops the enumeration, so a failure is the system's, and the windows
    // found until then are still the best answer.
    // SAFETY: the callback only uses the address of `found` while EnumWindows runs.
    let _ = unsafe { EnumWindows(Some(each), LPARAM((&raw mut found) as isize)) };
    found
}

/// `s` as UTF-16 units, exactly (an unpaired surrogate stays as it is).
pub fn os_str_to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().collect()
}

/// The OS string `units` ([`os_str_to_wide`]) stand for.
pub fn os_string_from_wide(units: &[u16]) -> std::ffi::OsString {
    use std::os::windows::ffi::OsStringExt as _;
    std::ffi::OsString::from_wide(units)
}

/// Windows 11 (build 22000+), which Mica needs. RtlGetVersion ignores the compatibility manifest.
pub fn supports_mica() -> bool {
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: u32::try_from(size_of::<OSVERSIONINFOW>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: info has its size set and is a valid out pointer.
    let status = unsafe { RtlGetVersion(&raw mut info) };
    status.is_ok() && info.dwMajorVersion >= 10 && info.dwBuildNumber >= 22000
}

/// UI language: `ARKE_LANG` wins, otherwise Windows' display language. Traditional Chinese locales
/// (TW, HK, MO, Hant) map to zh-TW, other Chinese ones (CN, SG, Hans, plain zh) to zh-CN,
/// Japanese, German, Spanish and Portuguese ones to ja, de, es and pt-BR, Russian, French and
/// Korean ones to ru, fr and ko, everything else to English.
pub fn ui_locale() -> String {
    if let Ok(lang) = std::env::var("ARKE_LANG") {
        return lang;
    }
    system_locale().to_owned()
}

/// The language Windows itself is shown in, or English when Arke has no translation for it,
/// ignoring `ARKE_LANG` and the Language setting. Not the regional format: an English Windows with
/// German dates is English (#1076).
pub(crate) fn system_locale() -> &'static str {
    system_display_locale().unwrap_or("en")
}

/// The user's locale name as Windows reports it (`zh-HK`, `en-US`), empty if it can't be read.
pub fn user_locale_name() -> String {
    let mut buf = [0u16; 85];
    // SAFETY: buf is a valid out buffer (LOCALE_NAME_MAX_LENGTH = 85).
    let len = unsafe { GetUserDefaultLocaleName(&mut buf) };
    usize::try_from(len)
        .ok()
        .filter(|&n| n > 0)
        .map_or_default(|n| String::from_utf16_lossy(&buf[..n - 1]))
}

/// Locale text is laid out in for UI language `ui` on a system whose user locale is `system`
/// (as [`user_locale_name`] reports it), or `None` to keep the system's.
///
/// DirectWrite picks the font for characters the UI font lacks by this locale, and Han characters
/// shared by Chinese, Japanese and Korean take its shapes (U+7F29 in 「压缩」 is drawn
/// Traditional under `zh-TW`). A CJK UI language sets its own locale unless the system's is
/// already of that language and script, which keeps its region (`zh-HK` for a Traditional UI on
/// a Hong Kong system). Other UI languages keep the system's: the file names on it are most
/// likely written in its language.
pub fn text_locale(ui: &str, system: &str) -> Option<&'static str> {
    let lower = system.to_ascii_lowercase();
    let (own, same) = match ui {
        "zh-TW" => ("zh-TW", locale_for(system) == "zh-TW"),
        // A bare `zh` names no script, so it doesn't count as Simplified here.
        "zh-CN" => ("zh-CN", locale_for(system) == "zh-CN" && lower != "zh"),
        "ja" => ("ja-JP", is_language(&lower, "ja")),
        "ko" => ("ko-KR", is_language(&lower, "ko")),
        _ => return None,
    };
    (!same).then_some(own)
}

/// The language Windows shows its own texts in (File Explorer's type names), as one of Arke's
/// locales; `None` when Arke has no translation for it. Not the regional format
/// ([`user_locale_name`]).
pub fn system_display_locale() -> Option<&'static str> {
    let mut buf = [0u16; 85];
    // SAFETY: no arguments.
    let lcid = u32::from(unsafe { GetUserDefaultUILanguage() });
    // SAFETY: buf is a valid out buffer (LOCALE_NAME_MAX_LENGTH = 85).
    let len = unsafe { LCIDToLocaleName(lcid, Some(&mut buf), 0) };
    let len = usize::try_from(len).ok().filter(|&n| n > 0)?;
    display_locale_for(&String::from_utf16_lossy(&buf[..len - 1]))
}

/// [`locale_for`], but `None` for a language Arke has no locale for (it would read as English).
fn display_locale_for(name: &str) -> Option<&'static str> {
    let locale = locale_for(name);
    (locale != "en" || is_language(&name.to_ascii_lowercase(), "en")).then_some(locale)
}

/// The temp folder under its long name. Some machines (CI runners) report it as 8.3 short names
/// (`C:\Users\RUNNER~1\...`) while the shell hands back long paths, so tests that compare paths
/// returned by the shell must start from this.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn long_temp_dir() -> PathBuf {
    use windows::Win32::Storage::FileSystem::GetLongPathNameW;
    let short = std::env::temp_dir();
    let wide = windows::core::HSTRING::from(short.as_os_str());
    let mut buf = vec![0u16; 32_768];
    // SAFETY: `wide` is a NUL-terminated path and `buf` is a writable buffer of its full length.
    let len = unsafe { GetLongPathNameW(&wide, Some(&mut buf)) } as usize;
    if len == 0 || len > buf.len() {
        return short;
    }
    PathBuf::from(String::from_utf16_lossy(&buf[..len]))
}

/// A new folder under [`long_temp_dir`], named from `prefix`, deleted when dropped (also when a
/// test panics).
#[cfg(any(test, feature = "test-support"))]
#[expect(
    clippy::unwrap_used,
    reason = "tests only: a temp folder that can't be made stops the test"
)]
pub fn long_tempdir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(long_temp_dir())
        .unwrap()
}

fn locale_for(system: &str) -> &'static str {
    let lower = system.to_ascii_lowercase();
    // Traditional first: "zh-Hant-CN" style names would otherwise look Simplified.
    if lower.starts_with("zh-tw")
        || lower.starts_with("zh-hk")
        || lower.starts_with("zh-mo")
        || lower.contains("hant")
    {
        "zh-TW"
    } else if lower == "zh" || lower.starts_with("zh-") || lower.starts_with("zh_") {
        // zh-CN, zh-SG, zh-Hans-*, and plain zh default to Simplified.
        "zh-CN"
    } else if is_language(&lower, "ja") {
        "ja"
    } else if is_language(&lower, "de") {
        "de"
    } else if is_language(&lower, "es") {
        "es"
    } else if is_language(&lower, "pt") {
        // Portugal's Portuguese reads Brazilian text far better than English.
        "pt-BR"
    } else if is_language(&lower, "ru") {
        "ru"
    } else if is_language(&lower, "fr") {
        // fr-CA, fr-BE, fr-CH and the other regions read the same French.
        "fr"
    } else if is_language(&lower, "ko") {
        "ko"
    } else {
        "en"
    }
}

/// Whether the lower-case locale name is `code` itself or one of its regions (`de`, `de-AT`).
fn is_language(lower: &str, code: &str) -> bool {
    lower
        .strip_prefix(code)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '_']))
}

/// The device behind a drive letter (`\Device\Floppy0`, `\Device\HarddiskVolume3`...), from the
/// DOS device table only: no drive is touched. A `subst` drive maps to `\??\` plus its folder.
pub fn dos_device(letter: char) -> Option<String> {
    let name = wide(format!("{letter}:"));
    let mut buf = [0u16; 512];
    // SAFETY: name is NUL-terminated; buf outlives the call and its length is passed.
    let len = unsafe { QueryDosDeviceW(PCWSTR(name.as_ptr()), Some(&mut buf)) } as usize;
    // The result is a list of NUL-terminated strings; the first is the current mapping.
    let first = buf.get(..len)?.split(|&c| c == 0).next()?;
    (!first.is_empty()).then(|| String::from_utf16_lossy(first))
}

/// The drives to list, a bit per letter (A: first): every drive but those the policy "Hide these
/// specified drives in My Computer" (`NoDrives`) hides, as in File Explorer (#1088). Their folders
/// still open when asked for.
pub fn listed_drives() -> u32 {
    use windows::Win32::UI::Shell::{REST_NODRIVES, SHRestricted};
    // SAFETY: no arguments; reads the current drive letter bitmask.
    let drives = unsafe { GetLogicalDrives() };
    // SAFETY: plain query; the shell reads the policy, the machine's before the user's.
    drives & !unsafe { SHRestricted(REST_NODRIVES) }
}

/// Fixed drive roots (`C:\`). Only asks for the drive type, no disk access; fine on the UI thread.
pub fn fixed_drive_roots() -> Vec<PathBuf> {
    let mask = listed_drives();
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| format!("{}:\\", char::from(b'A' + i)))
        .filter(|root| {
            let w = wide(root);
            // SAFETY: w is a NUL-terminated "X:\" wide string; reads the recorded drive type only.
            (unsafe { GetDriveTypeW(PCWSTR(w.as_ptr())) }) == DRIVE_FIXED
        })
        .map(PathBuf::from)
        .collect()
}

/// Network drive roots (`X:\`). Only asks for the drive type, no network; fine on the UI thread.
pub fn network_drive_roots() -> Vec<PathBuf> {
    let mask = listed_drives();
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| format!("{}:\\", char::from(b'A' + i)))
        .filter(|root| {
            let w = wide(root);
            // SAFETY: w is a NUL-terminated "X:\" wide string; reads the recorded drive type only.
            (unsafe { GetDriveTypeW(PCWSTR(w.as_ptr())) }) == 4
        })
        .map(PathBuf::from)
        .collect()
}

/// Whether a path is on the network (`\\server\share\…` or a mapped drive). Uses the path and the
/// drive type Windows records, no network access.
pub fn is_network_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    if text.starts_with(r"\\") && !text.starts_with(r"\\?\") && !text.starts_with(r"\\.\") {
        return true;
    }
    path.components().next().is_some_and(|first| {
        let root = PathBuf::from(format!("{}\\", first.as_os_str().to_string_lossy()));
        network_drive_roots().contains(&root)
    })
}

/// Names of a registry key's subkeys (empty if it can't be opened). Read only.
pub fn reg_subkeys(root: windows::Win32::System::Registry::HKEY, key: &str) -> Vec<String> {
    use windows::Win32::System::Registry::{HKEY, KEY_READ, RegEnumKeyExW, RegOpenKeyExW};
    use windows::core::Owned;
    let name = wide(key);
    let mut handle = HKEY::default();
    // SAFETY: name is NUL-terminated; the handle is closed by the Owned below.
    let opened =
        unsafe { RegOpenKeyExW(root, PCWSTR(name.as_ptr()), None, KEY_READ, &raw mut handle) };
    if opened.is_err() {
        return Vec::new();
    }
    // SAFETY: RegOpenKeyExW just opened this key for us; Owned closes it once, when it drops.
    let handle = unsafe { Owned::new(handle) };
    let mut out = Vec::new();
    let mut buf = [0u16; 256];
    for index in 0.. {
        let mut len = buf.len() as u32;
        // SAFETY: buf holds len UTF-16 units; the other out params are optional.
        let result = unsafe {
            RegEnumKeyExW(
                *handle,
                index,
                Some(windows::core::PWSTR(buf.as_mut_ptr())),
                &raw mut len,
                None,
                None,
                None,
                None,
            )
        };
        if result.is_err() {
            break;
        }
        out.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    out
}

/// A `REG_DWORD` value, or `None`.
pub fn read_reg_dword(
    root: windows::Win32::System::Registry::HKEY,
    key: &str,
    value: &str,
) -> Option<u32> {
    use windows::Win32::System::Registry::{RRF_RT_REG_DWORD, RegGetValueW};
    let (key, value) = (wide(key), wide(value));
    let mut data = 0u32;
    let mut bytes = 4u32;
    // SAFETY: names are NUL-terminated; data is the 4-byte buffer RRF_RT_REG_DWORD needs.
    unsafe {
        RegGetValueW(
            root,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut data).cast()),
            Some(&raw mut bytes),
        )
    }
    .is_ok()
    .then_some(data)
}

/// A string value from the registry (`REG_SZ` or `REG_EXPAND_SZ`, unexpanded), or `None`.
pub fn read_reg_string(
    root: windows::Win32::System::Registry::HKEY,
    key: &str,
    value: &str,
) -> Option<String> {
    use windows::Win32::System::Registry::{
        RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW,
    };
    let (key, value) = (wide(key), wide(value));
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND;
    let mut bytes = 0u32;
    // SAFETY: both names are NUL-terminated; this call only reads the size.
    let sized = unsafe {
        RegGetValueW(
            root,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            flags,
            None,
            None,
            Some(&raw mut bytes),
        )
    };
    if sized.is_err() || bytes == 0 {
        return None;
    }
    let mut buf = vec![0u16; bytes as usize / 2 + 1];
    // SAFETY: `buf` holds at least `bytes` bytes; the names are NUL-terminated.
    let read = unsafe {
        RegGetValueW(
            root,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            flags,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&raw mut bytes),
        )
    };
    if read.is_err() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len])).filter(|s| !s.is_empty())
}

/// A value of any type as stored (strings unexpanded), with its type (`REG_SZ` is 1); `None`
/// when it isn't there. Unlike [`read_reg_string`], an empty string is `Some`. Read only.
pub fn read_reg_raw(
    root: windows::Win32::System::Registry::HKEY,
    key: &str,
    value: &str,
) -> Option<(u32, Vec<u8>)> {
    use windows::Win32::System::Registry::{
        REG_VALUE_TYPE, RRF_NOEXPAND, RRF_RT_ANY, RegGetValueW,
    };
    let (key, value) = (wide(key), wide(value));
    let flags = RRF_RT_ANY | RRF_NOEXPAND;
    let mut kind = REG_VALUE_TYPE(0);
    let mut bytes = 0u32;
    // SAFETY: both names are NUL-terminated; this call only reads the type and size.
    let sized = unsafe {
        RegGetValueW(
            root,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            flags,
            Some(&raw mut kind),
            None,
            Some(&raw mut bytes),
        )
    };
    if sized.is_err() {
        return None;
    }
    if bytes == 0 {
        return Some((kind.0, Vec::new()));
    }
    let mut data = vec![0u8; bytes as usize];
    // SAFETY: `data` holds `bytes` writable bytes; the names are NUL-terminated.
    let read = unsafe {
        RegGetValueW(
            root,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            flags,
            Some(&raw mut kind),
            Some(data.as_mut_ptr().cast()),
            Some(&raw mut bytes),
        )
    };
    if read.is_err() {
        return None;
    }
    data.truncate(bytes as usize);
    Some((kind.0, data))
}

/// Names of a registry key's values (empty if it can't be opened). Read only.
pub fn reg_value_names(root: windows::Win32::System::Registry::HKEY, key: &str) -> Vec<String> {
    use windows::Win32::System::Registry::{HKEY, KEY_READ, RegEnumValueW, RegOpenKeyExW};
    use windows::core::Owned;
    let name = wide(key);
    let mut handle = HKEY::default();
    // SAFETY: name is NUL-terminated; the handle is closed by the Owned below.
    let opened =
        unsafe { RegOpenKeyExW(root, PCWSTR(name.as_ptr()), None, KEY_READ, &raw mut handle) };
    if opened.is_err() {
        return Vec::new();
    }
    // SAFETY: RegOpenKeyExW just opened this key for us; Owned closes it once, when it drops.
    let handle = unsafe { Owned::new(handle) };
    let mut out = Vec::new();
    // Value names are at most 16383 characters.
    let mut buf = vec![0u16; 16_384];
    for index in 0.. {
        let mut len = buf.len() as u32;
        // SAFETY: buf holds len UTF-16 units; the type and data are not asked for.
        let result = unsafe {
            RegEnumValueW(
                *handle,
                index,
                Some(windows::core::PWSTR(buf.as_mut_ptr())),
                &raw mut len,
                None,
                None,
                None,
                None,
            )
        };
        if result.is_err() {
            break;
        }
        out.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    out
}

#[cfg(test)]
mod locale_tests {
    use super::{display_locale_for, locale_for, text_locale};

    #[test]
    fn display_language_without_a_translation_is_none() {
        assert_eq!(display_locale_for("en-US"), Some("en"));
        assert_eq!(display_locale_for("zh-TW"), Some("zh-TW"));
        assert_eq!(display_locale_for("fr-FR"), Some("fr"));
        assert_eq!(display_locale_for("it-IT"), None);
    }

    /// A CJK UI language lays text out in its own locale, unless the system's is already of that
    /// language and script; other UI languages keep the system's.
    #[test]
    fn maps_ui_languages_to_text_locales() {
        for system in ["en-US", "zh-CN", "ja-JP", "ko-KR", "de-DE", ""] {
            assert_eq!(text_locale("zh-TW", system), Some("zh-TW"), "{system}");
        }
        for system in ["en-US", "zh-TW", "zh-HK", "ja-JP", "ko-KR", "zh", ""] {
            assert_eq!(text_locale("zh-CN", system), Some("zh-CN"), "{system}");
        }
        for system in ["en-US", "zh-TW", "zh-CN", "ko-KR", "jav"] {
            assert_eq!(text_locale("ja", system), Some("ja-JP"), "{system}");
        }
        for system in ["en-US", "zh-TW", "zh-CN", "ja-JP", "kok-IN"] {
            assert_eq!(text_locale("ko", system), Some("ko-KR"), "{system}");
        }
        // The system's own region stays (Hong Kong, Macao, Singapore glyph conventions).
        for (ui, system) in [
            ("zh-TW", "zh-TW"),
            ("zh-TW", "zh-HK"),
            ("zh-TW", "zh-MO"),
            ("zh-TW", "zh-Hant-TW"),
            ("zh-CN", "zh-CN"),
            ("zh-CN", "zh-SG"),
            ("zh-CN", "zh-Hans-HK"),
            ("ja", "ja-JP"),
            ("ja", "JA"),
            ("ko", "ko-KR"),
        ] {
            assert_eq!(text_locale(ui, system), None, "{ui} on {system}");
        }
        for ui in ["en", "de", "es", "pt-BR", "ru", "fr", ""] {
            for system in ["en-US", "zh-TW", "zh-CN", "ja-JP", "ko-KR"] {
                assert_eq!(text_locale(ui, system), None, "{ui} on {system}");
            }
        }
    }

    #[test]
    fn maps_system_locales_to_ui_languages() {
        for tw in [
            "zh-TW",
            "zh-HK",
            "zh-MO",
            "zh-Hant",
            "zh-Hant-TW",
            "zh-Hant-CN",
        ] {
            assert_eq!(locale_for(tw), "zh-TW", "{tw}");
        }
        for cn in [
            "zh-CN",
            "zh-SG",
            "zh-Hans",
            "zh-Hans-CN",
            "zh-Hans-HK",
            "zh",
            "ZH-cn",
        ] {
            assert_eq!(locale_for(cn), "zh-CN", "{cn}");
        }
        for (system, ui) in [
            ("ja-JP", "ja"),
            ("de-DE", "de"),
            ("de-AT", "de"),
            ("es-ES", "es"),
            ("es-MX", "es"),
            ("pt-BR", "pt-BR"),
            ("pt-PT", "pt-BR"),
            ("DE", "de"),
            ("ru-RU", "ru"),
            ("ru", "ru"),
            ("ru-UA", "ru"),
            ("fr-FR", "fr"),
            ("fr-CA", "fr"),
            ("fr-BE", "fr"),
            ("fr-CH", "fr"),
            ("FR", "fr"),
            ("ko-KR", "ko"),
            ("ko", "ko"),
        ] {
            assert_eq!(locale_for(system), ui, "{system}");
        }
        for en in ["en-US", "", "zhx", "dex", "jav", "frx", "rus", "kok-IN"] {
            assert_eq!(locale_for(en), "en", "{en}");
        }
    }
}
