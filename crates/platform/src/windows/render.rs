//! Compositor D3D11: pinta capas (imágenes, colores, formas redondeadas, bordes y sombras) sobre una
//! textura BGRA con un pixel shader. Equivale al compositor de CPU del motor, que sigue siendo la
//! referencia en los tests y el recurso si no hay GPU.

use super::cv::PixelBuffer;
use super::gpu::{self, Gpu, GpuImage};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
    D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_ZERO, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11_BIND_RENDER_TARGET, ID3D11RenderTargetView, ID3D11Texture2D, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER,
    D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_RASTERIZER_DESC,
    D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
    D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RTV_DIMENSION_TEXTURE2D, ID3D11DeviceContext, ID3D11ShaderResourceView,
    ID3D11BlendState, ID3D11Buffer, ID3D11PixelShader, ID3D11RasterizerState, ID3D11SamplerState, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC};
use windows::core::s;

/// Forma a la que se recorta una capa (px de lienzo).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape {
    pub w: f32,
    pub h: f32,
    pub radius: f32,
    pub border: f32,
    pub border_rgb: u32,
}

#[derive(Clone)]
pub enum Content {
    Frame(PixelBuffer),
    Color(u32),
}

/// Una capa ya resuelta: contenido + rectángulo de destino en coordenadas de lienzo.
#[derive(Clone)]
pub struct Layer {
    pub content: Content,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub opacity: f32,
    /// Parte del contenido que se dibuja (u0, v0, u1, v1).
    pub region: [f32; 4],
    pub shape: Option<Shape>,
    /// Capa de sombra: desenfoque (px de lienzo) y opacidad. Usa `shape` como forma.
    pub shadow: Option<(f32, f32)>,
}

pub const FULL_REGION: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

impl Layer {
    /// La misma capa con toda su geometría multiplicada por `k` (para pintar a otra resolución).
    pub fn scaled(&self, k: f32) -> Self {
        let mut layer = self.clone();
        layer.x *= k;
        layer.y *= k;
        layer.w *= k;
        layer.h *= k;
        if let Some(shape) = &mut layer.shape {
            shape.w *= k;
            shape.h *= k;
            shape.radius = if shape.radius > 1.0e5 { shape.radius } else { shape.radius * k };
            shape.border *= k;
        }
        if let Some((blur, _)) = &mut layer.shadow {
            *blur *= k;
        }
        layer
    }

    /// Un fotograma entero (`size` es el del lienzo en que se pinta).
    pub fn frame(frame: PixelBuffer, size: (f32, f32)) -> Self {
        Self { content: Content::Frame(frame), x: 0.0, y: 0.0, w: size.0, h: size.1, opacity: 1.0, region: FULL_REGION, shape: None, shadow: None }
    }

    pub fn color(rgb: u32, rect: (f32, f32, f32, f32), opacity: f32) -> Self {
        Self {
            content: Content::Color(rgb),
            x: rect.0,
            y: rect.1,
            w: rect.2,
            h: rect.3,
            opacity,
            region: FULL_REGION,
            shape: None,
            shadow: None,
        }
    }
}

const SHADER: &str = r#"
cbuffer Params : register(b0) {
    float4 quad;    // rectángulo que se rasteriza (px de lienzo, ya redondeado hacia fuera)
    float4 layer;   // x, y, w, h de la capa
    float4 canvas;  // ancho, alto del lienzo
    float4 region;  // u0, v0, u1, v1
    float4 shape;   // ancho, alto, radio, borde
    float4 color;   // rgb del color o del borde
    float4 misc;    // opacidad, modo, desenfoque, opacidad de la sombra
    float4 hasShape;// x = 1 si hay forma
};
Texture2D tex : register(t0);
SamplerState samp : register(s0);

struct VSOut { float4 pos : SV_Position; };

