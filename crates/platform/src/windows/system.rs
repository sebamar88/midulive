//! Datos del sistema operativo.

use windows::Win32::Globalization::GetUserDefaultLocaleName;

/// `LOCALE_NAME_MAX_LENGTH` de winnls.h, con el nulo final.
const LOCALE_NAME_MAX_LENGTH: usize = 85;

/// Idiomas preferidos del usuario, el primero el principal (por ejemplo `es-ES`).
pub fn preferred_languages() -> Vec<String> {
    let mut buffer = [0u16; LOCALE_NAME_MAX_LENGTH];
    // SAFETY: el búfer es local y la API recibe su longitud real.
    let len = unsafe { GetUserDefaultLocaleName(&mut buffer) };
    if len <= 1 {
        return Vec::new();
    }
    vec![String::from_utf16_lossy(&buffer[..len as usize - 1])]
}

/// Versión del sistema y el nombre de su versión. Sin nombre de versión en Windows.
pub fn os_description() -> (String, &'static str) {
    ("Windows".to_string(), "unknown")
}

/// Presión térmica del sistema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thermal {
    Nominal,
    Fair,
    Serious,
    Critical,
}

/// Estado térmico y modo de bajo consumo. Windows no expone el primero de forma
/// sencilla: siempre `Nominal` y sin ahorro de energía.
pub fn power_state() -> (Thermal, bool) {
    (Thermal::Nominal, false)
}

#[cfg(test)]
mod tests {
    #[test]
    fn locale_has_no_nul() {
        for language in super::preferred_languages() {
            assert!(!language.contains('\0'));
        }
    }
}

/// Bytes libres para el usuario en el disco que contiene `path`; `None` si no se puede saber.
pub fn free_disk_bytes(path: &std::path::Path) -> Option<u64> {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::HSTRING;
    let mut free = 0u64;
    // SAFETY: `free` es una variable local y la ruta vive durante la llamada.
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(path.as_os_str()), Some(&mut free), None, None) }.ok()?;
    Some(free)
}

#[cfg(test)]
mod disk_tests {
    #[test]
    fn the_temp_disk_reports_free_space() {
        assert!(super::free_disk_bytes(&std::env::temp_dir()).is_some_and(|b| b > 0));
        
    }
}
