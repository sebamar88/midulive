//! Medidas que la UI pide al compositor. El compositor D3D11 todavía no existe.

use crate::config::Countdown;

/// Tamaño de una imagen en disco.
pub fn image_size(_path: &str) -> Option<(f32, f32)> {
    None
}

/// Tamaño del texto de una cuenta atrás.
pub fn countdown_size(_countdown: &Countdown) -> Option<(f32, f32)> {
    None
}
