//! Pantallas conectadas.

use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CMONITORS, SM_CXSCREEN, SM_CYSCREEN};

/// Identificadores de las pantallas activas (1, 2, 3…).
pub fn active_displays() -> Vec<u32> {
    // SAFETY: `GetSystemMetrics` no tiene precondiciones.
    let count = unsafe { GetSystemMetrics(SM_CMONITORS) };
    (1..=count.max(1) as u32).collect()
}

/// Tamaño en píxeles de la pantalla principal.
pub fn main_display_size() -> (u32, u32) {
    // SAFETY: `GetSystemMetrics` no tiene precondiciones.
    let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    (w.max(0) as u32, h.max(0) as u32)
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
}
