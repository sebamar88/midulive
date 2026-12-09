//! Fotogramas de vídeo en memoria. En Windows son búferes BGRA en CPU: el
//! compositor D3D11 los sustituirá por texturas cuando exista.

use std::sync::Arc;

/// Código del formato BGRA de 8 bits (`'BGRA'`), el mismo valor que usa CoreVideo.
pub const PIXEL_FORMAT_BGRA: u32 = 0x4247_5241;

/// Fotograma BGRA inmutable y barato de clonar.
#[derive(Clone, Debug)]
pub struct PixelBuffer {
    width: usize,
    height: usize,
    stride: usize,
    data: Arc<[u8]>,
}

impl PixelBuffer {
    /// `None` si `data` no cubre `height` filas de `stride` bytes con al menos `width` píxeles por fila.
    pub fn from_bgra(width: usize, height: usize, stride: usize, data: Vec<u8>) -> Option<Self> {
        let row_ok = stride >= width.checked_mul(4)?;
        let size_ok = stride.checked_mul(height).is_some_and(|needed| data.len() >= needed);
        (row_ok && size_ok).then(|| Self { width, height, stride, data: data.into() })
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// Identifica el contenido: dos clones del mismo fotograma comparten identificador.
    pub fn id(&self) -> usize {
        self.data.as_ptr() as usize
    }

    /// Los píxeles BGRA sin relleno al final de cada fila (`width * 4` bytes por fila).
    pub fn to_tight_bgra(&self) -> Vec<u8> {
        let row = self.width * 4;
        let mut out = Vec::with_capacity(row * self.height);
        for y in 0..self.height {
            out.extend_from_slice(&self.data[y * self.stride..y * self.stride + row]);
        }
        out
    }

    pub fn pixel_format(&self) -> u32 {
        PIXEL_FORMAT_BGRA
    }

    pub fn is_planar(&self) -> bool {
        false
    }

    pub fn lock_read(&self) -> Option<ReadLock<'_>> {
        Some(ReadLock { buffer: self })
    }
}

pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
}

pub struct ReadLock<'a> {
    buffer: &'a PixelBuffer,
}

impl ReadLock<'_> {
    pub fn plane(&self, index: usize) -> Option<Plane<'_>> {
        (index == 0).then_some(Plane { data: &self.buffer.data, stride: self.buffer.stride })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_bgra_rejects_short_data() {
        assert!(PixelBuffer::from_bgra(2, 2, 8, vec![0; 15]).is_none());
        assert!(PixelBuffer::from_bgra(2, 2, 7, vec![0; 16]).is_none());
        assert!(PixelBuffer::from_bgra(2, 2, 8, vec![0; 16]).is_some());
    }

    #[test]
    fn to_tight_bgra_drops_row_padding() {
        // 1 píxel por fila, 8 bytes de stride: los 4 últimos de cada fila son relleno.
        let buffer = PixelBuffer::from_bgra(1, 2, 8, vec![1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 0, 0, 0, 0]).unwrap();
        assert_eq!(buffer.to_tight_bgra(), vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn clones_share_an_id() {
        let buffer = PixelBuffer::from_bgra(1, 1, 4, vec![0; 4]).unwrap();
        assert_eq!(buffer.id(), buffer.clone().id());
        assert_ne!(buffer.id(), PixelBuffer::from_bgra(1, 1, 4, vec![0; 4]).unwrap().id());
    }

    #[test]
    fn plane_exposes_stride_and_data() {
        let buffer = PixelBuffer::from_bgra(1, 2, 4, vec![1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let lock = buffer.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        assert_eq!((plane.stride, plane.data.len()), (4, 8));
        assert!(lock.plane(1).is_none());
    }
}