VSOut vs(uint id : SV_VertexID) {
    float2 c = float2(id & 1, id >> 1);
    float2 p = quad.xy + c * quad.zw;
    VSOut o;
    o.pos = float4(p.x / canvas.x * 2.0 - 1.0, 1.0 - p.y / canvas.y * 2.0, 0.0, 1.0);
    return o;
}

// Cobertura del rectángulo redondeado: x = exterior, y = interior (sin el borde).
float2 coverage(float2 p) {
    float2 center = layer.xy + layer.zw * 0.5;
    float2 half = shape.xy * 0.5;
    float r = clamp(shape.z, 0.0, min(half.x, half.y));
    float2 q = abs(p - center) - (half - r);
    float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
    float outer = clamp(0.5 - d, 0.0, 1.0);
    float inner = shape.w > 0.0 ? clamp(0.5 - (d + shape.w), 0.0, 1.0) : outer;
    return float2(outer, inner);
}

float erf_approx(float x) {
    float s = sign(x);
    float a = abs(x);
    float t = 1.0 / (1.0 + 0.3275911 * a);
    float y = 1.0 - (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t * exp(-a * a);
    return s * y;
}

// BGRA → NV12 (BT.709, rango limitado), con los mismos coeficientes enteros que el convertidor de CPU.
float ps_y(VSOut i) : SV_Target {
    float2 uv = i.pos.xy / canvas.xy;
    float3 c = tex.Sample(samp, uv).rgb * 255.0;
    return (16.0 + dot(c, float3(47.0, 157.0, 16.0)) / 256.0) / 255.0;
}

float2 ps_uv(VSOut i) : SV_Target {
    // Con la salida a media resolución, el punto central de cada texel cae justo entre cuatro píxeles
    // de origen: el filtro bilineal da su media.
    float2 uv = i.pos.xy / canvas.xy;
    float3 c = tex.Sample(samp, uv).rgb * 255.0;
    float u = dot(c, float3(-26.0, -87.0, 112.0)) / 256.0 + 128.0;
    float v = dot(c, float3(112.0, -102.0, -10.0)) / 256.0 + 128.0;
    return float2(u, v) / 255.0;
}

float4 ps(VSOut i) : SV_Target {
    float2 p = i.pos.xy;
    float opacity = misc.x;
    int mode = (int)(misc.y + 0.5);
    float2 cov = hasShape.x > 0.5 ? coverage(p) : float2(1.0, 1.0);
    if (mode == 3) {
        // Sombra: silueta desenfocada. Tres pasadas de caja ≈ gaussiano de desviación ~0.4 * desenfoque.
        float2 center = layer.xy + layer.zw * 0.5;
        float2 half = shape.xy * 0.5;
        float r = clamp(shape.z, 0.0, min(half.x, half.y));
        float2 q = abs(p - center) - (half - r);
        float d = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
        float sigma = max(misc.z * 0.4, 0.5);
        float a = 0.5 - 0.5 * erf_approx(d / (sigma * 1.41421356));
        return float4(0.0, 0.0, 0.0, a * opacity * misc.w);
    }
    if (mode == 2) {
        return float4(color.rgb, (cov.x - cov.y) * opacity);
    }
    if (mode == 1) {
        return float4(color.rgb, opacity * cov.y);
    }
    float2 t = (p - layer.xy) / layer.zw;
    float2 uv = region.xy + (region.zw - region.xy) * t;
    float4 c = tex.Sample(samp, uv);
    return float4(c.rgb, c.a * opacity * cov.y);
}
"#;

struct Pipeline {
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    pixel_y: ID3D11PixelShader,
    pixel_uv: ID3D11PixelShader,
    opaque: ID3D11BlendState,
    blend: ID3D11BlendState,
    sampler: ID3D11SamplerState,
    rasterizer: ID3D11RasterizerState,
    params: ID3D11Buffer,
}

// SAFETY: los objetos de estado y shaders de D3D11 se pueden usar desde cualquier hilo; los comandos que
// los usan pasan por el cerrojo del contexto de `Gpu`.
unsafe impl Send for Pipeline {}
// SAFETY: igual que arriba.
unsafe impl Sync for Pipeline {}

fn compile(entry: windows::core::PCSTR, target: windows::core::PCSTR) -> Option<ID3DBlob> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: `SHADER` vive durante la llamada; las salidas son locales.
    let result = unsafe {
        D3DCompile(SHADER.as_ptr().cast(), SHADER.len(), s!("midulive"), None, None, entry, target, 0, 0, &mut code, Some(&mut errors))
    };
    if result.is_err() {
        // SAFETY: el blob de errores es un texto que vive mientras `errors`.
        let text = errors.map(|e| unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(e.GetBufferPointer().cast::<u8>(), e.GetBufferSize())).into_owned() });
        log::warn!("No se pudo compilar el shader del compositor: {result:?} {}", text.unwrap_or_default());
        return None;
    }
    code
}

