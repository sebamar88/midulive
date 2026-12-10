//! Codificador AAC-LC con el MFT de Media Foundation. Entrega tramas AAC crudas (sin ADTS):
//! el `AudioSpecificConfig` de AAC-LC estéreo lo escribe la cabecera FLV.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::Once;
use windows::Win32::Media::MediaFoundation::{
    IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_VERSION,
    MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio,
    MFSTARTUP_FULL, MFStartup, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
};
use windows::core::GUID;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};

/// `CLSID_AACMFTEncoder` de wmcodecdsp.h (el crate `windows` no lo define).
const CLSID_AAC_MFT_ENCODER: GUID = GUID::from_u128(0x93af0c51_2275_45d2_a35b_f2ba21caed00);
/// `paramErr`: el mismo código de error que devuelve el backend de macOS para parámetros inválidos.
const PARAM_ERR: i32 = -50;
/// Retardo del codificador en frames (AAC-LC). Es el valor típico; el motor lo usa para alinear el PTS.
const LEADING_FRAMES: u32 = 2112;
/// Bitrates estéreo que acepta el MFT de AAC, en kbps.
const SUPPORTED_KBPS: [u32; 4] = [96, 128, 160, 192];

pub struct AacEncoder {
    transform: IMFTransform,
    sample_rate: u32,
    output_rate: u32,
    frames_per_packet: u32,
    /// Posición fraccionaria de lectura al convertir de `sample_rate` a `output_rate`, y el último frame visto.
    position: f64,
    previous: [f32; 2],
    ready: VecDeque<Vec<u8>>,
    current: Vec<u8>,
    /// Marca de tiempo (en intervalos de 100 ns) de la siguiente muestra de entrada: el MFT la exige.
    time: i64,
}

// SAFETY: el MFT no está ligado a un hilo (es del tipo «both») y todos los usos pasan por
// `&mut self`, nunca desde dos hilos a la vez.
unsafe impl Send for AacEncoder {}

/// COM es por hilo: se crea en uno y se codifica en el del mezclador.
fn init_com() {
    thread_local! {
        // SAFETY: si el hilo ya tenía COM iniciado de otro modo, el error se ignora.
        static COM: () = unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); };
    }
    COM.with(|_| {});
}

fn start_media_foundation() {
    init_com();
    static START: Once = Once::new();
    START.call_once(|| {
        // SAFETY: inicializa Media Foundation una sola vez.
        unsafe {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        }
    });
}

fn hr(e: windows::core::Error) -> i32 {
    e.code().0
}

fn snap_bitrate(bitrate_bps: u32) -> u32 {
    let kbps = bitrate_bps / 1000;
    *SUPPORTED_KBPS.iter().min_by_key(|candidate| candidate.abs_diff(kbps)).expect("lista no vacía")
}

