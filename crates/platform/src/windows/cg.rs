//! Pantallas y ventanas.

use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetWindowLongW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows::core::PWSTR;
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW};
use windows::core::BOOL;

/// `MONITORINFOF_PRIMARY` de winuser.h.
const MONITORINFOF_PRIMARY: u32 = 1;

#[derive(Clone, Debug)]
pub struct Display {
    /// Derivado del nombre del dispositivo (`\\.\DISPLAY2`), no del orden de enumeración: al conectar o
    /// quitar otra pantalla no pasa a ser otra.
    pub id: u32,
    /// Nombre del dispositivo, p. ej. `\\.\DISPLAY2`.
    pub device: String,
    pub handle: HMONITOR,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

// SAFETY: `HMONITOR` es un identificador opaco del sistema; no apunta a memoria propia.
unsafe impl Send for Display {}
// SAFETY: igual que arriba: es un valor que solo se pasa a la API de Windows.
unsafe impl Sync for Display {}

unsafe extern "system" fn collect(monitor: HMONITOR, _dc: HDC, _rect: *mut RECT, data: LPARAM) -> BOOL {
    // SAFETY: `data` es el puntero a `Vec<Display>` que `displays` pasa a `EnumDisplayMonitors`
    // y que sigue vivo durante toda la enumeración.
    let list = unsafe { &mut *(data.0 as *mut Vec<Display>) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `info` es local, con `cbSize` del tamaño de la estructura ampliada.
    if unsafe { GetMonitorInfoW(monitor, (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>()) }.as_bool() {
        let rc = info.monitorInfo.rcMonitor;
        let len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
        let device = String::from_utf16_lossy(&info.szDevice[..len]);
        list.push(Display {
            id: stable_id(&device),
            device,
            handle: monitor,
            width: (rc.right - rc.left).max(0) as u32,
            height: (rc.bottom - rc.top).max(0) as u32,
            primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        });
    }
    TRUE
}

/// FNV-1a del nombre del dispositivo; nunca 0.
fn stable_id(device: &str) -> u32 {
    let hash = device.to_lowercase().bytes().fold(0x811c_9dc5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    hash.max(1)
}

/// Pantallas activas, con la principal marcada.
pub fn displays() -> Vec<Display> {
    // La enumeración no es reentrante respecto a la lista; un cerrojo evita mezclar dos llamadas.
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<Display> = Vec::new();
    // SAFETY: `collect` solo usa `data` como `&mut Vec<Display>`, que vive hasta que vuelve la llamada.
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut list as *mut Vec<Display> as isize));
    }
    list
}

/// Identificadores de las pantallas activas.
pub fn active_displays() -> Vec<u32> {
    displays().iter().map(|d| d.id).collect()
}

/// Identificador de la pantalla principal (1 si no hay datos).
pub fn main_display_id() -> u32 {
    displays().iter().find(|d| d.primary).map_or(1, |d| d.id)
}

/// Tamaño en píxeles de la pantalla principal.
pub fn main_display_size() -> (u32, u32) {
    displays().iter().find(|d| d.primary).map_or((0, 0), |d| (d.width, d.height))
}

/// Identificador estable de la pantalla `id` para guardarlo en la configuración.
pub fn display_uuid(id: u32) -> String {
    let device = displays().into_iter().find(|d| d.id == id).map(|d| d.device);
    format!("display-{}", device.unwrap_or_else(|| id.to_string()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn main_display_has_size() {
        let (w, h) = super::main_display_size();
        assert!(w > 0 && h > 0);
    }

    #[test]
    fn at_least_one_display() {
        assert!(!super::active_displays().is_empty());
    }

    #[test]
    fn ids_come_from_the_device_name_not_the_order() {
        let list = super::displays();
        for d in &list {
            assert_eq!(d.id, super::stable_id(&d.device));
            assert_eq!(super::display_uuid(d.id), format!("display-{}", d.device));
        }
        assert_ne!(super::stable_id("\\\\.\\DISPLAY1"), super::stable_id("\\\\.\\DISPLAY2"));
    }

    #[test]
    fn exactly_one_primary() {
        assert_eq!(super::displays().iter().filter(|d| d.primary).count(), 1);
    }
}

/// Una ventana de nivel superior que se puede capturar.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    /// El HWND (los identificadores de ventana de Windows caben en 32 bits).
    pub id: u32,
    pub title: String,
    /// Nombre del ejecutable, sin la ruta ni «.exe».
    pub app: String,
    pub pid: u32,
    pub width: u32,
    pub height: u32,
}

pub fn hwnd(id: u32) -> HWND {
    HWND(id as usize as *mut std::ffi::c_void)
}

pub fn window_exists(hwnd: HWND) -> bool {
    // SAFETY: `IsWindow` acepta cualquier valor.
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

fn app_name(pid: u32) -> String {
    // SAFETY: el identificador se cierra antes de salir; el búfer es local y su tamaño se pasa aparte.
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buffer = [0u16; 520];
        let mut len = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_FORMAT(0), PWSTR(buffer.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(process);
        if !ok {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buffer[..len as usize]);
        std::path::Path::new(&path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

/// Ventanas visibles con título, sin las de herramientas, las minimizadas, las ocultas por el
/// escritorio virtual y las más pequeñas de 120×80.
pub fn windows() -> Vec<Window> {
    unsafe extern "system" fn each(hwnd: HWND, param: LPARAM) -> BOOL {
        // SAFETY: `param` es el puntero al vector que `windows` pasa a `EnumWindows` y vive hasta que vuelve.
        let out = unsafe { &mut *(param.0 as *mut Vec<Window>) };
        // SAFETY: llamadas a USER32/DWM con un HWND que acaba de dar la enumeración y búferes locales.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return TRUE;
            }
            if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
                return TRUE;
            }
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32);
            if cloaked != 0 {
                return TRUE;
            }
            let mut title = [0u16; 512];
            let len = GetWindowTextW(hwnd, &mut title).max(0) as usize;
            let mut rect = RECT::default();
            if len == 0 || GetWindowRect(hwnd, &mut rect).is_err() {
                return TRUE;
            }
            let (width, height) = ((rect.right - rect.left).max(0) as u32, (rect.bottom - rect.top).max(0) as u32);
            if width < 120 || height < 80 {
                return TRUE;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            out.push(Window {
                id: hwnd.0 as usize as u32,
                title: String::from_utf16_lossy(&title[..len]),
                app: app_name(pid),
                pid,
                width,
                height,
            });
        }
        TRUE
    }
    let mut out = Vec::new();
    // SAFETY: `each` solo usa el puntero durante la llamada y `out` sigue vivo.
    let _ = unsafe { EnumWindows(Some(each), LPARAM((&raw mut out) as isize)) };
    out
}

#[cfg(test)]
mod window_tests {
    use super::*;

    #[test]
    fn a_made_up_window_does_not_exist() {
        assert!(!window_exists(hwnd(0x7fff_fff0)));
    }

    #[test]
    fn listed_windows_have_a_title_and_a_size() {
        for window in windows() {
            assert!(!window.title.is_empty() && window.width >= 120 && window.height >= 80, "{window:?}");
            assert!(window_exists(hwnd(window.id)));
        }
    }
}