fn pipeline(gpu: &Gpu) -> Option<&'static Pipeline> {
    static PIPELINE: OnceLock<Option<Pipeline>> = OnceLock::new();
    PIPELINE.get_or_init(|| build(gpu)).as_ref()
}

fn build(gpu: &Gpu) -> Option<Pipeline> {
    let device = gpu.device();
    let blob_bytes = |blob: &ID3DBlob| {
        // SAFETY: el blob contiene `GetBufferSize` bytes válidos mientras viva.
        unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) }.to_vec()
    };
    let vs = blob_bytes(&compile(s!("vs"), s!("vs_5_0"))?);
    let ps = blob_bytes(&compile(s!("ps"), s!("ps_5_0"))?);
    let ps_y = blob_bytes(&compile(s!("ps_y"), s!("ps_5_0"))?);
    let ps_uv = blob_bytes(&compile(s!("ps_uv"), s!("ps_5_0"))?);
    let (mut pixel_y, mut pixel_uv, mut opaque) = (None, None, None);
    let (mut vertex, mut pixel, mut blend, mut sampler, mut rasterizer, mut params) = (None, None, None, None, None, None);
    let mut blend_desc = D3D11_BLEND_DESC::default();
    blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        SrcBlend: D3D11_BLEND_SRC_ALPHA,
        DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D11_BLEND_OP_ADD,
        // El lienzo es opaco: su alfa no cambia.
        SrcBlendAlpha: D3D11_BLEND_ZERO,
        DestBlendAlpha: D3D11_BLEND_ONE,
        BlendOpAlpha: D3D11_BLEND_OP_ADD,
        RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
    };
    let sampler_desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let raster_desc = D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, DepthClipEnable: true.into(), ..Default::default() };
    let buffer_desc = D3D11_BUFFER_DESC {
        ByteWidth: (8 * 16) as u32,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        ..Default::default()
    };
    // SAFETY: los descriptores y el bytecode son válidos y las salidas son locales.
    unsafe {
        device.CreateVertexShader(&vs, None, Some(&mut vertex)).ok()?;
        device.CreatePixelShader(&ps, None, Some(&mut pixel)).ok()?;
        device.CreatePixelShader(&ps_y, None, Some(&mut pixel_y)).ok()?;
        device.CreatePixelShader(&ps_uv, None, Some(&mut pixel_uv)).ok()?;
        let mut opaque_desc = D3D11_BLEND_DESC::default();
        opaque_desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
        device.CreateBlendState(&opaque_desc, Some(&mut opaque)).ok()?;
        device.CreateBlendState(&blend_desc, Some(&mut blend)).ok()?;
        device.CreateSamplerState(&sampler_desc, Some(&mut sampler)).ok()?;
        device.CreateRasterizerState(&raster_desc, Some(&mut rasterizer)).ok()?;
        device.CreateBuffer(&buffer_desc, None, Some(&mut params)).ok()?;
    }
    Some(Pipeline { vertex: vertex?, pixel: pixel?, pixel_y: pixel_y?, pixel_uv: pixel_uv?, opaque: opaque?, blend: blend?, sampler: sampler?, rasterizer: rasterizer?, params: params? })
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Params {
    quad: [f32; 4],
    layer: [f32; 4],
    canvas: [f32; 4],
    region: [f32; 4],
    shape: [f32; 4],
    color: [f32; 4],
    misc: [f32; 4],
    has_shape: [f32; 4],
}

