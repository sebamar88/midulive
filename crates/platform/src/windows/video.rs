//! Codificador H.264 con Media Foundation. Usa un MFT de hardware (NVENC, Quick Sync, AMF) si lo
//! hay y, si no, el codificador de software de Windows. Recibe fotogramas BGRA, los convierte a NV12
//! y entrega tramas en formato AVCC (prefijos de longitud de 4 bytes), listas para FLV.

use super::cv::PixelBuffer;
use std::mem::ManuallyDrop;
use std::sync::Once;
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFActivate, IMFAttributes, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, METransformHaveOutput,
    METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFSTARTUP_FULL, MFStartup, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, IMF2DBuffer, MF_SA_D3D11_AWARE, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFT_MESSAGE_SET_D3D_MANAGER,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_UI4};
use windows::core::{GUID, Interface};

/// `CLSID_CMSH264EncoderMFT` de wmcodecdsp.h: el codificador H.264 de software de Windows.
const CLSID_H264_SOFTWARE: GUID = GUID::from_u128(0x6ca50344_051a_4ded_9779_a43305165e35);
/// `eAVEncCommonRateControlMode_CBR`.
const RATE_CONTROL_CBR: u32 = 0;
/// `eAVEncCommonRateControlMode_UnconstrainedVBR`.
const RATE_CONTROL_VBR: u32 = 2;
/// Cuánto se espera a que un MFT asíncrono pida más entrada o entregue salida.
const ASYNC_WAIT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Baseline,
    Main,
    High,
}

#[derive(Clone, Debug)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub keyframe_sec: u32,
    pub profile: Profile,
    pub cbr: bool,
    /// Buscar primero un codificador de hardware.
    pub prefer_hardware: bool,
}

/// Fotograma codificado: NALUs con prefijo de longitud de 4 bytes, sin SPS/PPS/AUD.
#[derive(Clone, Debug, PartialEq)]
pub struct EncodedFrame {
    pub nalus: Vec<u8>,
    pub keyframe: bool,
    pub pts_ms: u64,
}

pub struct H264Encoder {
    transform: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    hardware: bool,
    config: EncoderConfig,
    /// Entradas que el MFT asíncrono ha pedido y aún no se han usado.
    need_input: u32,
    provides_samples: bool,
    /// El MFT lee texturas del dispositivo compartido: el fotograma no pasa por memoria.
    d3d: Option<IMFDXGIDeviceManager>,
    nv12: Vec<u8>,
    avcc_config: Option<Vec<u8>>,
    /// Fotogramas ya sacados del MFT en una llamada que falló: salen con la siguiente.
    ready: Vec<EncodedFrame>,
}

// SAFETY: el MFT y sus interfaces son agile (se usan desde cualquier hilo) y todos los usos pasan por
// `&mut self`, nunca desde dos hilos a la vez.
unsafe impl Send for H264Encoder {}

/// COM es por hilo: hay que llamarlo en cada hilo que use Media Foundation.
pub(super) fn init_com() {
    thread_local! {
        // SAFETY: si el hilo ya tenía COM iniciado de otro modo, el error se ignora.
        static COM: () = unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); };
    }
    COM.with(|_| {});
}

pub(super) fn start_media_foundation() {
    init_com();
    static START: Once = Once::new();
    START.call_once(|| {
        // SAFETY: inicializa Media Foundation una sola vez.
        unsafe {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        }
    });
}

fn msg(context: &str, e: windows::core::Error) -> String {
    format!("{context}: {e}")
}

// ---------- Conversión de color y formato ----------