impl AacEncoder {
    /// `frames_per_packet` es el tamaño de bloque de `encode` (1024 en AAC-LC). Si `output_rate` no es
    /// `sample_rate`, el audio se convierte antes de codificar (el MFT solo admite 44,1 y 48 kHz).
    pub fn new(
        sample_rate: u32,
        output_rate: u32,
        channels: u32,
        frames_per_packet: u32,
        bitrate_bps: u32,
    ) -> Result<Self, i32> {
        if !(8_000..=384_000).contains(&sample_rate)
            || !matches!(output_rate, 44_100 | 48_000)
            || channels != 2
            || !(1..=4096).contains(&frames_per_packet)
        {
            return Err(PARAM_ERR);
        }
        start_media_foundation();
        let kbps = snap_bitrate(bitrate_bps);
        // SAFETY: creación y configuración del MFT con objetos propios; los tipos de medio viven hasta que
        // `SetOutputType` y `SetInputType` los copian.
        let transform: IMFTransform = unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_AAC_MFT_ENCODER, None, CLSCTX_INPROC_SERVER).map_err(hr)?;
            let output = MFCreateMediaType().map_err(hr)?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(hr)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).map_err(hr)?;
            output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(hr)?;
            output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, output_rate).map_err(hr)?;
            output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2).map_err(hr)?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, kbps * 1000 / 8).map_err(hr)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).map_err(hr)?; // 0 = tramas crudas
            output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29).map_err(hr)?; // AAC-LC L2
            transform.SetOutputType(0, &output, 0).map_err(hr)?;
            let input = MFCreateMediaType().map_err(hr)?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(hr)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).map_err(hr)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(hr)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, output_rate).map_err(hr)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2).map_err(hr)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4).map_err(hr)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, output_rate * 4).map_err(hr)?;
            transform.SetInputType(0, &input, 0).map_err(hr)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(hr)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(hr)?;
            transform
        };
        Ok(Self {
            transform,
            sample_rate,
            output_rate,
            frames_per_packet,
            position: 0.0,
            previous: [0.0; 2],
            ready: VecDeque::new(),
            current: Vec::new(),
            time: 0,
        })
    }

    /// Frames de retardo del codificador.
    pub fn leading_frames(&self) -> u32 {
        LEADING_FRAMES
    }

    /// PCM estéreo intercalado a `output_rate` en enteros de 16 bits, con interpolación lineal si hay
    /// que cambiar la frecuencia.
    fn to_pcm16(&mut self, pcm: &[f32]) -> Vec<u8> {
        let frames = pcm.len() / 2;
        let to_i16 = |v: f32| (v.clamp(-1.0, 1.0) * 32767.0) as i16;
        let mut out = Vec::with_capacity(frames * 4 + 16);
        if self.sample_rate == self.output_rate {
            for &v in &pcm[..frames * 2] {
                out.extend_from_slice(&to_i16(v).to_le_bytes());
            }
            return out;
        }
        let step = f64::from(self.sample_rate) / f64::from(self.output_rate);
        // `position` cuenta frames desde el último frame del bloque anterior (índice -1).
        let frame = |index: i64, previous: [f32; 2]| -> [f32; 2] {
            if index < 0 { previous } else { [pcm[index as usize * 2], pcm[index as usize * 2 + 1]] }
        };
        let mut position = self.position;
        while position < frames as f64 {
            let base = position.floor();
            let frac = (position - base) as f32;
            let a = frame(base as i64 - 1, self.previous);
            let b = frame((base as i64).min(frames as i64 - 1) , self.previous);
            // `a` es el frame anterior a `base`, `b` el de `base`: se interpola entre ellos.
            for channel in 0..2 {
                out.extend_from_slice(&to_i16(a[channel] + (b[channel] - a[channel]) * frac).to_le_bytes());
            }
            position += step;
        }
        self.position = position - frames as f64;
        if frames > 0 {
            self.previous = [pcm[frames * 2 - 2], pcm[frames * 2 - 1]];
        }
        out
    }

    /// Codifica un bloque de `frames_per_packet` frames estéreo a `sample_rate`. Devuelve una trama AAC
    /// cuando el codificador ya tiene una lista (la primera llamada puede no devolver nada).
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        if pcm.len() != self.frames_per_packet as usize * 2 {
            return Err(PARAM_ERR);
        }
        init_com();
        let bytes = self.to_pcm16(pcm);
        // SAFETY: el búfer y la muestra son nuevos y de este hilo; la memoria bloqueada no se usa tras `Unlock`.
        unsafe {
            let buffer = MFCreateMemoryBuffer(bytes.len() as u32).map_err(hr)?;
            let (mut data, mut max, mut len) = (std::ptr::null_mut(), 0u32, 0u32);
            buffer.Lock(&mut data, Some(&mut max), Some(&mut len)).map_err(hr)?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
            buffer.Unlock().map_err(hr)?;
            buffer.SetCurrentLength(bytes.len() as u32).map_err(hr)?;
            let sample = MFCreateSample().map_err(hr)?;
            sample.AddBuffer(&buffer).map_err(hr)?;
            let duration = (bytes.len() / 4) as i64 * 10_000_000 / i64::from(self.output_rate);
            sample.SetSampleTime(self.time).map_err(hr)?;
            sample.SetSampleDuration(duration).map_err(hr)?;
            self.time += duration;
            self.transform.ProcessInput(0, &sample, 0).map_err(hr)?;
        }
        self.drain()?;
        self.current = self.ready.pop_front().unwrap_or_default();
        Ok((!self.current.is_empty()).then_some(self.current.as_slice()))
    }

    /// Recoge todas las tramas que el MFT tiene listas.
    fn drain(&mut self) -> Result<(), i32> {
        loop {
            // SAFETY: la muestra de salida la crea esta función y se pasa al MFT dentro de un
            // `ManuallyDrop` que se recoge siempre después de la llamada.
            unsafe {
                let size = self.transform.GetOutputStreamInfo(0).map_err(hr)?.cbSize.max(4096);
                let buffer = MFCreateMemoryBuffer(size).map_err(hr)?;
                let sample: IMFSample = MFCreateSample().map_err(hr)?;
                sample.AddBuffer(&buffer).map_err(hr)?;
                let mut output = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(Some(sample)),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let result = self.transform.ProcessOutput(0, &mut output, &mut status);
                let produced = ManuallyDrop::take(&mut output[0].pSample);
                let _events = ManuallyDrop::take(&mut output[0].pEvents);
                match result {
                    Ok(()) => {
                        let Some(produced) = produced else { return Ok(()) };
                        let contiguous = produced.ConvertToContiguousBuffer().map_err(hr)?;
                        let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
                        contiguous.Lock(&mut data, None, Some(&mut len)).map_err(hr)?;
                        let frame = std::slice::from_raw_parts(data, len as usize).to_vec();
                        contiguous.Unlock().map_err(hr)?;
                        if !frame.is_empty() {
                            self.ready.push_back(frame);
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(hr(e)),
                }
            }
        }
    }

    /// Vacía el codificador y la conversión de frecuencia (tras un salto de reloj).
    pub fn reset(&mut self) {
        // SAFETY: mensaje de control sobre un MFT válido.
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        self.ready.clear();
        self.time = 0;
        self.position = 0.0;
        self.previous = [0.0; 2];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: usize = 1024;

    fn sine_block(index: usize, rate: u32) -> Vec<f32> {
        (0..BLOCK)
            .flat_map(|i| {
                let t = (index * BLOCK + i) as f32 / rate as f32;
                let v = 0.4 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                [v, v]
            })
            .collect()
    }

    /// Codifica `seconds` de seno y devuelve (tramas, bytes).
    fn run(rate: u32, bitrate: u32, seconds: usize) -> (usize, usize) {
        let mut encoder = AacEncoder::new(48_000, rate, 2, BLOCK as u32, bitrate).expect("crear");
        let (mut frames, mut bytes) = (0, 0);
        for index in 0..(48_000 * seconds / BLOCK) {
            if let Some(frame) = encoder.encode(&sine_block(index, 48_000)).expect("codificar") {
                assert!(!frame.is_empty());
                frames += 1;
                bytes += frame.len();
            }
        }
        (frames, bytes)
    }

    #[test]
    fn rejects_invalid_parameters() {
        assert_eq!(AacEncoder::new(48_000, 22_050, 2, 1024, 128_000).err(), Some(PARAM_ERR));
        assert_eq!(AacEncoder::new(48_000, 48_000, 1, 1024, 128_000).err(), Some(PARAM_ERR));
        assert_eq!(AacEncoder::new(100, 48_000, 2, 1024, 128_000).err(), Some(PARAM_ERR));
    }

    #[test]
    fn rejects_blocks_of_the_wrong_size() {
        let mut encoder = AacEncoder::new(48_000, 48_000, 2, 1024, 128_000).expect("crear");
        assert_eq!(encoder.encode(&[0.0; 10]).err(), Some(PARAM_ERR));
    }

    #[test]
    fn encodes_48k_at_the_requested_bitrate() {
        let (frames, bytes) = run(48_000, 128_000, 4);
        // 4 s a 48 kHz son ~187 tramas; el codificador retiene alguna al principio.
        assert!((180..=188).contains(&frames), "{frames} tramas");
        let kbps = bytes * 8 / 4 / 1000;
        assert!((90..=160).contains(&kbps), "{kbps} kbps");
    }

    #[test]
    fn encodes_44k1_by_resampling_the_48k_input() {
        let (frames, _) = run(44_100, 128_000, 4);
        // 4 s a 44,1 kHz son ~172 tramas.
        assert!((165..=173).contains(&frames), "{frames} tramas");
    }

    #[test]
    fn unsupported_bitrates_snap_to_the_nearest() {
        assert_eq!(snap_bitrate(64_000), 96);
        assert_eq!(snap_bitrate(140_000), 128);
        assert_eq!(snap_bitrate(320_000), 192);
    }

    #[test]
    fn reset_lets_the_encoder_keep_working() {
        let mut encoder = AacEncoder::new(48_000, 48_000, 2, 1024, 128_000).expect("crear");
        for index in 0..10 {
            encoder.encode(&sine_block(index, 48_000)).expect("codificar");
        }
        encoder.reset();
        let mut produced = 0;
        for index in 0..20 {
            produced += usize::from(encoder.encode(&sine_block(index, 48_000)).expect("codificar").is_some());
        }
        assert!(produced > 10);
    }
}