fn rgb(rgb: u32) -> [f32; 4] {
    [f32::from((rgb >> 16) as u8) / 255.0, f32::from((rgb >> 8) as u8) / 255.0, f32::from(rgb as u8) / 255.0, 1.0]
}

/// Rectángulo de píxeles que toca una capa, recortado al lienzo (como el compositor de CPU).
fn bounds(layer: &Layer, width: usize, height: usize) -> Option<[f32; 4]> {
    let x0 = layer.x.floor().max(0.0);
    let y0 = layer.y.floor().max(0.0);
    let x1 = (layer.x + layer.w).ceil().min(width as f32);
    let y1 = (layer.y + layer.h).ceil().min(height as f32);
    (x1 > x0 && y1 > y0 && layer.w > 0.0 && layer.h > 0.0).then_some([x0, y0, x1 - x0, y1 - y0])
}

/// Lienzo BGRA opaco de `width`×`height` con `layers` encima de `background` (0xRRGGBB), pintado en la
/// GPU. `None` si no hay GPU o algo falla: el que llama usa entonces el compositor de CPU.
pub fn render(layers: &[Layer], width: usize, height: usize, background: u32) -> Option<PixelBuffer> {
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return None;
    }
    let gpu = gpu::get().filter(|g| !g.software)?;
    let pipeline = pipeline(gpu)?;
    let target = GpuImage::new(gpu, width, height)?;
    let device = gpu.device();
    // Texturas de las capas (las de memoria se suben una vez y quedan en su fotograma).
    let mut sources = Vec::with_capacity(layers.len());
    for layer in layers {
        sources.push(match &layer.content {
            Content::Frame(frame) => frame.gpu_texture(gpu),
            Content::Color(_) => None,
        });
    }
    let mut views = Vec::with_capacity(sources.len());
    for source in &sources {
        views.push(match source {
            Some(image) => image.view(gpu),
            None => None,
        });
    }
    let mut render_target = None;
    // SAFETY: `target.texture` es una textura con `BIND_RENDER_TARGET`.
    unsafe { device.CreateRenderTargetView(target.texture(), None, Some(&mut render_target)).ok()? };
    let render_target = render_target?;
    gpu.with_context(|context| {
        let bg = rgb(background);
        let viewport = D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: width as f32, Height: height as f32, MinDepth: 0.0, MaxDepth: 1.0 };
        // SAFETY: todos los objetos son del dispositivo de `gpu`; el contexto está en exclusiva.
        unsafe {
            context.OMSetRenderTargets(Some(&[Some(render_target.clone())]), None);
            context.RSSetViewports(Some(&[viewport]));
            context.ClearRenderTargetView(&render_target, &bg);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            context.VSSetShader(&pipeline.vertex, None);
            context.PSSetShader(&pipeline.pixel, None);
            context.VSSetConstantBuffers(0, Some(&[Some(pipeline.params.clone())]));
            context.PSSetConstantBuffers(0, Some(&[Some(pipeline.params.clone())]));
            context.PSSetSamplers(0, Some(&[Some(pipeline.sampler.clone())]));
            context.RSSetState(&pipeline.rasterizer);
            context.OMSetBlendState(&pipeline.blend, Some(&[0.0; 4]), 0xFFFF_FFFF);
            let canvas = [width as f32, height as f32, 0.0, 0.0];
            for (layer, view) in layers.iter().zip(&views) {
                let Some(quad) = bounds(layer, width, height) else { continue };
                // Una capa que no se pudo subir a la GPU se omite en vez de mandar toda la escena a la CPU.
                if matches!(layer.content, Content::Frame(_)) && view.is_none() {
                    continue;
                }
                let opacity = layer.opacity.clamp(0.0, 1.0);
                let shape = layer.shape;
                let mut params = Params {
                    quad,
                    layer: [layer.x, layer.y, layer.w, layer.h],
                    canvas,
                    region: layer.region,
                    shape: shape.map_or([0.0; 4], |s| [s.w, s.h, s.radius, s.border]),
                    color: [0.0, 0.0, 0.0, 1.0],
                    misc: [opacity, 0.0, 0.0, 0.0],
                    has_shape: [if shape.is_some() { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0],
                };
                let draw = |params: &Params, view: Option<&windows::Win32::Graphics::Direct3D11::ID3D11ShaderResourceView>| {
                    context.UpdateSubresource(&pipeline.params, 0, None, (params as *const Params).cast(), 0, 0);
                    context.PSSetShaderResources(0, Some(&[view.cloned()]));
                    context.Draw(4, 0);
                };
                if let Some((blur, alpha)) = layer.shadow {
                    if shape.is_some() {
                        params.misc = [opacity, 3.0, blur, alpha];
                        draw(&params, None);
                    }
                    continue;
                }
                if let Some(shape) = shape.filter(|s| s.border > 0.0) {
                    params.misc = [opacity, 2.0, 0.0, 0.0];
                    params.color = rgb(shape.border_rgb);
                    draw(&params, None);
                }
                match &layer.content {
                    Content::Color(color) => {
                        params.misc = [opacity, 1.0, 0.0, 0.0];
                        params.color = rgb(*color);
                        draw(&params, None);
                    }
                    Content::Frame(_) => {
                        params.misc = [opacity, 0.0, 0.0, 0.0];
                        draw(&params, view.as_ref());
                    }
                }
            }
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(None, None);
        }
    });
    Some(PixelBuffer::from_gpu(target))
}

