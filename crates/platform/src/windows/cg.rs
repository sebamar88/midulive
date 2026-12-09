//! Pantallas conectadas.

use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
use windows::core::BOOL;

/// `MONITORINFOF_PRIMARY` de winuser.h.
const MONITORINFOF_PRIMARY: u32 = 1;

#[derive(Clone, Copy, Debug)]
pub struct Display {
    /// 1, 2, 3… según el orden en que Windows enumera las pantallas.
    pub id: u32,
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
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: `info` es local, con `cbSize` correcto.
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        let rc = info.rcMonitor;
        list.push(Display {
            id: list.len() as u32 + 1,
            handle: monitor,
            width: (rc.right - rc.left).max(0) as u32,
            height: (rc.bottom - rc.top).max(0) as u32,
            primary: info.dwFlags & MONITORINFOF_PRIMARY != 0,
        });
    }
    TRUE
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
    format!("display-{id}")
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
    fn exactly_one_primary() {
        assert_eq!(super::displays().iter().filter(|d| d.primary).count(), 1);
    }
}
