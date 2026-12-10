//! El dispositivo D3D11 que comparten la captura, el compositor y el codificador, y las imágenes
//! que viven en él. Un fotograma en GPU solo baja a memoria si alguien lo lee (`PixelBuffer::lock_read`).

use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11CreateDevice, D3D11_SUBRESOURCE_DATA, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11ShaderResourceView,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::core::Interface;

/// Dispositivo D3D11 y su contexto inmediato, que solo se toca con el cerrojo puesto.
pub struct Gpu {
    device: ID3D11Device,
    context: Mutex<ID3D11DeviceContext>,
    /// Es el adaptador de software (WARP): no hay GPU utilizable.
    pub software: bool,
}

// SAFETY: el dispositivo D3D11 es libre de hilos (y se marca protegido para varios hilos al crearlo); el
// contexto inmediato, que no lo es, solo se usa dentro del `Mutex`.
unsafe impl Send for Gpu {}
// SAFETY: igual que arriba.
unsafe impl Sync for Gpu {}

fn create(kind: D3D_DRIVER_TYPE) -> Option<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut device, mut context) = (None, None);
    // SAFETY: los punteros de salida son variables locales.
    unsafe {
        D3D11CreateDevice(
            None,
            kind,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .ok()?;
    }
    Some((device?, context?))
}

/// El dispositivo compartido del proceso: GPU de hardware o, si no hay, WARP. `None` si ninguno abre.
pub fn get() -> Option<&'static Gpu> {
    static GPU: OnceLock<Option<Gpu>> = OnceLock::new();
    GPU.get_or_init(|| {
        let (device, context, software) = match create(D3D_DRIVER_TYPE_HARDWARE) {
            Some((d, c)) => (d, c, false),
            None => {
                log::warn!("Sin GPU de hardware para D3D11: se usa el adaptador de software");
                let (d, c) = create(D3D_DRIVER_TYPE_WARP)?;
                (d, c, true)
            }
        };
        // SAFETY: el dispositivo es válido; solo activa la protección frente a varios hilos.
        if let Ok(multithread) = device.cast::<ID3D11Multithread>() {
            let _ = unsafe { multithread.SetMultithreadProtected(true) };
        }
        Some(Gpu { device, context: Mutex::new(context), software })
    })
    .as_ref()
}

impl Gpu {
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// Ejecuta `work` con el contexto inmediato en exclusiva.
    pub fn with_context<R>(&self, work: impl FnOnce(&ID3D11DeviceContext) -> R) -> R {
        let context = self.context.lock().unwrap_or_else(|e| e.into_inner());
        work(&context)
    }

    /// El mismo dispositivo, para Windows.Graphics.Capture.
    pub fn winrt_device(&self) -> windows::core::Result<IDirect3DDevice> {
        let dxgi: IDXGIDevice = self.device.cast()?;
        // SAFETY: `dxgi` es un dispositivo DXGI válido.
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()
    }
}

/// Una textura BGRA del dispositivo compartido, con su copia en memoria si alguien la pidió.
pub struct GpuImage {
    pub(crate) texture: ID3D11Texture2D,
    pub(crate) width: usize,
    pub(crate) height: usize,
    /// BGRA sin relleno entre filas, leído de la GPU la primera vez que se pide.
    cpu: OnceLock<Option<Vec<u8>>>,
    id: usize,
    view: OnceLock<Option<ID3D11ShaderResourceView>>,
}

// SAFETY: las texturas D3D11 se pueden usar desde cualquier hilo; los comandos que las tocan pasan por
// el cerrojo del contexto de `Gpu`.
unsafe impl Send for GpuImage {}
// SAFETY: igual que arriba; `cpu` es un `OnceLock`.
unsafe impl Sync for GpuImage {}

impl std::fmt::Debug for GpuImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GpuImage({}x{})", self.width, self.height)
    }
}

fn desc(width: u32, height: u32, usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: usage,
        ..Default::default()
    }
}

static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

impl GpuImage {
    /// Identificador único: una dirección de memoria se reutiliza tras liberar el fotograma anterior.
    pub fn id(&self) -> usize {
        self.id
    }

