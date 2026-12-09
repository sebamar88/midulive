//! Pintado de la vista previa en Windows: el fotograma BGRA de la captura se sube a
//! GPUI como imagen. En macOS se pinta la superficie IOSurface directamente.

use crate::engine::sys::PixelBuffer;
use gpui_kit::{App, Bounds, Corners, Pixels, RenderImage, Window};
use std::sync::Arc;

/// Última imagen subida por lienzo, para no convertirla otra vez si el fotograma no ha cambiado.
#[derive(Default)]
pub struct PreviewImages {
    slots: [Option<(usize, Arc<RenderImage>)>; 2],
}

fn image_of(frame: &PixelBuffer) -> Option<Arc<RenderImage>> {
    let (w, h) = (u32::try_from(frame.width()).ok()?, u32::try_from(frame.height()).ok()?);
    // GPUI espera BGRA; `RgbaImage` solo es el contenedor de los bytes.
    let pixels = image::RgbaImage::from_raw(w, h, frame.to_tight_bgra())?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

static IMAGES: std::sync::LazyLock<parking_lot::Mutex<PreviewImages>> = std::sync::LazyLock::new(Default::default);

/// Pinta `frame` en `bounds`. `slot` es 0 para el lienzo principal y 1 para el vertical.
pub fn paint(slot: usize, bounds: Bounds<Pixels>, frame: &PixelBuffer, window: &mut Window, cx: &mut App) {
    IMAGES.lock().paint(slot, bounds, frame, window, cx);
}

impl PreviewImages {
    fn paint(&mut self, slot: usize, bounds: Bounds<Pixels>, frame: &PixelBuffer, window: &mut Window, cx: &mut App) {
        let reuse = self.slots[slot].as_ref().filter(|(id, _)| *id == frame.id()).map(|(_, image)| image.clone());
        let image = match reuse.or_else(|| image_of(frame)) {
            Some(image) => image,
            None => return,
        };
        if self.slots[slot].as_ref().is_none_or(|(id, _)| *id != frame.id()) {
            if let Some((_, old)) = self.slots[slot].replace((frame.id(), image.clone())) {
                cx.drop_image(old, Some(window));
            }
        }
        let _ = window.paint_image(bounds, bounds, Corners::default(), image, 0, false);
    }
}
