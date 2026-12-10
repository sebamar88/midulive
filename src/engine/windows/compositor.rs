//! Medidas que la UI y el importador piden al compositor.

pub use super::core::countdown_size;

/// Tamaño de una imagen en disco.
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    let (w, h) = image::image_dimensions(path.strip_prefix("file:///").unwrap_or(path)).ok()?;
    Some((w as f32, h as f32))
}
