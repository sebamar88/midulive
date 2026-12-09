//! Texto con DirectWrite y Direct2D: medir y dibujar en un mapa de bits BGRA, con emojis en color.
//! Cada hilo crea sus propias fábricas la primera vez que dibuja (los objetos de Direct2D de un
//! solo hilo no se comparten).

use super::cv::PixelBuffer;
use std::cell::RefCell;
use windows_numerics::Vector2;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_MAP_OPTIONS_READ, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory,
    ID2D1Bitmap1, ID2D1DeviceContext, ID2D1Factory1,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteTextLayout,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::core::{Interface, PCWSTR, w};

/// Familias que se ofrecen (todas vienen con Windows 10/11; si falta una, DirectWrite usa otra).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Family {
    /// Segoe UI, la fuente del sistema. Sus cifras tienen ancho fijo.
    #[default]
    Ui,
    /// Consolas.
    Mono,
    /// Redondeada (Arial Rounded MT Bold si está, si no la del sistema).
    Rounded,
    /// Georgia.
    Serif,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextStyle {
    /// Alto de la fuente en píxeles.
    pub size: f32,
    /// Grosor, de 100 a 900 (400 normal, 700 negrita).
    pub weight: u16,
    pub family: Family,
    /// Una fuente instalada por su nombre (ver [`system_fonts`]); manda sobre `family`. Si ya no está
    /// instalada se usa `family`.
    pub name: Option<String>,
    /// Color 0xRRGGBB.
    pub rgb: u32,
}

impl TextStyle {
    pub fn new(size: f32, weight: u16, rgb: u32) -> Self {
        Self { size, weight, family: Family::Ui, name: None, rgb }
    }
}

fn family_name(family: Family) -> PCWSTR {
    match family {
        Family::Ui => w!("Segoe UI"),
        Family::Mono => w!("Consolas"),
        Family::Rounded => w!("Arial Rounded MT Bold"),
        Family::Serif => w!("Georgia"),
    }
}

struct Context {
    dwrite: IDWriteFactory,
    context: ID2D1DeviceContext,
}

thread_local! {
    static CONTEXT: RefCell<Option<Context>> = const { RefCell::new(None) };
}

fn create_context() -> windows::core::Result<Context> {
    // SAFETY: crea objetos COM propios; los punteros de salida son variables locales.
    unsafe {
        let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        // La GPU de Direct2D no se usa para dibujar a pantalla: basta con que exista un dispositivo.
        let mut d3d: Option<ID3D11Device> = None;
        let created = D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut d3d),
            None,
            None,
        );
        if created.is_err() || d3d.is_none() {
            // Sin GPU (una máquina virtual): el rasterizador de software.
            D3D11CreateDevice(
                None,
                windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d),
                None,
                None,
            )?;
        }
        let dxgi: IDXGIDevice = d3d.ok_or_else(windows::core::Error::empty)?.cast()?;
        let device = factory.CreateDevice(&dxgi)?;
        let context = device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        Ok(Context { dwrite, context })
    }
}

fn with_context<T>(work: impl FnOnce(&Context) -> Option<T>) -> Option<T> {
    CONTEXT.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = create_context().inspect_err(|e| log::warn!("No se pudo iniciar DirectWrite: {e}")).ok();
        }
        work(slot.as_ref()?)
    })
}

/// Nombre (con terminador) de la familia instalada `name`, si existe.
fn installed(ctx: &Context, name: &str) -> Option<Vec<u16>> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: la colección es del sistema; `wide` termina en cero y vive durante las llamadas.
    unsafe {
        let mut collection = None;
        ctx.dwrite.GetSystemFontCollection(&mut collection, false).ok()?;
        let (mut index, mut exists) = (0u32, windows::core::BOOL(0));
        collection?.FindFamilyName(PCWSTR(wide.as_ptr()), &mut index, &mut exists).ok()?;
        exists.as_bool().then_some(wide)
    }
}

/// Familias instaladas, ordenadas y sin repetir, con el nombre en inglés (el mismo en todos los equipos).
pub fn system_fonts() -> &'static [String] {
    static FONTS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    FONTS.get_or_init(|| list_system_fonts().unwrap_or_default())
}

fn list_system_fonts() -> Option<Vec<String>> {
    // SAFETY: fábrica compartida (segura entre hilos); los búferes son locales y de tamaño medido.
    unsafe {
        let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
        let mut collection = None;
        factory.GetSystemFontCollection(&mut collection, false).ok()?;
        let collection = collection?;
        let mut names = Vec::new();
        for i in 0..collection.GetFontFamilyCount() {
            let Ok(family) = collection.GetFontFamily(i) else { continue };
            let Ok(localized) = family.GetFamilyNames() else { continue };
            let (mut index, mut exists) = (0u32, windows::core::BOOL(0));
            let _ = localized.FindLocaleName(w!("en-us"), &mut index, &mut exists);
            if !exists.as_bool() {
                index = 0;
            }
            let Ok(len) = localized.GetStringLength(index) else { continue };
            let mut buffer = vec![0u16; len as usize + 1];
            if localized.GetString(index, &mut buffer).is_ok() {
                names.push(String::from_utf16_lossy(&buffer[..len as usize]));
            }
        }
        names.sort_by_key(|name| name.to_lowercase());
        names.dedup();
        Some(names)
    }
}