/// Planos NV12 de un tamaño: destinos de render y texturas de lectura, que se reutilizan.
struct Planes {
    y: ID3D11Texture2D,
    uv: ID3D11Texture2D,
    y_view: ID3D11RenderTargetView,
    uv_view: ID3D11RenderTargetView,
    y_staging: ID3D11Texture2D,
    uv_staging: ID3D11Texture2D,
}

// SAFETY: texturas D3D11 que solo se usan con el cerrojo del contexto de `Gpu` puesto.
unsafe impl Send for Planes {}

fn planes(gpu: &Gpu, width: usize, height: usize) -> Option<Planes> {
    let make = |w: usize, h: usize, format, usage, bind: u32, cpu: u32| -> Option<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w as u32,
            Height: h as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            ..Default::default()
        };
        let mut texture = None;
        // SAFETY: `desc` es válido y `texture` recibe la textura nueva.
        unsafe { gpu.device().CreateTexture2D(&desc, None, Some(&mut texture)).ok()? };
        texture
    };
    let bind = D3D11_BIND_RENDER_TARGET.0 as u32;
    let read = D3D11_CPU_ACCESS_READ.0 as u32;
    let y = make(width, height, DXGI_FORMAT_R8_UNORM, D3D11_USAGE_DEFAULT, bind, 0)?;
    let uv = make(width / 2, height / 2, DXGI_FORMAT_R8G8_UNORM, D3D11_USAGE_DEFAULT, bind, 0)?;
    let (mut y_view, mut uv_view) = (None, None);
    // SAFETY: ambas texturas tienen `BIND_RENDER_TARGET`.
    unsafe {
        gpu.device().CreateRenderTargetView(&y, None, Some(&mut y_view)).ok()?;
        gpu.device().CreateRenderTargetView(&uv, None, Some(&mut uv_view)).ok()?;
    }
    Some(Planes {
        y_staging: make(width, height, DXGI_FORMAT_R8_UNORM, D3D11_USAGE_STAGING, 0, read)?,
        uv_staging: make(width / 2, height / 2, DXGI_FORMAT_R8G8_UNORM, D3D11_USAGE_STAGING, 0, read)?,
        y,
        uv,
        y_view: y_view?,
        uv_view: uv_view?,
    })
}

