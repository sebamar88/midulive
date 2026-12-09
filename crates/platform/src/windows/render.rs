//! Compositor D3D11: pinta capas (imágenes, colores, formas redondeadas, bordes y sombras) sobre una
//! textura BGRA con un pixel shader. Equivale al compositor de CPU del motor, que sigue siendo la
//! referencia en los tests y el recurso si no hay GPU.

use super::cv::PixelBuffer;
use super::gpu::{self, Gpu, GpuImage};
use std::sync::OnceLock;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
    D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_ZERO, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER,
    D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_RASTERIZER_DESC,
    D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
    ID3D11BlendState, ID3D11Buffer, ID3D11PixelShader, ID3D11RasterizerState, ID3D11SamplerState, ID3D11VertexShader,
};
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
        device.CreateBlendState(&blend_desc, Some(&mut blend)).ok()?;
        device.CreateSamplerState(&sampler_desc, Some(&mut sampler)).ok()?;
        device.CreateRasterizerState(&raster_desc, Some(&mut rasterizer)).ok()?;
        device.CreateBuffer(&buffer_desc, None, Some(&mut params)).ok()?;
    }
    Some(Pipeline { vertex: vertex?, pixel: pixel?, blend: blend?, sampler: sampler?, rasterizer: rasterizer?, params: params? })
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
    let gpu = gpu::get()?;
    let pipeline = pipeline(gpu)?;
    let target = GpuImage::new(gpu, width, height)?;
    let device = gpu.device();
    // Texturas de las capas (las de memoria se suben una vez y quedan en su fotograma).
    let mut sources = Vec::with_capacity(layers.len());
    for layer in layers {
        sources.push(match &layer.content {
            Content::Frame(frame) => Some(frame.gpu_texture(gpu)?),
            Content::Color(_) => None,
        });
    }
    let mut views = Vec::with_capacity(sources.len());
    for source in &sources {
        views.push(match source {
            Some(image) => Some(image.view(gpu)?),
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
