//! Archivos de vídeo con el Source Reader de Media Foundation: entrega los fotogramas como
//! `PixelBuffer` BGRA y el audio como estéreo `f32` a 48 kHz, cada uno con su hora de presentación.

use super::camera::{FIRST_VIDEO_STREAM, copy_frame, output_layout};
use super::cv::PixelBuffer;
use super::video::start_media_foundation;
use windows::Win32::Media::MediaFoundation::{
    IMFSourceReader, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_PD_DURATION,
    MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MFAudioFormat_Float,
    MFCreateAttributes, MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video,
    MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{GUID, HSTRING};

/// `MF_SOURCE_READER_ANY_STREAM`, `MF_SOURCE_READER_MEDIASOURCE` y las banderas de `ReadSample`.
const ANY_STREAM: u32 = 0xFFFF_FFFE;
const MEDIA_SOURCE: u32 = 0xFFFF_FFFF;
const FLAG_ERROR: u32 = 0x1;
const FLAG_END_OF_STREAM: u32 = 0x2;
const FLAG_TYPE_CHANGED: u32 = 0x20;
const FLAG_STREAM_TICK: u32 = 0x100;
pub const SAMPLE_RATE: u32 = 48_000;

/// Lo que sale de leer el archivo.
pub enum Item {
    /// Fotograma y su hora de presentación (en nanosegundos).
    Video(PixelBuffer, u64),
    /// Muestras estéreo intercaladas y la hora de la primera (en nanosegundos).
    Audio(Vec<f32>, u64),
    /// Llegó al final.
    End,
}

pub struct VideoFile {
    reader: IMFSourceReader,
    video: Option<u32>,
    audio: Option<u32>,
    layout: Option<(usize, usize, i32)>,
    duration_ns: u64,
}

// SAFETY: el lector de Media Foundation es agile y se usa desde un hilo a la vez (`&mut self`).
unsafe impl Send for VideoFile {}

impl VideoFile {
    pub fn open(path: &str) -> Result<Self, String> {
        start_media_foundation();
        let fail = |what: &str, e: windows::core::Error| format!("{what}: {e}");
        // SAFETY: objetos de MF locales; las llamadas reciben referencias válidas.
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1).map_err(|e| fail("atributos", e))?;
            let attributes = attributes.ok_or("atributos vacíos")?;
            attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1).map_err(|e| fail("atributos", e))?;
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path), &attributes).map_err(|e| fail("abrir el vídeo", e))?;
            let (mut video, mut audio) = (None, None);
            for index in 0u32..32 {
                let Ok(native) = reader.GetNativeMediaType(index, 0) else { break };
                match native.GetGUID(&MF_MT_MAJOR_TYPE) {
                    Ok(kind) if kind == MFMediaType_Video && video.is_none() => video = Some(index),
                    Ok(kind) if kind == MFMediaType_Audio && audio.is_none() => audio = Some(index),
                    _ => {}
                }
            }
            let _ = reader.SetStreamSelection(ANY_STREAM, false);
            if let Some(index) = video {
                let media = MFCreateMediaType().map_err(|e| fail("tipo de medio", e))?;
                media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| fail("tipo de medio", e))?;
                media.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).map_err(|e| fail("tipo de medio", e))?;
                reader.SetCurrentMediaType(index, None, &media).map_err(|e| fail("formato de vídeo", e))?;
                reader.SetStreamSelection(index, true).map_err(|e| fail("pista de vídeo", e))?;
            }
            if let Some(index) = audio {
                match float_stereo().and_then(|media| reader.SetCurrentMediaType(index, None, &media)) {
                    Ok(()) => {
                        let _ = reader.SetStreamSelection(index, true);
                    }
                    Err(e) => {
                        log::warn!("El audio del vídeo no se puede convertir: {e}");
                        audio = None;
                    }
                }
            }
            if video.is_none() && audio.is_none() {
                return Err("el archivo no tiene vídeo ni audio".into());
            }
            let duration_ns = reader
                .GetPresentationAttribute(MEDIA_SOURCE, &MF_PD_DURATION)
                .ok()
                .and_then(|v: PROPVARIANT| u64::try_from(&v).ok())
                .map_or(0, |hns| hns.saturating_mul(100));
            let mut file = Self { reader, video, audio, layout: None, duration_ns };
            file.layout = file.video.and_then(|_| output_layout(&file.reader));
            Ok(file)
        }
    }

    /// Duración en nanosegundos; 0 si el archivo no la declara.
    pub fn duration_ns(&self) -> u64 {
        self.duration_ns
    }

    pub fn has_video(&self) -> bool {
        self.video.is_some()
    }

    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    /// Vuelve al principio del archivo.
    pub fn rewind(&mut self) -> Result<(), String> {
        let start = PROPVARIANT::from(0i64);
        // SAFETY: `start` vive durante la llamada; GUID_NULL pide la unidad de 100 ns.
        unsafe { self.reader.SetCurrentPosition(&GUID::zeroed(), &start) }.map_err(|e| format!("volver al principio: {e}"))
    }

    /// El siguiente fotograma o bloque de audio, el que toque en el archivo.
    pub fn read(&mut self) -> Result<Item, String> {
        loop {
            let (mut index, mut flags, mut time, mut sample) = (0u32, 0u32, 0i64, None);
            // SAFETY: las salidas son variables locales; la lectura es sincrónica.
            unsafe {
                self.reader
                    .ReadSample(ANY_STREAM, 0, Some(&mut index), Some(&mut flags), Some(&mut time), Some(&mut sample))
                    .map_err(|e| format!("leer el vídeo: {e}"))?;
            }
            if flags & FLAG_ERROR != 0 {
                return Err("el lector de vídeo falló".into());
            }
            if flags & FLAG_END_OF_STREAM != 0 && sample.is_none() {
                return Ok(Item::End);
            }
            if flags & FLAG_TYPE_CHANGED != 0 && Some(index) == self.video {
                self.layout = output_layout(&self.reader);
            }
            let Some(sample) = sample else {
                if flags & FLAG_STREAM_TICK != 0 {
                    continue;
                }
                continue;
            };
            let ns = (time.max(0) as u64).saturating_mul(100);
            // SAFETY: el búfer se bloquea, se copia y se desbloquea dentro del bloque.
            let data = unsafe {
                let Ok(buffer) = sample.ConvertToContiguousBuffer() else { continue };
                let (mut ptr, mut len) = (std::ptr::null_mut::<u8>(), 0u32);
                if buffer.Lock(&mut ptr, None, Some(&mut len)).is_err() {
                    continue;
                }
                let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
                let _ = buffer.Unlock();
                bytes
            };
            if Some(index) == self.video {
                let Some((width, height, stride)) = self.layout else { continue };
                if let Some(frame) = copy_frame(&data, width, height, stride) {
                    return Ok(Item::Video(frame, ns));
                }
            } else if Some(index) == self.audio {
                let samples = data.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
                return Ok(Item::Audio(samples, ns));
            }
        }
    }
}

