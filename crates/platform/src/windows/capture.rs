//! Captura de pantalla con Windows.Graphics.Capture. Cada fotograma se copia, en la GPU, a una
//! textura propia del dispositivo compartido; no baja a memoria si nadie lo lee.

use super::cg;
use super::cv::PixelBuffer;
use super::gpu::{self, GpuImage};
use std::sync::{Arc, Mutex};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::{Interface, Result as WinResult};

/// Sesión de captura de una pantalla. Se detiene al soltarla.
pub struct CaptureSession {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    token: i64,
}

// SAFETY: los objetos de WinRT/D3D11 que contiene son agile (se pueden usar desde cualquier hilo) y
// la sesión solo los usa para pararse en `drop`.
unsafe impl Send for CaptureSession {}
// SAFETY: sin métodos que usen `&self`.
unsafe impl Sync for CaptureSession {}

/// El dispositivo D3D11 de WinRT, que es agile aunque su tipo no lo declare.
struct AgileDevice(IDirect3DDevice);

impl AgileDevice {
    fn get(&self) -> &IDirect3DDevice {
        &self.0
    }
}
// SAFETY: los dispositivos de WinRT/D3D11 se pueden usar desde cualquier hilo.
unsafe impl Send for AgileDevice {}
// SAFETY: igual que arriba; solo se pasa por referencia a `Recreate`.
unsafe impl Sync for AgileDevice {}

impl CaptureSession {
    /// Empieza a capturar la pantalla `display_id`. `on_frame` se llama en un hilo del sistema por
    /// cada fotograma nuevo: debe volver enseguida.
    pub fn start_display(
        display_id: u32,
        show_cursor: bool,
        fps: u32,
        on_frame: impl Fn(PixelBuffer) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let display = cg::displays()
            .into_iter()
            .find(|d| d.id == display_id)
            .ok_or_else(|| format!("la pantalla {display_id} ya no está conectada"))?;
        // SAFETY: `display.handle` viene de la enumeración de pantallas.
        let item = |interop: &IGraphicsCaptureItemInterop| unsafe { interop.CreateForMonitor(display.handle) };
        Self::start_inner(item, show_cursor, fps, Arc::new(on_frame)).map_err(|e| e.message())
    }

    /// Empieza a capturar la ventana `window_id` (su HWND). Se detiene si la ventana se cierra.
    pub fn start_window(
        window_id: u32,
        show_cursor: bool,
        fps: u32,
        on_frame: impl Fn(PixelBuffer) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let hwnd = cg::hwnd(window_id);
        if !cg::window_exists(hwnd) {
            return Err(format!("la ventana {window_id} ya no existe"));
        }
        // SAFETY: `hwnd` es un identificador de ventana; si ya no vale, `CreateForWindow` devuelve error.
        let item = |interop: &IGraphicsCaptureItemInterop| unsafe { interop.CreateForWindow(hwnd) };
        Self::start_inner(item, show_cursor, fps, Arc::new(on_frame)).map_err(|e| e.message())
    }

    fn start_inner(
        create_item: impl FnOnce(&IGraphicsCaptureItemInterop) -> WinResult<GraphicsCaptureItem>,
        show_cursor: bool,
        fps: u32,
        on_frame: Arc<dyn Fn(PixelBuffer) + Send + Sync>,
    ) -> WinResult<Self> {
        // SAFETY: inicializa WinRT en este hilo; si ya lo estaba (S_FALSE) o lo está de otro modo, se ignora.
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        let gpu = gpu::get().ok_or_else(windows::core::Error::empty)?;
        let winrt_device = gpu.winrt_device()?;
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item = create_item(&interop)?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            item.Size()?,
        )?;
        // Una ventana cambia de tamaño: el grupo de cuadros se rehace al nuevo tamaño.
        let size = Mutex::new(item.Size()?);
        let resize = AgileDevice(winrt_device.clone());
        // La pantalla entrega a su frecuencia (60 Hz o más): se descartan los cuadros que sobran
        // antes de copiarlos.
        let interval = std::time::Duration::from_secs_f64(1.0 / f64::from(fps.clamp(1, 240)));
        let last = Mutex::new(None::<std::time::Instant>);
        let token = pool.FrameArrived(&TypedEventHandler::new(
            move |pool: windows::core::Ref<'_, Direct3D11CaptureFramePool>, _| {
                let Some(pool) = pool.as_ref() else { return Ok(()) };
                let frame = pool.TryGetNextFrame()?;
                let content = frame.ContentSize()?;
                {
                    let mut size = size.lock().unwrap_or_else(|e| e.into_inner());
                    if (content.Width, content.Height) != (size.Width, size.Height) && content.Width > 0 && content.Height > 0 {
                        *size = content;
                        pool.Recreate(resize.get(), DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, content)?;
                        return Ok(());
                    }
                }
                {
                    let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
                    let now = std::time::Instant::now();
                    // Se admite 10 % de margen: el reloj de la pantalla no es exacto.
                    if last.is_some_and(|t| now.duration_since(t) < interval.mul_f32(0.9)) {
                        return Ok(());
                    }
                    *last = Some(now);
                }
                let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                // SAFETY: la superficie del cuadro es una textura D3D11.
                let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
                // El sistema reutiliza la textura del cuadro: se copia (en la GPU) a una propia.
                match GpuImage::copy_of(gpu, &texture) {
                    Some(image) => on_frame(PixelBuffer::from_gpu(image)),
                    None => log::warn!("Captura de pantalla: no se pudo copiar el fotograma"),
                }
                Ok(())
            },
        ))?;
        let session = pool.CreateCaptureSession(&item)?;
        // Quitar el borde amarillo y elegir el cursor solo existe en Windows 10 2004+ / 11: si falla, se sigue.
        let _ = session.SetIsCursorCaptureEnabled(show_cursor);
        session.StartCapture()?;
        Ok(Self { pool, session, token })
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    #[ignore = "necesita un escritorio con GPU: cargo test -p midulive-platform -- --ignored"]
    fn captures_a_frame_from_the_main_display() {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let _session = CaptureSession::start_display(cg::main_display_id(), false, 30, move |frame| {
            let _ = tx.lock().unwrap().send(frame);
        })
        .expect("empezar la captura");
        let frame = rx.recv_timeout(Duration::from_secs(5)).expect("llega un fotograma");
        assert!(frame.width() > 0 && frame.height() > 0);
        assert!(frame.lock_read().and_then(|l| l.plane(0).map(|p| p.data.len())).is_some_and(|n| n >= frame.width() * frame.height() * 4));
    }

    #[test]
    fn unknown_window_is_an_error_not_a_panic() {
        assert!(CaptureSession::start_window(0x7fff_fff0, false, 30, |_| {}).is_err());
    }

    #[test]
    fn unknown_display_is_an_error_not_a_panic() {
        assert!(CaptureSession::start_display(999, false, 30, |_| {}).is_err());
    }
}

#[cfg(test)]
mod window_capture_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    #[ignore = "necesita un escritorio con alguna ventana abierta: cargo test -p midulive-platform -- --ignored"]
    fn captures_a_frame_from_an_open_window() {
        let window = cg::windows().into_iter().next().expect("alguna ventana abierta");
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let _session = CaptureSession::start_window(window.id, false, 30, move |frame| {
            let _ = tx.lock().unwrap().send(frame);
        })
        .expect("empezar la captura");
        let frame = rx.recv_timeout(Duration::from_secs(5)).expect("llega un fotograma");
        assert!(frame.width() > 0 && frame.height() > 0, "{window:?}");
    }
}
