//! Fotogramas de vídeo. Pueden estar en memoria (BGRA) o en una textura de la GPU; los de la GPU solo
//! bajan a memoria si alguien los lee con `lock_read`.

use super::gpu::GpuImage;
use std::sync::{Arc, OnceLock};

/// Código del formato BGRA de 8 bits (`'BGRA'`), el mismo valor que usa CoreVideo.
pub const PIXEL_FORMAT_BGRA: u32 = 0x4247_5241;

/// Fotograma BGRA inmutable y barato de clonar.
#[derive(Clone, Debug)]
pub struct PixelBuffer {
    width: usize,
    height: usize,
    storage: Storage,
}

#[derive(Clone, Debug)]
enum Storage {
    /// `uploaded`: la textura en que se subió la primera vez que un shader la pidió.
    Cpu { stride: usize, data: Arc<[u8]>, uploaded: Arc<OnceLock<Option<Arc<GpuImage>>>> },
    Gpu(Arc<GpuImage>),
}

impl PixelBuffer {
    /// `None` si `data` no cubre `height` filas de `stride` bytes con al menos `width` píxeles por fila.
    pub fn from_bgra(width: usize, height: usize, stride: usize, data: Vec<u8>) -> Option<Self> {
        let row_ok = stride >= width.checked_mul(4)?;
        let size_ok = stride.checked_mul(height).is_some_and(|needed| data.len() >= needed);
        (row_ok && size_ok).then(|| Self { width, height, storage: Storage::Cpu { stride, data: data.into(), uploaded: Arc::default() } })
    }

    /// Un fotograma que vive en la GPU.
    pub fn from_gpu(image: GpuImage) -> Self {
        Self { width: image.width, height: image.height, storage: Storage::Gpu(Arc::new(image)) }
    }

    /// La textura, si el fotograma está en la GPU.
    pub fn gpu_image(&self) -> Option<&Arc<GpuImage>> {
        match &self.storage {
            Storage::Gpu(image) => Some(image),
            Storage::Cpu { .. } => None,
        }
    }

    /// Los píxeles y el paso entre filas; un fotograma de la GPU se baja la primera vez.
    fn bytes(&self) -> Option<(&[u8], usize)> {
        match &self.storage {
            Storage::Cpu { stride, data, .. } => Some((data, *stride)),
            Storage::Gpu(image) => image.cpu_bytes().map(|bytes| (bytes, self.width * 4)),
        }
    }

    /// La imagen como textura de la GPU: la propia, o la de memoria subida la primera vez.
    pub fn gpu_texture(&self, gpu: &super::gpu::Gpu) -> Option<Arc<GpuImage>> {
        match &self.storage {
            Storage::Gpu(image) => Some(image.clone()),
            Storage::Cpu { stride, data, uploaded } => uploaded
                .get_or_init(|| GpuImage::upload(gpu, self.width, self.height, *stride, data).map(Arc::new))
                .clone(),
        }
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// Identifica el contenido: dos clones del mismo fotograma comparten identificador.
    pub fn id(&self) -> usize {
        match &self.storage {
            Storage::Cpu { data, .. } => data.as_ptr() as usize,
            Storage::Gpu(image) => Arc::as_ptr(image) as usize,
        }
    }

    /// Los píxeles BGRA sin relleno al final de cada fila (`width * 4` bytes por fila).
    pub fn to_tight_bgra(&self) -> Vec<u8> {
        let row = self.width * 4;
        let mut out = Vec::with_capacity(row * self.height);
        if let Some((data, stride)) = self.bytes() {
            for y in 0..self.height {
                out.extend_from_slice(&data[y * stride..y * stride + row]);
            }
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
        let (data, stride) = self.bytes()?;
        Some(ReadLock { data, stride })
    }
}

pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: usize,
}

pub struct ReadLock<'a> {
    data: &'a [u8],
    stride: usize,
}

impl ReadLock<'_> {
    pub fn plane(&self, index: usize) -> Option<Plane<'_>> {
        (index == 0).then_some(Plane { data: self.data, stride: self.stride })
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