/// Convierte `frame` a NV12 (plano Y y después el UV entrelazado, sin relleno) en la GPU y baja el
/// resultado a `out`. `false` si no hay GPU o el tamaño no es par: se usa entonces la conversión de CPU.
pub fn to_nv12(frame: &PixelBuffer, out: &mut Vec<u8>) -> bool {
    let (width, height) = (frame.width(), frame.height());
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return false;
    }
    let Some(gpu) = gpu::get().filter(|g| !g.software) else { return false };
    let (Some(pipeline), Some(source)) = (pipeline(gpu), frame.gpu_texture(gpu)) else { return false };
    let Some(view) = source.view(gpu) else { return false };
    static PLANES: Mutex<Option<((usize, usize), Planes)>> = Mutex::new(None);
    let mut cache = PLANES.lock().unwrap_or_else(|e| e.into_inner());
    if cache.as_ref().is_none_or(|(size, _)| *size != (width, height)) {
        let Some(new) = planes(gpu, width, height) else { return false };
        *cache = Some(((width, height), new));
    }
    let planes = &cache.as_ref().expect("creado arriba").1;
    out.clear();
    out.resize(width * height * 3 / 2, 0);
    gpu.with_context(|context| {
        // SAFETY: todos los objetos son del dispositivo de `gpu`; el contexto está en exclusiva y los
        // mapeos se liberan antes de salir, leyendo solo dentro de los límites que da `RowPitch`.
        unsafe {
            draw_planes(context, pipeline, view, &planes.y_view, &planes.uv_view, width, height);
            let (luma, chroma) = out.split_at_mut(width * height);
            let copies: [(&ID3D11Texture2D, &ID3D11Texture2D, usize, usize, &mut [u8]); 2] = [
                (&planes.y_staging, &planes.y, width, height, luma),
                (&planes.uv_staging, &planes.uv, width, height / 2, chroma),
            ];
            for (staging, texture, row, rows, dst) in copies {
                context.CopyResource(staging, texture);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).is_err() {
                    return false;
                }
                let pitch = mapped.RowPitch as usize;
                for y in 0..rows {
                    let src = std::slice::from_raw_parts((mapped.pData as *const u8).add(y * pitch), row);
                    dst[y * row..(y + 1) * row].copy_from_slice(src);
                }
                context.Unmap(staging, 0);
            }
            true
        }
    })
}

/// Dibuja en `y_view` y `uv_view` los dos planos NV12 de la imagen `view`.
///
/// # Safety
/// Todos los objetos son del mismo dispositivo y `context` está en exclusiva.
unsafe fn draw_planes(
    context: &ID3D11DeviceContext,
    pipeline: &Pipeline,
    view: ID3D11ShaderResourceView,
    y_view: &ID3D11RenderTargetView,
    uv_view: &ID3D11RenderTargetView,
    width: usize,
    height: usize,
) {
    // SAFETY: lo garantiza el que llama.
    unsafe {
        context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
        context.VSSetShader(&pipeline.vertex, None);
        context.VSSetConstantBuffers(0, Some(&[Some(pipeline.params.clone())]));
        context.PSSetConstantBuffers(0, Some(&[Some(pipeline.params.clone())]));
        context.PSSetSamplers(0, Some(&[Some(pipeline.sampler.clone())]));
        context.PSSetShaderResources(0, Some(&[Some(view)]));
        context.RSSetState(&pipeline.rasterizer);
        context.OMSetBlendState(&pipeline.opaque, Some(&[0.0; 4]), 0xFFFF_FFFF);
        let passes = [
            (y_view, &pipeline.pixel_y, width, height),
            (uv_view, &pipeline.pixel_uv, width / 2, height / 2),
        ];
        for (target, shader, w, h) in passes {
            let params = Params {
                quad: [0.0, 0.0, w as f32, h as f32],
                layer: [0.0, 0.0, w as f32, h as f32],
                canvas: [w as f32, h as f32, 0.0, 0.0],
                ..Default::default()
            };
            context.UpdateSubresource(&pipeline.params, 0, None, (&params as *const Params).cast(), 0, 0);
            context.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: w as f32, Height: h as f32, MaxDepth: 1.0, ..Default::default() }]));
            context.PSSetShader(shader, None);
            context.Draw(4, 0);
        }
        context.PSSetShaderResources(0, Some(&[None]));
        context.OMSetRenderTargets(None, None);
    }
}