fn layout(ctx: &Context, text: &str, style: &TextStyle, max_width: Option<f32>) -> Option<IDWriteTextLayout> {
    let wide: Vec<u16> = text.encode_utf16().collect();
    let named = style.name.as_deref().and_then(|name| installed(ctx, name));
    let family = named.as_ref().map_or_else(|| family_name(style.family), |name| PCWSTR(name.as_ptr()));
    // SAFETY: formato y disposición nuevos; `wide` vive durante la llamada.
    unsafe {
        let format = ctx
            .dwrite
            .CreateTextFormat(
                family,
                None,
                DWRITE_FONT_WEIGHT(i32::from(style.weight.clamp(100, 900))),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                style.size.max(1.0),
                w!(""),
            )
            .ok()?;
        format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING).ok()?;
        format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR).ok()?;
        format.SetWordWrapping(if max_width.is_some() { DWRITE_WORD_WRAPPING_WRAP } else { DWRITE_WORD_WRAPPING_NO_WRAP }).ok()?;
        ctx.dwrite.CreateTextLayout(&wide, &format, max_width.unwrap_or(100_000.0).max(1.0), 100_000.0).ok()
    }
}

/// Tamaño (ancho, alto) en píxeles que ocupa `text`. Con `max_width` se reparte en líneas.
pub fn measure(text: &str, style: &TextStyle, max_width: Option<f32>) -> Option<(f32, f32)> {
    if text.is_empty() {
        return None;
    }
    with_context(|ctx| {
        let layout = layout(ctx, text, style, max_width)?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: `metrics` es una variable local.
        unsafe { layout.GetMetrics(&mut metrics) }.ok()?;
        Some((metrics.width, metrics.height))
    })
}

/// Dibuja `text` en un mapa de bits BGRA de alfa directo (no premultiplicado), del tamaño que ocupa.
pub fn render(text: &str, style: &TextStyle, max_width: Option<f32>) -> Option<PixelBuffer> {
    if text.is_empty() {
        return None;
    }
    with_context(|ctx| {
        let layout = layout(ctx, text, style, max_width)?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: `metrics` es una variable local.
        unsafe { layout.GetMetrics(&mut metrics) }.ok()?;
        let width = (metrics.width.ceil() as u32).clamp(1, 16_384);
        let height = (metrics.height.ceil() as u32).clamp(1, 16_384);
        let pixels = draw(ctx, &layout, style.rgb, width, height)?;
        PixelBuffer::from_bgra(width as usize, height as usize, width as usize * 4, pixels)
    })
}

