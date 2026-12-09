//! Pantallas conectadas.

use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CMONITORS};

/// Identificadores de las pantallas activas (1, 2, 3…).
pub fn active_displays() -> Vec<u32> {
    // SAFETY: `GetSystemMetrics` no tiene precondiciones.
    let count = unsafe { GetSystemMetrics(SM_CMONITORS) };
    (1..=count.max(1) as u32).collect()
}

/// Identificador estable de la pantalla `id` para guardarlo en la configuración.
pub fn display_uuid(id: u32) -> String {
    format!("display-{id}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn at_least_one_display() {
        assert!(!super::active_displays().is_empty());
    }
}
