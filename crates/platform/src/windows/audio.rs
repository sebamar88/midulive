//! Audio con WASAPI: lista de dispositivos y captura del micrófono o del audio del sistema
//! (bucle de retorno del dispositivo de salida).
//!
//! Todas las llamadas COM se hacen en un hilo propio con apartamento multihilo: el hilo de la
//! UI es de tipo STA y una llamada entre apartamentos bombea mensajes de ventana desde dentro de
//! una actualización de la interfaz.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, IAudioCaptureClient,
    IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, STGM_READ,
};
use windows::core::{PCWSTR, Result as WinResult};

/// Frecuencia y canales que se piden a WASAPI: Windows convierte desde el formato del dispositivo.
const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
/// `WAVE_FORMAT_IEEE_FLOAT`.
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// Cada cuánto se vacía el búfer del dispositivo.
const POLL: Duration = Duration::from_millis(10);

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

/// Ejecuta `work` en un hilo con COM multihilo y devuelve su resultado.
fn in_mta<R: Send>(work: impl FnOnce() -> R + Send) -> Option<R> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                // SAFETY: se empareja con `CoUninitialize` si la inicialización tuvo éxito.
                let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
                let result = work();
                if initialized {
                    // SAFETY: llamada emparejada con la inicialización de arriba.
                    unsafe { CoUninitialize() };
                }
                result
            })
            .join()
            .ok()
    })
}

fn enumerator() -> WinResult<IMMDeviceEnumerator> {
    // SAFETY: crea el enumerador estándar de dispositivos de audio.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn device_id(device: &IMMDevice) -> WinResult<String> {
    // SAFETY: `GetId` devuelve una cadena propia que se libera con `CoTaskMemFree`.
    unsafe {
        let id = device.GetId()?;
        let text = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0 as *const _));
        Ok(text)
    }
}

fn device_name(device: &IMMDevice) -> WinResult<String> {
    // SAFETY: lectura de una propiedad de solo lectura; el valor se libera con `PropVariantClear` al soltarse.
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ)?;
        let key: PROPERTYKEY = PKEY_Device_FriendlyName;
        let value = store.GetValue(&key)?;
        Ok(value.to_string())
    }
}

fn describe(device: &IMMDevice) -> Option<Device> {
    let id = device_id(device).ok()?;
    let name = device_name(device).unwrap_or_else(|_| id.clone());
    Some(Device { id, name })
}

/// Dispositivos activos de entrada (`capture`) o de salida.
pub fn list_devices(capture: bool) -> Vec<Device> {
    in_mta(|| -> WinResult<Vec<Device>> {
        let enumerator = enumerator()?;
        let flow = if capture { eCapture } else { eRender };
        // SAFETY: llamadas a la API de dispositivos con objetos válidos.
        unsafe {
            let collection = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
            let mut devices = Vec::new();
            for index in 0..collection.GetCount()? {
                if let Some(device) = describe(&collection.Item(index)?) {
                    devices.push(device);
                }
            }
            Ok(devices)
        }
    })
    .and_then(Result::ok)
    .unwrap_or_default()
}

/// El dispositivo de entrada o de salida predeterminado.
pub fn default_device(capture: bool) -> Option<Device> {
    in_mta(|| -> WinResult<Option<Device>> {
        let flow = if capture { eCapture } else { eRender };
        // SAFETY: llamada a la API de dispositivos con un enumerador válido.
        let device = unsafe { enumerator()?.GetDefaultAudioEndpoint(flow, eConsole)? };
        Ok(describe(&device))
    })
    .and_then(Result::ok)
    .flatten()
}

/// Captura en marcha. Al soltarla se detiene y se espera al hilo.
pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Identificador del dispositivo abierto.
    device_id: String,
}

fn open(device_id: Option<&str>, loopback: bool) -> WinResult<(IAudioClient, IAudioCaptureClient, String)> {
    let enumerator = enumerator()?;
    // SAFETY: todas las llamadas usan objetos COM válidos creados arriba; `format` vive hasta después de `Initialize`.
    unsafe {
        let device = match device_id {
            Some(id) => {
                let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                enumerator.GetDevice(PCWSTR(wide.as_ptr()))?
            }
            None => enumerator.GetDefaultAudioEndpoint(if loopback { eRender } else { eCapture }, eConsole)?,
        };
        let opened_id = device_id_of(&device);
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: CHANNELS,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * u32::from(CHANNELS) * 4,
            nBlockAlign: CHANNELS * 4,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if loopback {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        // Búfer de 100 ms (en intervalos de 100 ns).
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &format, None)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        Ok((client, capture, opened_id))
    }
}

fn device_id_of(device: &IMMDevice) -> String {
    device_id(device).unwrap_or_default()
}

