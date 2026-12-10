//! Cámaras con Media Foundation: lista las que hay y entrega sus fotogramas como `PixelBuffer`
//! BGRA. El Source Reader convierte lo que dé la cámara (YUY2, NV12, MJPEG…) a RGB32.

use super::cv::PixelBuffer;
use super::video::{init_com, start_media_foundation};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaSource, IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MFCreateAttributes, MFCreateMediaType, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video,
    MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, PWSTR};

/// `MF_SOURCE_READER_FIRST_VIDEO_STREAM` y las banderas de `ReadSample` de mfreadwrite.h.
pub(super) const FIRST_VIDEO_STREAM: u32 = 0xFFFF_FFFC;
const FLAG_ERROR: u32 = 0x1;
const FLAG_END_OF_STREAM: u32 = 0x2;
const FLAG_TYPE_CHANGED: u32 = 0x20;

#[derive(Clone, Debug, PartialEq)]
pub struct Camera {
    /// El enlace simbólico del dispositivo: no cambia entre arranques ni al cambiar de puerto USB.
    pub id: String,
    pub name: String,
}

fn string_attr(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let (mut text, mut len) = (PWSTR::null(), 0u32);
    // SAFETY: `text` recibe una cadena de COM que se libera abajo; `len` es local.
    unsafe {
        activate.GetAllocatedString(key, &mut text, &mut len).ok()?;
        let value = String::from_utf16_lossy(std::slice::from_raw_parts(text.0, len as usize));
        CoTaskMemFree(Some(text.0.cast()));
        Some(value)
    }
}

fn devices() -> Vec<IMFActivate> {
    start_media_foundation();
    let mut attributes = None;
    // SAFETY: `attributes` recibe el objeto; la lista que devuelve `MFEnumDeviceSources` se copia a un
    // vector y se libera con `CoTaskMemFree`.
    unsafe {
        if MFCreateAttributes(&mut attributes, 1).is_err() {
            return Vec::new();
        }
        let Some(attributes) = attributes else { return Vec::new() };
        if attributes.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID).is_err() {
            return Vec::new();
        }
        let (mut list, mut count) = (std::ptr::null_mut(), 0u32);
        if MFEnumDeviceSources(&attributes, &mut list, &mut count).is_err() || list.is_null() {
            return Vec::new();
        }
        let found = std::slice::from_raw_parts(list, count as usize).iter().flatten().cloned().collect();
        CoTaskMemFree(Some(list.cast()));
        found
    }
}

/// Cámaras conectadas, en el orden del sistema.
pub fn list() -> Vec<Camera> {
    devices()
        .iter()
        .filter_map(|activate| {
            let id = string_attr(activate, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)?;
            let name = string_attr(activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME).unwrap_or_else(|| id.clone());
            Some(Camera { id, name })
        })
        .collect()
}

/// El lector y la fuente que pasan al hilo de lectura.
struct Opened {
    reader: IMFSourceReader,
    source: IMFMediaSource,
}

// SAFETY: los objetos de Media Foundation son agile y desde que pasan al hilo solo los usa él.
unsafe impl Send for Opened {}

impl Opened {
    fn parts(&self) -> (&IMFSourceReader, &IMFMediaSource) {
        (&self.reader, &self.source)
    }
}

/// Una cámara abierta. Deja de entregar fotogramas al soltarla.
pub struct CameraSession {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CameraSession {
    /// Abre la cámara `id`. `on_frame` se llama en un hilo propio por cada fotograma: debe volver enseguida.
    pub fn start(id: &str, on_frame: impl Fn(PixelBuffer) + Send + 'static) -> Result<Self, String> {
        start_media_foundation();
        let activate = devices()
            .into_iter()
            .find(|a| string_attr(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK).as_deref() == Some(id))
            .ok_or_else(|| format!("la cámara {id} ya no está conectada"))?;
        // SAFETY: `activate` es un dispositivo de captura que acaba de dar la enumeración.
        let source: IMFMediaSource = unsafe { activate.ActivateObject() }.map_err(|e| format!("abrir la cámara: {e}"))?;
        let reader = match open_reader(&source) {
            Ok(reader) => reader,
            Err(e) => {
                // SAFETY: la fuente es nuestra y no se va a usar más.
                unsafe { let _ = source.Shutdown(); }
                return Err(e);
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let opened = Opened { reader, source };
        let thread = std::thread::Builder::new()
            .name("midulive-camera".into())
            .spawn(move || {
                init_com();
                let (reader, source) = opened.parts();
                read_loop(reader, &flag, &on_frame);
                // SAFETY: el hilo ya no usa la fuente.
                unsafe { let _ = source.Shutdown(); }
            })
            .map_err(|e| format!("hilo de la cámara: {e}"))?;
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for CameraSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// El lector, con la conversión de formato y de tamaño activada y la salida en RGB32.
fn open_reader(source: &IMFMediaSource) -> Result<IMFSourceReader, String> {
    let fail = |what: &str, e: windows::core::Error| format!("{what}: {e}");
    // SAFETY: objetos de MF locales; todas las llamadas reciben referencias válidas.
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1).map_err(|e| fail("atributos", e))?;
        let attributes = attributes.ok_or("atributos vacíos")?;
        attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1).map_err(|e| fail("atributos", e))?;
        let reader = MFCreateSourceReaderFromMediaSource(source, &attributes).map_err(|e| fail("lector", e))?;
        let wanted = MFCreateMediaType().map_err(|e| fail("tipo de medio", e))?;
        wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| fail("tipo de medio", e))?;
        wanted.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).map_err(|e| fail("tipo de medio", e))?;
        reader.SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &wanted).map_err(|e| fail("formato de salida", e))?;
        Ok(reader)
    }
}