/// BGRA → NV12 (BT.709, rango limitado). `width` y `height` deben ser pares.
pub fn bgra_to_nv12(frame: &PixelBuffer, out: &mut Vec<u8>) -> Result<(), String> {
    let (w, h) = (frame.width(), frame.height());
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
        return Err(format!("el tamaño {w}x{h} debe ser par"));
    }
    let lock = frame.lock_read().ok_or("fotograma ilegible")?;
    let plane = lock.plane(0).ok_or("fotograma sin plano")?;
    out.clear();
    out.resize(w * h * 3 / 2, 0);
    let (luma, chroma) = out.split_at_mut(w * h);
    let px = |x: usize, y: usize| -> (i32, i32, i32) {
        let at = y * plane.stride + x * 4;
        (i32::from(plane.data[at + 2]), i32::from(plane.data[at + 1]), i32::from(plane.data[at]))
    };
    for y in 0..h {
        for x in 0..w {
            let (r, g, b) = px(x, y);
            luma[y * w + x] = (((47 * r + 157 * g + 16 * b) >> 8) + 16) as u8;
        }
    }
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            let (mut r, mut g, mut b) = (0, 0, 0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (pr, pg, pb) = px(x + dx, y + dy);
                r += pr;
                g += pg;
                b += pb;
            }
            let (r, g, b) = (r / 4, g / 4, b / 4);
            let at = (y / 2) * w + x;
            chroma[at] = ((((-26 * r - 87 * g + 112 * b) >> 8) + 128).clamp(0, 255)) as u8;
            chroma[at + 1] = ((((112 * r - 102 * g - 10 * b) >> 8) + 128).clamp(0, 255)) as u8;
        }
    }
    Ok(())
}

/// Separa un flujo Annex B (códigos de inicio `00 00 01` o `00 00 00 01`) en NALUs sin el código.
pub fn split_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nalus = Vec::with_capacity(starts.len());
    for (n, &start) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(data.len(), |next| next - 3);
        // Un código de 4 bytes deja un cero sobrante al final de la NALU anterior.
        while end > start && data[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            nalus.push(&data[start..end]);
        }
    }
    nalus
}

/// Registro `avcC` (AVCDecoderConfigurationRecord) a partir de un SPS y un PPS.
pub fn avcc_config(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if sps.len() < 4 || pps.is_empty() || sps.len() > 0xFFFF || pps.len() > 0xFFFF {
        return None;
    }
    let mut out = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1);
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    Some(out)
}

/// Convierte una muestra Annex B en NALUs AVCC; devuelve también SPS y PPS si venían en ella.
fn to_avcc(annex_b: &[u8]) -> (Vec<u8>, bool, Option<Vec<u8>>, Option<Vec<u8>>) {
    let (mut out, mut keyframe, mut sps, mut pps) = (Vec::with_capacity(annex_b.len()), false, None, None);
    for nalu in split_nalus(annex_b) {
        match nalu[0] & 0x1F {
            7 => sps = Some(nalu.to_vec()),
            8 => pps = Some(nalu.to_vec()),
            9 => {}
            kind => {
                keyframe |= kind == 5;
                out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
                out.extend_from_slice(nalu);
            }
        }
    }
    (out, keyframe, sps, pps)
}

// ---------- Codificador ----------

/// Da al MFT el dispositivo D3D11 compartido. Falla si no admite texturas o es de otra GPU.
fn attach_device(transform: &IMFTransform, attributes: Option<&IMFAttributes>) -> Result<IMFDXGIDeviceManager, String> {
    // SAFETY: atributo escalar.
    if attributes.is_none_or(|a| unsafe { a.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) == 0) {
        return Err("el codificador no admite texturas D3D11".into());
    }
    let gpu = super::gpu::get().filter(|g| !g.software).ok_or("sin GPU para D3D11")?;
    // SAFETY: los punteros de salida son locales; el MFT retiene su propia referencia al gestor.
    unsafe {
        let (mut token, mut manager) = (0u32, None);
        MFCreateDXGIDeviceManager(&mut token, &mut manager).map_err(|e| msg("gestor D3D", e))?;
        let manager = manager.ok_or("sin gestor D3D")?;
        manager.ResetDevice(gpu.device(), token).map_err(|e| msg("dispositivo D3D", e))?;
        transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize).map_err(|e| msg("gestor D3D en el MFT", e))?;
        Ok(manager)
    }
}