/// Como `to_nv12`, pero el resultado es una textura NV12 que se queda en la GPU, para el codificador de
/// hardware. `None` si no hay GPU o el tamaño no es par.
pub fn to_nv12_texture(frame: &PixelBuffer) -> Option<ID3D11Texture2D> {
    let (width, height) = (frame.width(), frame.height());
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return None;
    }
    let gpu = gpu::get().filter(|g| !g.software)?;
    let pipeline = pipeline(gpu)?;
    let view = frame.gpu_texture(gpu)?.view(gpu)?;
    // shortcut: textura nueva por fotograma porque el MFT asíncrono la retiene; reutilizarlas de un
    // fondo si la memoria de vídeo oscila a 4K60.
    let desc = D3D11_TEXTURE2D_DESC {
        Width: u32::try_from(width).ok()?,
        Height: u32::try_from(height).ok()?,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        ..Default::default()
    };
    let mut texture = None;
    // SAFETY: `desc` es válido y `texture` recibe la textura nueva.
    unsafe { gpu.device().CreateTexture2D(&desc, None, Some(&mut texture)).ok()? };
    let texture = texture?;
    // En una textura NV12 el formato de la vista elige el plano: R8 el Y y R8G8 el UV.
    let plane = |format| -> Option<ID3D11RenderTargetView> {
        let desc = D3D11_RENDER_TARGET_VIEW_DESC { Format: format, ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D, ..Default::default() };
        let mut view = None;
        // SAFETY: `texture` tiene `BIND_RENDER_TARGET` y el formato es el de uno de sus planos.
        unsafe { gpu.device().CreateRenderTargetView(&texture, Some(&desc), Some(&mut view)).ok()? };
        view
    };
    let (y_view, uv_view) = (plane(DXGI_FORMAT_R8_UNORM)?, plane(DXGI_FORMAT_R8G8_UNORM)?);
    // SAFETY: objetos del dispositivo de `gpu`, con el contexto en exclusiva.
    gpu.with_context(|context| unsafe { draw_planes(context, pipeline, view, &y_view, &uv_view, width, height) });
    Some(texture)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_from_the_gpu_matches_the_cpu_conversion() {
        if gpu::get().is_none_or(|g| g.software) {
            return;
        }
        let (w, h) = (64usize, 48usize);
        let mut data = Vec::new();
        for y in 0..h {
            for x in 0..w {
                data.extend_from_slice(&[(x * 4) as u8, (y * 5) as u8, ((x ^ y) * 3) as u8, 255]);
            }
        }
        let frame = PixelBuffer::from_bgra(w, h, w * 4, data).unwrap();
        let (mut gpu_out, mut cpu_out) = (Vec::new(), Vec::new());
        assert!(to_nv12(&frame, &mut gpu_out));
        super::super::video::bgra_to_nv12(&frame, &mut cpu_out).unwrap();
        assert_eq!(gpu_out.len(), cpu_out.len());
        let worst = gpu_out.iter().zip(&cpu_out).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        let mean = gpu_out.iter().zip(&cpu_out).map(|(a, b)| u32::from(a.abs_diff(*b))).sum::<u32>() as f64 / gpu_out.len() as f64;
        println!("NV12 GPU frente a CPU: peor {worst}, media {mean:.3}");
        assert!(worst <= 3 && mean < 0.7, "peor {worst}, media {mean}");
    }
}
