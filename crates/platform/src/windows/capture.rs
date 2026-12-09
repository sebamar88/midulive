//! Captura de pantalla con Windows.Graphics.Capture. Cada fotograma se copia a un
//! `PixelBuffer` BGRA en CPU (el compositor D3D11 usará la textura directamente).

use super::cg;
use super::cv::PixelBuffer;
use std::sync::{Arc, Mutex};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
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

/// Copia en memoria del cuadro de la GPU, reutilizando la textura de lectura entre fotogramas.
struct Reader {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

impl Reader {
    fn read(&mut self, source: &ID3D11Texture2D) -> WinResult<PixelBuffer> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desc` es local y `source` es una textura válida.
        unsafe { source.GetDesc(&mut desc) };
        let reusable = matches!(&self.staging, Some((_, w, h)) if (*w, *h) == (desc.Width, desc.Height));
        if !reusable {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..desc
            };
            let mut texture = None;
            // SAFETY: `staging_desc` es válido y `texture` recibe la textura nueva.
            unsafe { self.device.CreateTexture2D(&staging_desc, None, Some(&mut texture))? };
            self.staging = Some((texture.ok_or_else(windows::core::Error::empty)?, desc.Width, desc.Height));
        }
        let (staging, width, height) = self.staging.as_ref().expect("textura de lectura creada arriba");
        let (width, height) = (*width as usize, *height as usize);
        // SAFETY: ambas texturas son válidas, del mismo tamaño y formato; el mapeo se libera antes de salir.
        unsafe {
            self.context.CopyResource(staging, source);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let stride = mapped.RowPitch as usize;
            let data = std::slice::from_raw_parts(mapped.pData as *const u8, stride * height).to_vec();
            self.context.Unmap(staging, 0);
            PixelBuffer::from_bgra(width, height, stride, data).ok_or_else(windows::core::Error::empty)
        }
    }
}

fn create_device() -> WinResult<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    // SAFETY: los punteros de salida son variables locales.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    Ok((device.ok_or_else(windows::core::Error::empty)?, context.ok_or_else(windows::core::Error::empty)?))
}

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
        let (device, context) = create_device()?;
        let dxgi: IDXGIDevice = device.cast()?;
        // SAFETY: `dxgi` es un dispositivo DXGI válido.
        let winrt_device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item = create_item(&interop)?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            item.Size()?,
        )?;
        let reader = Mutex::new(Reader { device, context, staging: None });
        // Una ventana cambia de tamaño: el grupo de cuadros se rehace al nuevo tamaño.
        let size = Mutex::new(item.Size()?);
        let resize = AgileDevice(winrt_device.clone());
        // La pantalla entrega a su frecuencia (60 Hz o más): se descartan los cuadros que sobran
        // antes de copiarlos a CPU, que es lo caro.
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
                let buffer = reader.lock().unwrap_or_else(|e| e.into_inner()).read(&texture);
                match buffer {
                    Ok(buffer) => on_frame(buffer),
                    Err(e) => log::warn!("Captura de pantalla: no se pudo leer el fotograma ({e})"),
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