/// Muestra que apunta a la textura, sin copiarla.
fn texture_sample(texture: &ID3D11Texture2D) -> Result<IMFSample, String> {
    // SAFETY: `texture` es una textura válida; la muestra la retiene mientras viva.
    unsafe {
        let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false).map_err(|e| msg("búfer de textura", e))?;
        let length = buffer.cast::<IMF2DBuffer>().and_then(|b| b.GetContiguousLength()).map_err(|e| msg("tamaño de textura", e))?;
        buffer.SetCurrentLength(length).map_err(|e| msg("longitud", e))?;
        let sample = MFCreateSample().map_err(|e| msg("muestra", e))?;
        sample.AddBuffer(&buffer).map_err(|e| msg("añadir búfer", e))?;
        Ok(sample)
    }
}

/// Muestra con una copia en memoria del fotograma NV12.
fn memory_sample(nv12: &[u8]) -> Result<IMFSample, String> {
    // SAFETY: el búfer y la muestra son nuevos; la memoria bloqueada no se usa tras `Unlock`.
    unsafe {
        let buffer = MFCreateMemoryBuffer(nv12.len() as u32).map_err(|e| msg("búfer", e))?;
        let mut data = std::ptr::null_mut();
        buffer.Lock(&mut data, None, None).map_err(|e| msg("bloquear búfer", e))?;
        std::ptr::copy_nonoverlapping(nv12.as_ptr(), data, nv12.len());
        buffer.Unlock().map_err(|e| msg("liberar búfer", e))?;
        buffer.SetCurrentLength(nv12.len() as u32).map_err(|e| msg("longitud", e))?;
        let sample = MFCreateSample().map_err(|e| msg("muestra", e))?;
        sample.AddBuffer(&buffer).map_err(|e| msg("añadir búfer", e))?;
        Ok(sample)
    }
}

fn activate_candidates(hardware: bool) -> Vec<IMFTransform> {
    let mut out = Vec::new();
    if hardware {
        let filter = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
        let (mut activates, mut count) = (std::ptr::null_mut(), 0u32);
        // SAFETY: `MFTEnumEx` rellena un array de `IMFActivate` que se libera con `CoTaskMemFree` tras
        // tomar la propiedad de cada elemento.
        unsafe {
            if MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&filter),
                &mut activates,
                &mut count,
            )
            .is_ok()
                && !activates.is_null()
            {
                for index in 0..count as usize {
                    let activate: Option<IMFActivate> = std::ptr::read(activates.add(index));
                    if let Some(transform) = activate.and_then(|a| a.ActivateObject::<IMFTransform>().ok()) {
                        out.push(transform);
                    }
                }
                CoTaskMemFree(Some(activates as *const _));
            }
        }
    } else {
        // SAFETY: crea el MFT de software por su CLSID.
        if let Ok(transform) = unsafe { CoCreateInstance(&CLSID_H264_SOFTWARE, None, CLSCTX_INPROC_SERVER) } {
            out.push(transform);
        }
    }
    out
}

fn set_codec_u32(codec: &ICodecAPI, key: &GUID, value: u32) -> bool {
    let variant = VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: value },
            }),
        },
    };
    // SAFETY: `key` y la variante (un entero, sin recursos que liberar) viven durante la llamada.
    unsafe { codec.SetValue(key, &variant) }.is_ok()
}

/// Equivalente a `MFSetAttributeSize`: ancho en los 32 bits altos, alto en los bajos.
fn set_size(media: &IMFMediaType, key: &GUID, width: u32, height: u32) -> windows::core::Result<()> {
    // SAFETY: atributo escalar sobre un tipo de medio válido.
    unsafe { media.SetUINT64(key, (u64::from(width) << 32) | u64::from(height)) }
}

/// Equivalente a `MFSetAttributeRatio`.
fn set_ratio(media: &IMFMediaType, key: &GUID, numerator: u32, denominator: u32) -> windows::core::Result<()> {
    set_size(media, key, numerator, denominator)
}