    /// Una textura vacía para pintar en ella y leerla como textura.
    pub fn new(gpu: &Gpu, width: usize, height: usize) -> Option<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..desc(u32::try_from(width).ok()?, u32::try_from(height).ok()?, D3D11_USAGE_DEFAULT)
        };
        let mut texture = None;
        // SAFETY: `desc` es válido y `texture` recibe la textura nueva.
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut texture)).ok()? };
        Some(Self { texture: texture?, width, height, cpu: OnceLock::new(), id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed), view: OnceLock::new() })
    }

    /// Copia (en la GPU) otra textura BGRA del mismo dispositivo, p. ej. un cuadro de captura que el
    /// sistema va a reutilizar.
    pub fn copy_of(gpu: &Gpu, source: &ID3D11Texture2D) -> Option<Self> {
        let mut source_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `source` es una textura válida y `source_desc` es local.
        unsafe { source.GetDesc(&mut source_desc) };
        let image = Self::new(gpu, source_desc.Width as usize, source_desc.Height as usize)?;
        // SAFETY: ambas texturas son del mismo dispositivo, del mismo tamaño y formato.
        gpu.with_context(|context| unsafe { context.CopyResource(&image.texture, source) });
        Some(image)
    }

    /// Sube píxeles BGRA de memoria a una textura nueva (solo para leerla en shaders).
    pub fn upload(gpu: &Gpu, width: usize, height: usize, stride: usize, data: &[u8]) -> Option<Self> {
        if stride < width * 4 || data.len() < stride * height {
            return None;
        }
        let desc = D3D11_TEXTURE2D_DESC {
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..desc(u32::try_from(width).ok()?, u32::try_from(height).ok()?, D3D11_USAGE_DEFAULT)
        };
        let initial = D3D11_SUBRESOURCE_DATA { pSysMem: data.as_ptr().cast(), SysMemPitch: stride as u32, SysMemSlicePitch: 0 };
        let mut texture = None;
        // SAFETY: `data` cubre `height` filas de `stride` bytes (comprobado arriba) y vive durante la llamada.
        unsafe { gpu.device.CreateTexture2D(&desc, Some(&initial), Some(&mut texture)).ok()? };
        Some(Self { texture: texture?, width, height, cpu: OnceLock::new(), id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed), view: OnceLock::new() })
    }

    /// La vista de la textura para leerla en un shader.
    pub fn view(&self, gpu: &Gpu) -> Option<ID3D11ShaderResourceView> {
        self.view
            .get_or_init(|| {
                let mut view = None;
                // SAFETY: la textura tiene `BIND_SHADER_RESOURCE`.
                unsafe { gpu.device.CreateShaderResourceView(&self.texture, None, Some(&mut view)).ok()? };
                view
            })
            .clone()
    }

    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    /// Los píxeles BGRA sin relleno, bajados de la GPU la primera vez.
    pub fn cpu_bytes(&self) -> Option<&[u8]> {
        self.cpu.get_or_init(|| self.read_back()).as_deref()
    }

    fn read_back(&self) -> Option<Vec<u8>> {
        let gpu = get()?;
        let staging_desc = D3D11_TEXTURE2D_DESC {
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc(self.width as u32, self.height as u32, D3D11_USAGE_STAGING)
        };
        let mut staging = None;
        // SAFETY: `staging_desc` es válido y `staging` recibe la textura nueva.
        unsafe { gpu.device.CreateTexture2D(&staging_desc, None, Some(&mut staging)).ok()? };
        let staging = staging?;
        let row = self.width * 4;
        let mut out = vec![0u8; row * self.height];
        gpu.with_context(|context| {
            // SAFETY: ambas texturas son del mismo dispositivo, tamaño y formato; el mapeo se libera
            // antes de salir y solo se lee dentro de los límites que da `RowPitch`.
            unsafe {
                context.CopyResource(&staging, &self.texture);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).ok()?;
                let pitch = mapped.RowPitch as usize;
                for y in 0..self.height {
                    let src = std::slice::from_raw_parts((mapped.pData as *const u8).add(y * pitch), row);
                    out[y * row..(y + 1) * row].copy_from_slice(src);
                }
                context.Unmap(&staging, 0);
            }
            Some(())
        })?;
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_a_shared_device() {
        assert!(get().is_some());
    }

    #[test]
    fn a_new_texture_reads_back_with_its_size() {
        let gpu = get().unwrap();
        let image = GpuImage::new(gpu, 8, 4).unwrap();
        let bytes = image.cpu_bytes().unwrap();
        assert_eq!(bytes.len(), 8 * 4 * 4);
    }
}