impl AudioCapture {
    /// Abre `device_id` (o el predeterminado) y llama a `on_samples` con muestras estéreo f32 a
    /// 48 kHz intercaladas, en el hilo de captura. `loopback` captura lo que suena por la salida.
    pub fn start(
        device_id: Option<&str>,
        loopback: bool,
        mut on_samples: impl FnMut(&[f32], Instant) + Send + 'static,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<String, String>>();
        let wanted = device_id.map(str::to_string);
        let (stop2, alive2) = (stop.clone(), alive.clone());
        let thread = std::thread::Builder::new()
            .name("midulive-wasapi".into())
            .spawn(move || {
                // SAFETY: se empareja con `CoUninitialize` al final del hilo si tuvo éxito.
                let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
                run(wanted.as_deref(), loopback, &stop2, &ready_tx, &mut on_samples);
                alive2.store(false, Ordering::Relaxed);
                if initialized {
                    // SAFETY: llamada emparejada con la inicialización de arriba.
                    unsafe { CoUninitialize() };
                }
            })
            .map_err(|e| e.to_string())?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(opened)) => Ok(Self { stop, alive, thread: Some(thread), device_id: opened }),
            Ok(Err(message)) => {
                let _ = thread.join();
                Err(message)
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                Err("el dispositivo de audio no responde".into())
            }
        }
    }

    /// `false` si el dispositivo se desconectó o la captura falló.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }
}

fn run(
    device_id: Option<&str>,
    loopback: bool,
    stop: &AtomicBool,
    ready: &mpsc::Sender<Result<String, String>>,
    on_samples: &mut dyn FnMut(&[f32], Instant),
) {
    let (client, capture, opened) = match open(device_id, loopback) {
        Ok(opened) => opened,
        Err(e) => {
            let _ = ready.send(Err(e.message()));
            return;
        }
    };
    // SAFETY: `client` es válido y está inicializado.
    if let Err(e) = unsafe { client.Start() } {
        let _ = ready.send(Err(e.message()));
        return;
    }
    let _ = ready.send(Ok(opened));
    let mut silence: Vec<f32> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(POLL);
        loop {
            // SAFETY: `capture` es válido; los punteros de `GetBuffer` valen hasta `ReleaseBuffer`.
            let drained = unsafe {
                let packet = match capture.GetNextPacketSize() {
                    Ok(frames) => frames,
                    Err(_) => return, // dispositivo desconectado
                };
                if packet == 0 {
                    break;
                }
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                if capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None).is_err() {
                    return;
                }
                let len = frames as usize * usize::from(CHANNELS);
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    silence.clear();
                    silence.resize(len, 0.0);
                    on_samples(&silence, Instant::now());
                } else {
                    on_samples(std::slice::from_raw_parts(data as *const f32, len), Instant::now());
                }
                capture.ReleaseBuffer(frames).is_ok()
            };
            if !drained {
                return;
            }
        }
    }
    // SAFETY: `client` sigue siendo válido.
    let _ = unsafe { client.Stop() };
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_devices_never_panics_and_has_no_empty_ids() {
        for capture in [true, false] {
            for device in list_devices(capture) {
                assert!(!device.id.is_empty() && !device.name.is_empty());
            }
        }
    }

    #[test]
    fn the_default_device_is_in_the_list() {
        for capture in [true, false] {
            if let Some(default) = default_device(capture) {
                assert!(list_devices(capture).contains(&default), "{default:?} no está en la lista");
            }
        }
    }

    #[test]
    fn unknown_device_is_an_error_not_a_panic() {
        assert!(AudioCapture::start(Some("no-existe"), false, |_, _| {}).is_err());
    }

    #[test]
    #[ignore = "necesita un dispositivo de salida de audio: cargo test -p midulive-platform -- --ignored"]
    fn loopback_starts_and_stops_cleanly() {
        let capture = AudioCapture::start(None, true, |samples, _| assert_eq!(samples.len() % 2, 0)).expect("abrir");
        std::thread::sleep(Duration::from_millis(300));
        assert!(capture.is_alive());
        assert!(!capture.device_id().is_empty());
        drop(capture);
    }

    #[test]
    #[ignore = "necesita un micrófono: cargo test -p midulive-platform -- --ignored"]
    fn microphone_delivers_stereo_samples() {
        let (tx, rx) = mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        let _capture = AudioCapture::start(None, false, move |samples, _| {
            let _ = tx.lock().unwrap().send(samples.len());
        })
        .expect("abrir el micrófono");
        let len = rx.recv_timeout(Duration::from_secs(3)).expect("llegan muestras");
        assert!(len > 0 && len % 2 == 0);
    }
}