fn float_stereo() -> windows::core::Result<windows::Win32::Media::MediaFoundation::IMFMediaType> {
    // SAFETY: tipo de medio local con atributos escalares.
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        media.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
        media.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
        media.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)?;
        media.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
        media.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 8)?;
        media.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, SAMPLE_RATE * 8)?;
        Ok(media)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Un clip de prueba de `seconds` s con imagen (rojo) y un tono, o `None` sin ffmpeg.
    fn clip(name: &str, seconds: u32, audio: bool) -> Option<std::path::PathBuf> {
        let path = std::env::temp_dir().join(format!("midulive-{name}-{}.mp4", std::process::id()));
        let mut command = Command::new("ffmpeg");
        command.args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", &format!("color=c=red:s=320x180:r=30:d={seconds}")]);
        if audio {
            command.args(["-f", "lavfi", "-i", &format!("sine=frequency=440:sample_rate=44100:duration={seconds}")]);
        }
        command.args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-shortest"]);
        if audio {
            command.args(["-c:a", "aac"]);
        }
        command.arg(&path);
        command.status().ok().filter(|s| s.success()).map(|_| path)
    }

    #[test]
    fn a_missing_file_is_an_error() {
        assert!(VideoFile::open("C:/no/existe.mp4").is_err());
    }

    #[test]
    fn it_reads_red_frames_stereo_audio_and_the_end() {
        let Some(path) = clip("read", 1, true) else { return };
        let mut file = VideoFile::open(path.to_str().unwrap()).unwrap();
        assert!(file.has_video() && file.has_audio());
        assert!((900_000_000..1_200_000_000).contains(&file.duration_ns()), "{}", file.duration_ns());
        let (mut frames, mut samples, mut last_video) = (0, 0usize, 0u64);
        let mut first = None;
        loop {
            match file.read().unwrap() {
                Item::Video(frame, ns) => {
                    assert!(ns >= last_video, "las horas no retroceden");
                    last_video = ns;
                    frames += 1;
                    first.get_or_insert(frame);
                }
                Item::Audio(data, _) => samples += data.len() / 2,
                Item::End => break,
            }
        }
        assert!((25..=35).contains(&frames), "unos 30 fotogramas: {frames}");
        assert!((44_000..=52_000).contains(&samples), "un segundo a 48 kHz: {samples}");
        let first = first.unwrap();
        let lock = first.lock_read().unwrap();
        let px = &lock.plane(0).unwrap().data[..4];
        assert!(px[2] > 200 && px[1] < 60 && px[0] < 60 && px[3] == 255, "rojo opaco, de arriba abajo: {px:?}");
        drop(lock);
        file.rewind().unwrap();
        assert!(matches!(file.read().unwrap(), Item::Video(..) | Item::Audio(..)), "se puede volver a leer");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_clip_without_audio_has_only_video() {
        let Some(path) = clip("silent", 1, false) else { return };
        let file = VideoFile::open(path.to_str().unwrap()).unwrap();
        assert!(file.has_video() && !file.has_audio());
        let _ = std::fs::remove_file(path);
    }
}