impl H264Encoder {
    pub fn new(config: &EncoderConfig) -> Result<Self, String> {
        if config.width == 0 || config.height == 0 || config.width % 2 != 0 || config.height % 2 != 0 {
            return Err(format!("el tamaño {}x{} debe ser par", config.width, config.height));
        }
        start_media_foundation();
        let mut last_error = String::from("no hay codificador H.264 disponible");
        // Primero un MFT de hardware que acepte texturas; después, entrada por memoria.
        for (hardware, d3d) in [(true, true), (true, false), (false, false)].into_iter().filter(|(hw, _)| config.prefer_hardware || !hw) {
            for transform in activate_candidates(hardware) {
                match Self::configure(transform, config, hardware, d3d) {
                    Ok(encoder) => return Ok(encoder),
                    Err(e) => last_error = e,
                }
            }
        }
        Err(last_error)
    }

    fn configure(transform: IMFTransform, config: &EncoderConfig, hardware: bool, d3d: bool) -> Result<Self, String> {
        // SAFETY: configuración del MFT con objetos propios; los tipos de medio viven hasta que
        // `SetOutputType` y `SetInputType` los copian.
        unsafe {
            let attributes: Option<IMFAttributes> = transform.GetAttributes().ok();
            let is_async = attributes.as_ref().is_some_and(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 1);
            if is_async {
                attributes.as_ref().expect("atributos").SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(|e| msg("desbloquear MFT", e))?;
            }
            let d3d = if d3d { Some(attach_device(&transform, attributes.as_ref())?) } else { None };
            let profile = match config.profile {
                Profile::Baseline => 66,
                Profile::Main => 77,
                Profile::High => 100,
            };
            // Los ajustes del codificador van antes de fijar los tipos: así el MFT de software no reordena.
            let codec = transform.cast::<ICodecAPI>().ok();
            if let Some(codec) = &codec {
                let mode = if config.cbr { RATE_CONTROL_CBR } else { RATE_CONTROL_VBR };
                set_codec_u32(codec, &CODECAPI_AVEncCommonRateControlMode, mode);
                set_codec_u32(codec, &CODECAPI_AVEncCommonMeanBitRate, config.bitrate_kbps * 1000);
                set_codec_u32(codec, &CODECAPI_AVEncMPVGOPSize, config.keyframe_sec.max(1) * config.fps);
                // Sin retardo de reordenación: sin fotogramas B y con la menor latencia.
                set_codec_u32(codec, &CODECAPI_AVLowLatencyMode, 1);
                set_codec_u32(codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            }
            let output = MFCreateMediaType().map_err(|e| msg("tipo de salida", e))?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| msg("tipo", e))?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(|e| msg("subtipo", e))?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate_kbps * 1000).map_err(|e| msg("bitrate", e))?;
            output.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(|e| msg("entrelazado", e))?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile).map_err(|e| msg("perfil", e))?;
            set_size(&output, &MF_MT_FRAME_SIZE, config.width, config.height).map_err(|e| msg("tamaño", e))?;
            set_ratio(&output, &MF_MT_FRAME_RATE, config.fps, 1).map_err(|e| msg("fps", e))?;
            set_ratio(&output, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1).map_err(|e| msg("aspecto", e))?;
            transform.SetOutputType(0, &output, 0).map_err(|e| msg("tipo de salida", e))?;
            let input = MFCreateMediaType().map_err(|e| msg("tipo de entrada", e))?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| msg("tipo", e))?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(|e| msg("subtipo", e))?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(|e| msg("entrelazado", e))?;
            set_size(&input, &MF_MT_FRAME_SIZE, config.width, config.height).map_err(|e| msg("tamaño", e))?;
            set_ratio(&input, &MF_MT_FRAME_RATE, config.fps, 1).map_err(|e| msg("fps", e))?;
            set_ratio(&input, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1).map_err(|e| msg("aspecto", e))?;
            transform.SetInputType(0, &input, 0).map_err(|e| msg("tipo de entrada", e))?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(|e| msg("empezar", e))?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(|e| msg("empezar flujo", e))?;
            let provides_samples = transform
                .GetOutputStreamInfo(0)
                .map(|info| info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0)
                .unwrap_or(false);
            let events = if is_async { transform.cast::<IMFMediaEventGenerator>().ok() } else { None };
            Ok(Self {
                transform,
                events,
                codec,
                hardware,
                config: config.clone(),
                need_input: 0,
                provides_samples,
                d3d,
                nv12: Vec::new(),
                avcc_config: None,
                ready: Vec::new(),
            })
        }
    }

    /// El codificador recibe texturas: ningún fotograma baja a memoria.
    pub fn uses_gpu_input(&self) -> bool {
        self.d3d.is_some()
    }

    pub fn is_hardware(&self) -> bool {
        self.hardware
    }

    /// Registro `avcC`, disponible tras recibir el primer fotograma clave.
    pub fn avcc_config(&self) -> Option<&[u8]> {
        self.avcc_config.as_deref()
    }

    /// Pide que el siguiente fotograma sea clave.
    pub fn request_keyframe(&mut self) {
        if let Some(codec) = &self.codec {
            set_codec_u32(codec, &CODECAPI_AVEncVideoForceKeyFrame, 1);
        }
    }

    /// Cambia el bitrate medio sin reiniciar. `false` si el codificador no lo admite.
    pub fn set_bitrate(&mut self, kbps: u32) -> bool {
        self.config.bitrate_kbps = kbps;
        self.codec.as_ref().is_some_and(|codec| set_codec_u32(codec, &CODECAPI_AVEncCommonMeanBitRate, kbps * 1000))
    }

    /// Codifica un fotograma BGRA con su marca de tiempo. Devuelve los fotogramas que ya estén listos
    /// (con un codificador asíncrono pueden llegar con retraso, o varios a la vez).
    pub fn encode(&mut self, frame: &PixelBuffer, pts_ms: u64) -> Result<Vec<EncodedFrame>, String> {
        if frame.width() != self.config.width as usize || frame.height() != self.config.height as usize {
            return Err(format!(
                "el fotograma es de {}x{} y el codificador de {}x{}",
                frame.width(),
                frame.height(),
                self.config.width,
                self.config.height
            ));
        }
        init_com();
        if self.d3d.is_some()
            && let Some(texture) = super::render::to_nv12_texture(frame)
        {
            let sample = texture_sample(&texture)?;
            return self.submit(sample, pts_ms);
        }
        let mut nv12 = std::mem::take(&mut self.nv12);
        // En la GPU si se puede; si no, en CPU.
        if !super::render::to_nv12(frame, &mut nv12) {
            bgra_to_nv12(frame, &mut nv12)?;
        }
        let sample = memory_sample(&nv12);
        self.nv12 = nv12;
        self.submit(sample?, pts_ms)
    }

    fn submit(&mut self, sample: IMFSample, pts_ms: u64) -> Result<Vec<EncodedFrame>, String> {
        let mut frames = std::mem::take(&mut self.ready);
        match self.feed(sample, pts_ms, &mut frames) {
            Ok(()) => Ok(frames),
            Err(e) => {
                self.ready = frames;
                Err(e)
            }
        }
    }

    /// Entrega una muestra al MFT y añade a `frames` lo que vaya saliendo.
    fn feed(&mut self, sample: IMFSample, pts_ms: u64, frames: &mut Vec<EncodedFrame>) -> Result<(), String> {
        if self.events.is_some() {
            // Asíncrono: se espera a que el MFT pida entrada, recogiendo la salida que entregue entretanto.
            let deadline = Instant::now() + ASYNC_WAIT;
            while self.need_input == 0 {
                self.pump_events(frames)?;
                if self.need_input == 0 {
                    if Instant::now() > deadline {
                        return Err("el codificador no pide más fotogramas".into());
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            self.need_input -= 1;
        }
        // SAFETY: la muestra es nueva y válida.
        unsafe {
            sample.SetSampleTime(pts_ms as i64 * 10_000).map_err(|e| msg("marca de tiempo", e))?;
            sample.SetSampleDuration(10_000_000 / i64::from(self.config.fps.max(1))).map_err(|e| msg("duración", e))?;
            self.transform.ProcessInput(0, &sample, 0).map_err(|e| msg("ProcessInput", e))?;
        }
        if self.events.is_some() {
            self.pump_events(frames)
        } else {
            self.drain_sync(frames)
        }
    }

    /// Atiende los eventos pendientes de un MFT asíncrono sin bloquear.
    fn pump_events(&mut self, frames: &mut Vec<EncodedFrame>) -> Result<(), String> {
        let events = self.events.clone().expect("solo se llama con MFT asíncrono");
        loop {
            // SAFETY: `events` es una interfaz válida del MFT.
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(msg("evento", e)),
            };
            // SAFETY: el evento es válido.
            let kind = unsafe { event.GetType() }.map_err(|e| msg("tipo de evento", e))?;
            if kind == METransformNeedInput.0 as u32 {
                self.need_input += 1;
            } else if kind == METransformHaveOutput.0 as u32 {
                self.pull_output(frames)?;
            }
        }
    }

    fn drain_sync(&mut self, frames: &mut Vec<EncodedFrame>) -> Result<(), String> {
        // Con tope: un MFT que siempre dijera «otra más» no debe colgar el hilo de vídeo.
        for _ in 0..256 {
            if !self.pull_output(frames)? {
                break;
            }
        }
        Ok(())
    }

    /// Pide una muestra de salida al MFT. `false` si no había ninguna lista.
    fn pull_output(&mut self, frames: &mut Vec<EncodedFrame>) -> Result<bool, String> {
        // SAFETY: la muestra de salida (si la damos nosotros) se pasa dentro de un `ManuallyDrop` que se
        // recoge siempre después de la llamada.
        unsafe {
            let provided: Option<IMFSample> = if self.provides_samples {
                None
            } else {
                let size = self.transform.GetOutputStreamInfo(0).map_err(|e| msg("info de salida", e))?.cbSize.max(1 << 20);
                let buffer = MFCreateMemoryBuffer(size).map_err(|e| msg("búfer de salida", e))?;
                let sample = MFCreateSample().map_err(|e| msg("muestra de salida", e))?;
                sample.AddBuffer(&buffer).map_err(|e| msg("añadir búfer", e))?;
                Some(sample)
            };
            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = self.transform.ProcessOutput(0, &mut output, &mut status);
            let sample = ManuallyDrop::take(&mut output[0].pSample);
            let _events = ManuallyDrop::take(&mut output[0].pEvents);
            match result {
                Ok(()) => {
                    let Some(sample) = sample else { return Ok(false) };
                    let time = sample.GetSampleTime().unwrap_or(0).max(0) as u64 / 10_000;
                    let contiguous = sample.ConvertToContiguousBuffer().map_err(|e| msg("buffer contiguo", e))?;
                    let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
                    contiguous.Lock(&mut data, None, Some(&mut len)).map_err(|e| msg("bloquear salida", e))?;
                    let bytes = std::slice::from_raw_parts(data, len as usize).to_vec();
                    contiguous.Unlock().map_err(|e| msg("liberar salida", e))?;
                    let (nalus, keyframe, sps, pps) = to_avcc(&bytes);
                    if let (Some(sps), Some(pps)) = (sps, pps) {
                        self.avcc_config = avcc_config(&sps, &pps);
                    }
                    if !nalus.is_empty() {
                        frames.push(EncodedFrame { nalus, keyframe, pts_ms: time });
                    }
                    Ok(true)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // El MFT cambió su formato de salida: hay que aceptar el nuevo antes de seguir.
                    let kind = self.transform.GetOutputAvailableType(0, 0).map_err(|e| msg("tipo de salida nuevo", e))?;
                    self.transform.SetOutputType(0, &kind, 0).map_err(|e| msg("renegociar la salida", e))?;
                    Ok(true)
                }
                Err(e) => Err(msg("ProcessOutput", e)),
            }
        }
    }

    /// Termina el flujo: obliga al codificador a entregar lo que retiene (tiene un retardo de varios
    /// fotogramas) y lo devuelve.
    pub fn flush(&mut self) -> Result<Vec<EncodedFrame>, String> {
        let mut frames = std::mem::take(&mut self.ready);
        // SAFETY: mensaje de control sobre un MFT válido.
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }.map_err(|e| msg("drenar", e))?;
        if self.events.is_some() {
            let deadline = Instant::now() + ASYNC_WAIT;
            let before = frames.len();
            while Instant::now() < deadline {
                self.pump_events(&mut frames)?;
                if frames.len() > before && self.need_input > 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        } else {
            self.drain_sync(&mut frames)?;
        }
        Ok(frames)
    }

    /// Descarta lo que haya dentro (tras un salto de reloj o un cambio de destino).
    pub fn reset(&mut self) -> Result<(), String> {
        // SAFETY: mensaje de control sobre un MFT válido.
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }.map_err(|e| msg("vaciar", e))?;
        self.need_input = 0;
        self.ready.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: usize, height: usize, bgra: [u8; 4]) -> PixelBuffer {
        PixelBuffer::from_bgra(width, height, width * 4, bgra.repeat(width * height)).unwrap()
    }

    fn moving(width: usize, height: usize, step: usize) -> PixelBuffer {
        let mut data = vec![0u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let at = (y * width + x) * 4;
                let v = ((x + step * 4) * 255 / width) as u8;
                data[at..at + 4].copy_from_slice(&[v, (y * 255 / height) as u8, v.wrapping_add(80), 255]);
            }
        }
        PixelBuffer::from_bgra(width, height, width * 4, data).unwrap()
    }

    fn near(a: u8, b: u8) -> bool {
        a.abs_diff(b) <= 2
    }

    #[test]
    fn white_black_and_red_convert_to_bt709_limited_range() {
        let mut nv12 = Vec::new();
        bgra_to_nv12(&solid(4, 4, [255, 255, 255, 255]), &mut nv12).unwrap();
        assert!(near(nv12[0], 235) && near(nv12[16], 128) && near(nv12[17], 128), "{nv12:?}");
        bgra_to_nv12(&solid(4, 4, [0, 0, 0, 255]), &mut nv12).unwrap();
        assert!(near(nv12[0], 16), "{nv12:?}");
        bgra_to_nv12(&solid(4, 4, [0, 0, 255, 255]), &mut nv12).unwrap();
        assert!(near(nv12[0], 63) && near(nv12[16], 102) && near(nv12[17], 240), "{nv12:?}");
    }

    #[test]
    fn odd_sizes_are_rejected() {
        let mut nv12 = Vec::new();
        assert!(bgra_to_nv12(&solid(3, 4, [0; 4]), &mut nv12).is_err());
        assert!(bgra_to_nv12(&solid(4, 3, [0; 4]), &mut nv12).is_err());
    }

    #[test]
    fn nalus_split_on_three_and_four_byte_start_codes() {
        let stream = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5, 6];
        assert_eq!(split_nalus(&stream), vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 5, 6][..]]);
        assert!(split_nalus(&[1, 2, 3]).is_empty());
    }

    #[test]
    fn avcc_record_wraps_sps_and_pps() {
        let sps = [0x67, 0x64, 0x00, 0x28, 0xAC];
        let pps = [0x68, 0xEE, 0x3C];
        let record = avcc_config(&sps, &pps).unwrap();
        assert_eq!(&record[..6], &[1, 0x64, 0x00, 0x28, 0xFF, 0xE1]);
        assert_eq!(&record[6..8], &[0, 5]);
        assert_eq!(&record[8..13], &sps);
        assert_eq!(&record[13..16], &[1, 0, 3]);
        assert_eq!(&record[16..], &pps);
        assert!(avcc_config(&[0x67], &pps).is_none());
    }

    #[test]
    fn annex_b_becomes_length_prefixed_without_parameter_sets() {
        let stream = [0, 0, 0, 1, 9, 0xF0, 0, 0, 0, 1, 0x67, 0x64, 0, 0x28, 0, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 7, 8];
        let (avcc, keyframe, sps, pps) = to_avcc(&stream);
        assert!(keyframe);
        assert_eq!(sps, Some(vec![0x67, 0x64, 0, 0x28]));
        assert_eq!(pps, Some(vec![0x68, 1]));
        assert_eq!(avcc, vec![0, 0, 0, 3, 0x65, 7, 8]);
    }

    fn config(prefer_hardware: bool) -> EncoderConfig {
        EncoderConfig {
            width: 640,
            height: 360,
            fps: 30,
            bitrate_kbps: 1500,
            keyframe_sec: 1,
            profile: Profile::High,
            cbr: true,
            prefer_hardware,
        }
    }

    /// Codifica `count` fotogramas y devuelve todo lo producido.
    fn encode_clip(encoder: &mut H264Encoder, count: usize) -> Vec<EncodedFrame> {
        let mut frames = Vec::new();
        for index in 0..count {
            frames.extend(encoder.encode(&moving(640, 360, index), index as u64 * 1000 / 30).expect("codificar"));
        }
        frames.extend(encoder.flush().expect("vaciar"));
        frames
    }

    #[test]
    fn the_software_encoder_produces_a_decodable_stream() {
        let mut encoder = H264Encoder::new(&config(false)).expect("crear codificador de software");
        assert!(!encoder.is_hardware());
        let frames = encode_clip(&mut encoder, 90);
        assert!(frames.len() >= 80, "{} fotogramas", frames.len());
        assert!(frames[0].keyframe, "el primer fotograma debe ser clave");
        assert!(frames.iter().filter(|f| f.keyframe).count() >= 2, "debe haber claves cada segundo");
        let config = encoder.avcc_config().expect("avcC tras la primera clave");
        assert_eq!(config[0], 1);
        assert!(frames.windows(2).all(|pair| pair[0].pts_ms <= pair[1].pts_ms), "los PTS crecen: {:?}", frames.iter().map(|f| (f.pts_ms, f.keyframe)).collect::<Vec<_>>());
    }

    #[test]
    fn a_keyframe_can_be_requested() {
        let mut encoder = H264Encoder::new(&config(false)).expect("crear");
        let mut keyframes_after_first_second = 0;
        for index in 0..20 {
            if index == 10 {
                encoder.request_keyframe();
            }
            for frame in encoder.encode(&moving(640, 360, index), index as u64 * 33).expect("codificar") {
                if frame.pts_ms > 100 && frame.keyframe {
                    keyframes_after_first_second += 1;
                }
            }
        }
        for frame in encoder.flush().expect("vaciar") {
            keyframes_after_first_second += usize::from(frame.pts_ms > 100 && frame.keyframe);
        }
        assert!(keyframes_after_first_second >= 1, "la petición no produjo una clave");
    }

    #[test]
    fn frames_held_back_after_an_error_come_out_with_the_next_call() {
        let mut encoder = H264Encoder::new(&config(false)).expect("crear");
        let held = EncodedFrame { nalus: vec![1], keyframe: false, pts_ms: 7 };
        encoder.ready.push(held.clone());
        let frames = encoder.encode(&solid(640, 360, [0; 4]), 40).expect("codificar");
        assert_eq!(frames.first(), Some(&held));
    }

    #[test]
    fn wrong_frame_size_is_an_error() {
        let mut encoder = H264Encoder::new(&config(false)).expect("crear");
        assert!(encoder.encode(&solid(320, 180, [0; 4]), 0).is_err());
    }

    #[test]
    #[ignore = "necesita una GPU con codificador H.264: cargo test -p midulive-platform -- --ignored"]
    fn the_hardware_encoder_produces_a_decodable_stream() {
        let mut encoder = H264Encoder::new(&config(true)).expect("crear codificador");
        assert!(encoder.is_hardware(), "se esperaba hardware");
        assert!(encoder.uses_gpu_input(), "se esperaba entrada por textura");
        let frames = encode_clip(&mut encoder, 90);
        assert!(frames.len() >= 80, "{} fotogramas", frames.len());
        assert!(frames.iter().any(|f| f.keyframe));
        assert!(encoder.avcc_config().is_some());
    }
}