/// Ancho, alto y paso de fila (negativo: la imagen viene de abajo arriba) de lo que entrega el lector.
pub(super) fn output_layout(reader: &IMFSourceReader) -> Option<(usize, usize, i32)> {
    // SAFETY: lecturas de atributos sobre el tipo de medio vigente.
    unsafe {
        let media = reader.GetCurrentMediaType(FIRST_VIDEO_STREAM).ok()?;
        let size = media.GetUINT64(&MF_MT_FRAME_SIZE).ok()?;
        let (width, height) = ((size >> 32) as usize, (size & 0xFFFF_FFFF) as usize);
        // RGB32 sin paso declarado es de abajo arriba.
        let stride = media.GetUINT32(&MF_MT_DEFAULT_STRIDE).map_or(-((width * 4) as i32), |s| s as i32);
        (width > 0 && height > 0).then_some((width, height, stride))
    }
}

fn read_loop(reader: &IMFSourceReader, stop: &AtomicBool, on_frame: &dyn Fn(PixelBuffer)) {
    let mut layout = output_layout(reader);
    while !stop.load(Ordering::Relaxed) {
        let (mut flags, mut sample) = (0u32, None);
        // SAFETY: las salidas son variables locales; la lectura sincrónica vuelve con el siguiente fotograma.
        let read = unsafe { reader.ReadSample(FIRST_VIDEO_STREAM, 0, None, Some(&mut flags), None, Some(&mut sample)) };
        if read.is_err() || flags & (FLAG_ERROR | FLAG_END_OF_STREAM) != 0 {
            log::warn!("La cámara dejó de entregar fotogramas");
            return;
        }
        if flags & FLAG_TYPE_CHANGED != 0 {
            layout = output_layout(reader);
        }
        let (Some(sample), Some((width, height, stride))) = (sample, layout) else { continue };
        // SAFETY: el búfer se bloquea, se copia y se desbloquea dentro del bloque.
        let frame = unsafe {
            let Ok(buffer) = sample.ConvertToContiguousBuffer() else { continue };
            let (mut data, mut len) = (std::ptr::null_mut::<u8>(), 0u32);
            if buffer.Lock(&mut data, None, Some(&mut len)).is_err() {
                continue;
            }
            let frame = copy_frame(std::slice::from_raw_parts(data, len as usize), width, height, stride);
            let _ = buffer.Unlock();
            frame
        };
        if let Some(frame) = frame {
            on_frame(frame);
        }
    }
}

/// Copia RGB32 (la X es basura) a BGRA opaco de arriba abajo.
pub(super) fn copy_frame(data: &[u8], width: usize, height: usize, stride: i32) -> Option<PixelBuffer> {
    let pitch = stride.unsigned_abs() as usize;
    if pitch < width * 4 || data.len() < pitch * height {
        return None;
    }
    let mut out = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let row = if stride < 0 { height - 1 - y } else { y };
        out.extend(data[row * pitch..][..width * 4].chunks_exact(4).flat_map(|p| [p[0], p[1], p[2], 255]));
    }
    PixelBuffer::from_bgra(width, height, width * 4, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn listing_cameras_never_panics_and_ids_are_unique() {
        let cameras = list();
        let mut ids: Vec<_> = cameras.iter().map(|c| &c.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), cameras.len());
        assert!(cameras.iter().all(|c| !c.id.is_empty() && !c.name.is_empty()));
    }

    #[test]
    fn a_missing_camera_is_an_error() {
        assert!(CameraSession::start("no-existe", |_| {}).is_err());
    }

    #[test]
    fn bottom_up_frames_are_flipped_and_made_opaque() {
        // 1×2: la primera fila de memoria es la de abajo.
        let data = [1, 2, 3, 0, 4, 5, 6, 0];
        let up = copy_frame(&data, 1, 2, -4).unwrap();
        let down = copy_frame(&data, 1, 2, 4).unwrap();
        let pixels = |f: &PixelBuffer| f.lock_read().unwrap().plane(0).unwrap().data.to_vec();
        assert_eq!(pixels(&up), [4, 5, 6, 255, 1, 2, 3, 255]);
        assert_eq!(pixels(&down), [1, 2, 3, 255, 4, 5, 6, 255]);
        assert!(copy_frame(&data[..4], 1, 2, 4).is_none(), "datos cortos");
    }

    #[test]
    #[ignore = "necesita una cámara: cargo test -p midulive-platform -- --ignored"]
    fn the_first_camera_delivers_frames() {
        let camera = list().into_iter().next().expect("una cámara conectada");
        let (tx, rx) = std::sync::mpsc::channel();
        let _session = CameraSession::start(&camera.id, move |frame| {
            let _ = tx.send(frame);
        })
        .expect("abrir");
        let frame = rx.recv_timeout(Duration::from_secs(10)).expect("llega un fotograma");
        assert!(frame.width() > 0 && frame.height() > 0);
    }
}
