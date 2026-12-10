//! Escalado de fotogramas BGRA en CPU: el compositor de Windows todavía no existe y la emisión
//! necesita la imagen al tamaño del lienzo.

use crate::engine::sys::PixelBuffer;

/// Ajusta `src` al tamaño `width`×`height` conservando la proporción, con barras negras.
/// Vecino más cercano: barato, y suficiente mientras no haya compositor en GPU.
pub fn fit(src: &PixelBuffer, width: usize, height: usize) -> Option<PixelBuffer> {
    if src.width() == width && src.height() == height {
        return Some(src.clone());
    }
    let (sw, sh) = (src.width(), src.height());
    if sw == 0 || sh == 0 || width == 0 || height == 0 {
        return None;
    }
    // Tamaño de la imagen dentro del lienzo.
    let scale = (width as f64 / sw as f64).min(height as f64 / sh as f64);
    let (dw, dh) = (((sw as f64 * scale) as usize).clamp(1, width), ((sh as f64 * scale) as usize).clamp(1, height));
    let (ox, oy) = ((width - dw) / 2, (height - dh) / 2);
    let lock = src.lock_read()?;
    let plane = lock.plane(0)?;
    let mut out = vec![0u8; width * height * 4];
    for px in out.chunks_exact_mut(4) {
        px[3] = 255;
    }
    let columns: Vec<usize> = (0..dw).map(|x| (x * sw / dw).min(sw - 1) * 4).collect();
    for y in 0..dh {
        let row = &plane.data[(y * sh / dh).min(sh - 1) * plane.stride..];
        let dst = &mut out[((oy + y) * width + ox) * 4..][..dw * 4];
        for (x, px) in dst.chunks_exact_mut(4).enumerate() {
            px.copy_from_slice(&row[columns[x]..columns[x] + 4]);
        }
    }
    PixelBuffer::from_bgra(width, height, width * 4, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: usize, height: usize, bgra: [u8; 4]) -> PixelBuffer {
        PixelBuffer::from_bgra(width, height, width * 4, bgra.repeat(width * height)).unwrap()
    }

    fn pixel(frame: &PixelBuffer, x: usize, y: usize) -> [u8; 4] {
        let lock = frame.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        plane.data[y * plane.stride + x * 4..][..4].try_into().unwrap()
    }

    #[test]
    fn same_size_is_untouched() {
        let frame = solid(8, 4, [1, 2, 3, 255]);
        let fitted = fit(&frame, 8, 4).unwrap();
        assert_eq!(pixel(&fitted, 7, 3), [1, 2, 3, 255]);
    }

    #[test]
    fn a_wide_source_gets_bars_above_and_below() {
        let fitted = fit(&solid(40, 10, [9, 9, 9, 255]), 20, 20).unwrap();
        assert_eq!((fitted.width(), fitted.height()), (20, 20));
        assert_eq!(pixel(&fitted, 10, 0), [0, 0, 0, 255], "barra superior");
        assert_eq!(pixel(&fitted, 10, 10), [9, 9, 9, 255], "imagen");
        assert_eq!(pixel(&fitted, 10, 19), [0, 0, 0, 255], "barra inferior");
    }

    #[test]
    fn a_tall_source_gets_bars_on_the_sides() {
        let fitted = fit(&solid(10, 40, [9, 9, 9, 255]), 20, 20).unwrap();
        assert_eq!(pixel(&fitted, 0, 10), [0, 0, 0, 255]);
        assert_eq!(pixel(&fitted, 10, 10), [9, 9, 9, 255]);
    }

    #[test]
    fn upscaling_keeps_the_picture() {
        let fitted = fit(&solid(2, 2, [5, 6, 7, 255]), 8, 8).unwrap();
        assert_eq!(pixel(&fitted, 7, 7), [5, 6, 7, 255]);
    }
}