fn draw(ctx: &Context, layout: &IDWriteTextLayout, rgb: u32, width: u32, height: u32) -> Option<Vec<u8>> {
    let format = D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED };
    let size = D2D_SIZE_U { width, height };
    let target_props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: format,
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
        colorContext: std::mem::ManuallyDrop::new(None),
    };
    let read_props = D2D1_BITMAP_PROPERTIES1 {
        bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
        colorContext: std::mem::ManuallyDrop::new(None),
        ..target_props
    };
    // SAFETY: objetos de Direct2D creados aquí; la memoria asignada solo se lee entre `Map` y `Unmap`.
    unsafe {
        let target: ID2D1Bitmap1 = ctx.context.CreateBitmap(size, None, 0, &target_props).ok()?;
        let staging: ID2D1Bitmap1 = ctx.context.CreateBitmap(size, None, 0, &read_props).ok()?;
        ctx.context.SetTarget(&target);
        ctx.context.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let color = D2D1_COLOR_F {
            r: ((rgb >> 16) & 0xFF) as f32 / 255.0,
            g: ((rgb >> 8) & 0xFF) as f32 / 255.0,
            b: (rgb & 0xFF) as f32 / 255.0,
            a: 1.0,
        };
        let brush = ctx.context.CreateSolidColorBrush(&color, None).ok()?;
        ctx.context.BeginDraw();
        ctx.context.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
        ctx.context.DrawTextLayout(Vector2 { X: 0.0, Y: 0.0 }, layout, &brush, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT);
        let drawn = ctx.context.EndDraw(None, None);
        ctx.context.SetTarget(None);
        drawn.ok()?;
        staging.CopyFromBitmap(None, &target, None).ok()?;
        let mapped = staging.Map(D2D1_MAP_OPTIONS_READ).ok()?;
        let (w, h, pitch) = (width as usize, height as usize, mapped.pitch as usize);
        let mut out = vec![0u8; w * h * 4];
        for y in 0..h {
            let row = std::slice::from_raw_parts(mapped.bits.add(y * pitch), w * 4);
            out[y * w * 4..(y + 1) * w * 4].copy_from_slice(row);
        }
        let _ = staging.Unmap();
        // De premultiplicado a alfa directo, que es lo que espera el compositor.
        for px in out.chunks_exact_mut(4) {
            let a = u32::from(px[3]);
            if a != 0 && a != 255 {
                for c in &mut px[..3] {
                    *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STYLE: TextStyle = TextStyle { size: 32.0, weight: 700, family: Family::Ui, name: None, rgb: 0xFF0000 };

    fn alpha_bounds(buffer: &PixelBuffer) -> (usize, usize) {
        let lock = buffer.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        let (mut count, mut red) = (0, 0);
        for px in plane.data.chunks_exact(4) {
            if px[3] > 128 {
                count += 1;
                if px[2] > 200 && px[1] < 60 && px[0] < 60 {
                    red += 1;
                }
            }
        }
        (count, red)
    }

    #[test]
    fn text_has_a_size_that_grows_with_length_and_font_size() {
        let short = measure("Hola", &STYLE, None).unwrap();
        let long = measure("Hola mundo", &STYLE, None).unwrap();
        let big = measure("Hola", &TextStyle { size: 64.0, ..STYLE }, None).unwrap();
        assert!(long.0 > short.0 && (long.1 - short.1).abs() < 1.0);
        assert!(big.0 > short.0 * 1.8 && big.1 > short.1 * 1.8);
    }

    #[test]
    fn empty_text_has_no_size() {
        assert!(measure("", &STYLE, None).is_none() && render("", &STYLE, None).is_none());
    }

    #[test]
    fn a_long_text_wraps_when_it_has_a_maximum_width() {
        let text = "uno dos tres cuatro cinco seis siete ocho nueve diez";
        let line = measure(text, &STYLE, None).unwrap();
        let wrapped = measure(text, &STYLE, Some(line.0 / 3.0)).unwrap();
        assert!(wrapped.0 <= line.0 / 3.0 + 1.0, "{wrapped:?}");
        assert!(wrapped.1 > line.1 * 2.0, "debe ocupar varias líneas");
    }

    #[test]
    fn rendered_text_is_in_the_requested_color_with_a_transparent_background() {
        let image = render("Hola", &STYLE, None).unwrap();
        let (opaque, red) = alpha_bounds(&image);
        assert!(opaque > 100, "hay trazos");
        assert!(red * 10 >= opaque * 6, "el color del texto es el pedido: {red}/{opaque}");
        let lock = image.lock_read().unwrap();
        assert_eq!(lock.plane(0).unwrap().data[3], 0, "la esquina es transparente");
    }

    #[test]
    fn color_emoji_keep_their_own_colors() {
        let image = render("😀", &TextStyle { size: 64.0, weight: 400, ..STYLE }, None).unwrap();
        let lock = image.lock_read().unwrap();
        let yellowish = lock.plane(0).unwrap().data.chunks_exact(4).filter(|p| p[3] > 200 && p[2] > 180 && p[1] > 150 && p[0] < 100).count();
        assert!(yellowish > 200, "un emoji de color es amarillo, no del color del texto: {yellowish}");
    }

    #[test]
    fn the_system_font_list_is_sorted_unique_and_has_the_ui_font() {
        let fonts = system_fonts();
        assert!(fonts.len() > 10, "{}", fonts.len());
        assert!(fonts.iter().any(|f| f == "Segoe UI"));
        assert!(fonts.windows(2).all(|p| p[0].to_lowercase() <= p[1].to_lowercase()));
        let mut unique = fonts.to_vec();
        unique.dedup();
        assert_eq!(unique.len(), fonts.len());
    }

    #[test]
    fn a_named_font_changes_the_text_and_a_missing_one_falls_back() {
        let plain = measure("Hola mundo", &STYLE, None).unwrap().0;
        let mono = measure("Hola mundo", &TextStyle { name: Some("Consolas".into()), ..STYLE }, None).unwrap().0;
        let missing = measure("Hola mundo", &TextStyle { name: Some("No Existe 123".into()), ..STYLE }, None).unwrap().0;
        assert!((plain - mono).abs() > 1.0, "otra fuente mide distinto");
        assert!((plain - missing).abs() < 0.01, "si no existe, se usa la de la familia");
    }

    #[test]
    fn accents_and_non_latin_text_render() {
        assert!(render("Canción ñandú 日本語", &STYLE, None).is_some());
    }
}
