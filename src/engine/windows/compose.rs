//! Compositor de Windows. Resuelve la escena en capas (igual que `compositor::compose_at` en
//! macOS) y las pinta en la GPU (`platform::render`) o, de reserva, en CPU.

use crate::config::{Mask, Scene, Source, SourceKind, contain};
use crate::engine::sys::PixelBuffer;

pub use platform::render::{Content, FULL_REGION, Layer, Shape};

/// Resuelve `scene` en capas. `frame_for` da la imagen de cada fuente (captura, imagen, texto…).
/// Devuelve también el tamaño sin recortar de cada fuente con imagen, para el recorte.
pub fn layers_for(
    scene: &Scene,
    mut frame_for: impl FnMut(&Source) -> Option<PixelBuffer>,
    mut note_size: impl FnMut(u64, (f32, f32)),
    mut special: impl FnMut(&Source) -> Option<Vec<Layer>>,
) -> Vec<Layer> {
    let mut layers = Vec::with_capacity(scene.sources.len());
    for source in &scene.sources {
        if !source.visible || source.w < 1.0 || source.h < 1.0 || source.opacity <= 0.001 {
            continue;
        }
        // Fuentes que se resuelven en varias capas propias (chat, alertas): no pasan por `frame_for`.
        if matches!(source.kind, SourceKind::Chat(_) | SourceKind::ChatFeed(_) | SourceKind::TwitchAlerts(_)) {
            layers.extend(special(source).unwrap_or_default());
            continue;
        }
        if let SourceKind::Color { rgb } = &source.kind {
            note_size(source.id, (source.w, source.h));
            layers.push(Layer::color(*rgb, source.rect(), source.opacity));
            continue;
        }
        let Some(frame) = frame_for(source) else { continue };
        let (iw, ih) = (frame.width() as f32, frame.height() as f32);
        if iw < 1.0 || ih < 1.0 {
            continue;
        }
        note_size(source.id, (iw, ih));
        // "Contain": la parte visible nunca se deforma dentro de su rectángulo.
        let ((x, y, w, h), _) = contain(source.rect(), source.crop.visible((iw, ih)));
        let region = source.crop.uv((iw, ih));
        let effects = &source.effects;
        let radius = match effects.mask {
            Mask::None => 0.0,
            Mask::Rounded => effects.radius.max(0.0),
            Mask::Circle => 1.0e6,
        };
        let border = effects.border_width.clamp(0.0, w.min(h) / 2.0);
        // El círculo es de verdad un círculo, centrado en la imagen (no una cápsula).
        let (shape_w, shape_h) = if effects.mask == Mask::Circle { (w.min(h), w.min(h)) } else { (w, h) };
        let shape = Shape { w: shape_w, h: shape_h, radius, border, border_rgb: effects.border_rgb };
        if effects.shadow {
            let blur = (w.min(h) * 0.05).clamp(6.0, 48.0);
            let dy = blur * 0.45;
            layers.push(Layer {
                content: Content::Color(0),
                x: x - blur * 1.5,
                y: y - blur * 1.5 + dy,
                w: w + blur * 3.0,
                h: h + blur * 3.0,
                opacity: source.opacity,
                region,
                shape: Some(shape),
                shadow: Some((blur, 0.5)),
            });
        }
        let shaped = effects.mask != Mask::None || border > 0.0;
        layers.push(Layer {
            content: Content::Frame(frame),
            x,
            y,
            w,
            h,
            opacity: source.opacity,
            region,
            shape: shaped.then_some(shape),
            shadow: None,
        });
    }
    layers
}

// ---------- Pintado ----------

/// Lienzo BGRA opaco de `width`×`height` con `layers` encima de `background` (0xRRGGBB). Se pinta en
/// la GPU; sin GPU, o si algo falla, en CPU.
pub fn render(layers: &[Layer], width: usize, height: usize, background: u32) -> Option<PixelBuffer> {
    platform::render::render(layers, width, height, background).or_else(|| render_cpu(layers, width, height, background))
}

/// El compositor de CPU: la referencia con la que se comprueba el de GPU, y el recurso sin GPU.
pub fn render_cpu(layers: &[Layer], width: usize, height: usize, background: u32) -> Option<PixelBuffer> {
    if width == 0 || height == 0 {
        return None;
    }
    let bg = [background as u8, (background >> 8) as u8, (background >> 16) as u8, 255];
    let mut canvas: Vec<u8> = bg.repeat(width * height);
    for layer in layers {
        match layer.shadow {
            Some((blur, alpha)) => paint_shadow(&mut canvas, width, height, layer, blur, alpha),
            None => paint_layer(&mut canvas, width, height, layer),
        }
    }
    PixelBuffer::from_bgra(width, height, width * 4, canvas)
}

/// Rectángulo de píxeles que toca una capa, recortado al lienzo.
fn bounds(layer: &Layer, width: usize, height: usize, grow: f32) -> Option<(usize, usize, usize, usize)> {
    let x0 = (layer.x - grow).floor().max(0.0);
    let y0 = (layer.y - grow).floor().max(0.0);
    let x1 = (layer.x + layer.w + grow).ceil().min(width as f32);
    let y1 = (layer.y + layer.h + grow).ceil().min(height as f32);
    (x1 > x0 && y1 > y0 && layer.w > 0.0 && layer.h > 0.0).then_some((x0 as usize, y0 as usize, x1 as usize, y1 as usize))
}

/// Cobertura (0..1) de un rectángulo redondeado centrado en (cx, cy) en el punto (px, py), y la
/// de su interior sin el borde. Distancia con signo: negativa dentro.
fn coverage(shape: &Shape, cx: f32, cy: f32, px: f32, py: f32) -> (f32, f32) {
    let (hw, hh) = (shape.w / 2.0, shape.h / 2.0);
    let r = shape.radius.clamp(0.0, hw.min(hh));
    let (qx, qy) = ((px - cx).abs() - (hw - r), (py - cy).abs() - (hh - r));
    let d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r;
    let outer = (0.5 - d).clamp(0.0, 1.0);
    let inner = if shape.border > 0.0 { (0.5 - (d + shape.border)).clamp(0.0, 1.0) } else { outer };
    (outer, inner)
}

/// Filas de `y0..y1` repartidas entre hilos; `work` recibe el rango de filas y su trozo del lienzo.
fn in_bands(canvas: &mut [u8], width: usize, y0: usize, y1: usize, work: impl Fn(usize, usize, &mut [u8]) + Sync) {
    let rows = y1 - y0;
    let threads = if rows * width < 40_000 { 1 } else { std::thread::available_parallelism().map_or(1, |n| n.get().min(4)) };
    let tail = &mut canvas[y0 * width * 4..y1 * width * 4];
    if threads == 1 {
        work(y0, y1, tail);
        return;
    }
    let per = rows.div_ceil(threads);
    std::thread::scope(|scope| {
        for (n, chunk) in tail.chunks_mut(per * width * 4).enumerate() {
            let work = &work;
            let start = y0 + n * per;
            let end = (start + per).min(y1);
            scope.spawn(move || work(start, end, chunk));
        }
    });
}

#[inline]
fn blend(dst: &mut [u8], b: f32, g: f32, r: f32, alpha: f32) {
    if alpha <= 0.0 {
        return;
    }
    let inv = 1.0 - alpha;
    dst[0] = (b * alpha + f32::from(dst[0]) * inv + 0.5) as u8;
    dst[1] = (g * alpha + f32::from(dst[1]) * inv + 0.5) as u8;
    dst[2] = (r * alpha + f32::from(dst[2]) * inv + 0.5) as u8;
}

fn rgb_parts(rgb: u32) -> (f32, f32, f32) {
    (f32::from(rgb as u8), f32::from((rgb >> 8) as u8), f32::from((rgb >> 16) as u8))
}

fn paint_layer(canvas: &mut [u8], width: usize, height: usize, layer: &Layer) {
    let Some((x0, y0, x1, y1)) = bounds(layer, width, height, 0.0) else { return };
    let opacity = layer.opacity.clamp(0.0, 1.0);
    let (cx, cy) = (layer.x + layer.w / 2.0, layer.y + layer.h / 2.0);
    let shape = layer.shape;
    match &layer.content {
        Content::Color(rgb) => {
            let (b, g, r) = rgb_parts(*rgb);
            in_bands(canvas, width, y0, y1, |ya, yb, chunk| {
                for y in ya..yb {
                    let row = &mut chunk[(y - ya) * width * 4..(y - ya + 1) * width * 4];
                    for x in x0..x1 {
                        let mut alpha = opacity;
                        if let Some(shape) = &shape {
                            let (outer, inner) = coverage(shape, cx, cy, x as f32 + 0.5, y as f32 + 0.5);
                            if shape.border > 0.0 {
                                let (bb, bg, br) = rgb_parts(shape.border_rgb);
                                blend(&mut row[x * 4..x * 4 + 4], bb, bg, br, (outer - inner) * opacity);
                            }
                            alpha *= inner;
                        }
                        blend(&mut row[x * 4..x * 4 + 4], b, g, r, alpha);
                    }
                }
            });
        }
        Content::Frame(frame) => {
            let (sw, sh) = (frame.width(), frame.height());
            let Some(lock) = frame.lock_read() else { return };
            let Some(plane) = lock.plane(0) else { return };
            let (data, stride) = (plane.data, plane.stride);
            let [u0, v0, u1, v1] = layer.region;
            // Columnas de origen precalculadas: índices y peso (0..256) de la segunda muestra.
            let cols: Vec<(usize, usize, u32)> = (x0..x1)
                .map(|x| {
                    let t = (x as f32 + 0.5 - layer.x) / layer.w;
                    let s = ((u0 + (u1 - u0) * t) * sw as f32 - 0.5).clamp(0.0, sw as f32 - 1.0);
                    let a = s.floor() as usize;
                    (a, (a + 1).min(sw - 1), ((s - a as f32) * 256.0) as u32)
                })
                .collect();
            in_bands(canvas, width, y0, y1, |ya, yb, chunk| {
                for y in ya..yb {
                    let t = (y as f32 + 0.5 - layer.y) / layer.h;
                    let s = ((v0 + (v1 - v0) * t) * sh as f32 - 0.5).clamp(0.0, sh as f32 - 1.0);
                    let (ra, rb, wy) = (s.floor() as usize, (s.floor() as usize + 1).min(sh - 1), ((s - s.floor()) * 256.0) as u32);
                    let row = &mut chunk[(y - ya) * width * 4..(y - ya + 1) * width * 4];
                    for (i, &(ca, cb, wx)) in cols.iter().enumerate() {
                        let x = x0 + i;
                        let at = |r: usize, c: usize| &data[r * stride + c * 4..r * stride + c * 4 + 4];
                        let (p00, p01, p10, p11) = (at(ra, ca), at(ra, cb), at(rb, ca), at(rb, cb));
                        let mix = |k: usize| -> f32 {
                            let top = u32::from(p00[k]) * (256 - wx) + u32::from(p01[k]) * wx;
                            let bottom = u32::from(p10[k]) * (256 - wx) + u32::from(p11[k]) * wx;
                            ((top * (256 - wy) + bottom * wy) >> 16) as f32
                        };
                        let mut alpha = opacity * mix(3) / 255.0;
                        if let Some(shape) = &shape {
                            let (outer, inner) = coverage(shape, cx, cy, x as f32 + 0.5, y as f32 + 0.5);
                            if shape.border > 0.0 {
                                let (bb, bg, br) = rgb_parts(shape.border_rgb);
                                blend(&mut row[x * 4..x * 4 + 4], bb, bg, br, (outer - inner) * opacity);
                            }
                            alpha *= inner;
                        }
                        blend(&mut row[x * 4..x * 4 + 4], mix(0), mix(1), mix(2), alpha);
                    }
                }
            });
        }
    }
}

/// Sombra: la silueta de `shape` (centrada en la capa, que ya viene ampliada) desenfocada.
fn paint_shadow(canvas: &mut [u8], width: usize, height: usize, layer: &Layer, blur: f32, alpha: f32) {
    let Some(shape) = layer.shape else { return };
    let Some((x0, y0, x1, y1)) = bounds(layer, width, height, 0.0) else { return };
    // Tres pasadas de desenfoque de caja ≈ gaussiano con desviación `blur / 2`.
    let radius = ((blur / 2.0) * 0.8).round().max(1.0) as usize;
    // La máscara sobresale del lienzo lo que alcanza el desenfoque: si se recortara, la sombra de una
    // capa que se sale se aclararía junto al borde.
    let pad = radius * 3;
    let (bw, bh) = (x1 - x0 + 2 * pad, y1 - y0 + 2 * pad);
    let (left, top) = (x0 as f32 - pad as f32, y0 as f32 - pad as f32);
    let (cx, cy) = (layer.x + layer.w / 2.0, layer.y + layer.h / 2.0);
    let mut mask = vec![0f32; bw * bh];
    for y in 0..bh {
        for x in 0..bw {
            let silhouette = Shape { border: 0.0, ..shape };
            mask[y * bw + x] = coverage(&silhouette, cx, cy, left + x as f32 + 0.5, top + y as f32 + 0.5).0;
        }
    }
    for _ in 0..3 {
        box_blur(&mut mask, bw, bh, radius);
    }
    let opacity = layer.opacity.clamp(0.0, 1.0) * alpha;
    for y in 0..y1 - y0 {
        let row = &mut canvas[((y0 + y) * width + x0) * 4..((y0 + y) * width + x1) * 4];
        for x in 0..x1 - x0 {
            blend(&mut row[x * 4..x * 4 + 4], 0.0, 0.0, 0.0, mask[(y + pad) * bw + x + pad] * opacity);
        }
    }
}

pub(super) fn box_blur(data: &mut [f32], w: usize, h: usize, radius: usize) {
    let window = (radius * 2 + 1) as f32;
    let mut line = vec![0f32; w.max(h)];
    for y in 0..h {
        blur_line(&mut data[y * w..(y + 1) * w], &mut line[..w], radius, window);
    }
    let mut column = vec![0f32; h];
    for x in 0..w {
        for y in 0..h {
            column[y] = data[y * w + x];
        }
        blur_line(&mut column, &mut line[..h], radius, window);
        for y in 0..h {
            data[y * w + x] = column[y];
        }
    }
}

fn blur_line(line: &mut [f32], scratch: &mut [f32], radius: usize, window: f32) {
    let n = line.len();
    let mut sum: f32 = (0..=radius.min(n - 1)).map(|i| line[i]).sum();
    for i in 0..n {
        scratch[i] = sum / window;
        let add = i + radius + 1;
        if add < n {
            sum += line[add];
        }
        if i >= radius {
            sum -= line[i - radius];
        }
    }
    line.copy_from_slice(scratch);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Crop, Effects, SourceKind};

    #[test]
    fn a_shadow_does_not_fade_at_the_canvas_edge() {
        // El valor en la columna central de una sombra, entera dentro del lienzo y a medias fuera.
        let center = |x: f32| {
            let shape = Shape { w: 40.0, h: 40.0, radius: 0.0, border: 0.0, border_rgb: 0 };
            let layer = Layer {
                content: Content::Color(0),
                x,
                y: 20.0,
                w: 80.0,
                h: 80.0,
                opacity: 1.0,
                region: FULL_REGION,
                shape: Some(shape),
                shadow: Some((20.0, 1.0)),
            };
            let frame = render_cpu(&[layer], 200, 120, 0xFFFFFF).unwrap();
            let lock = frame.lock_read().unwrap();
            let plane = lock.plane(0).unwrap();
            plane.data[60 * plane.stride + (x + 40.0) as usize * 4]
        };
        assert!(center(-40.0).abs_diff(center(60.0)) <= 1, "{} frente a {}", center(-40.0), center(60.0));
    }

    fn solid(w: usize, h: usize, bgra: [u8; 4]) -> PixelBuffer {
        PixelBuffer::from_bgra(w, h, w * 4, bgra.repeat(w * h)).unwrap()
    }

    fn px(frame: &PixelBuffer, x: usize, y: usize) -> [u8; 4] {
        let lock = frame.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        plane.data[y * plane.stride + x * 4..][..4].try_into().unwrap()
    }

    fn frame_layer(frame: PixelBuffer, rect: (f32, f32, f32, f32)) -> Layer {
        Layer { content: Content::Frame(frame), x: rect.0, y: rect.1, w: rect.2, h: rect.3, opacity: 1.0, region: FULL_REGION, shape: None, shadow: None }
    }

    #[test]
    fn an_empty_scene_is_the_background() {
        let out = render(&[], 4, 4, 0x102030).unwrap();
        assert_eq!(px(&out, 3, 3), [0x30, 0x20, 0x10, 255]);
    }

    #[test]
    fn a_frame_lands_in_its_rectangle_only() {
        let layer = frame_layer(solid(4, 4, [0, 0, 255, 255]), (2.0, 2.0, 4.0, 4.0));
        let out = render(&[layer], 8, 8, 0).unwrap();
        assert_eq!(px(&out, 1, 1), [0, 0, 0, 255]);
        assert_eq!(px(&out, 2, 2), [0, 0, 255, 255]);
        assert_eq!(px(&out, 5, 5), [0, 0, 255, 255]);
        assert_eq!(px(&out, 6, 6), [0, 0, 0, 255]);
    }

    #[test]
    fn later_layers_cover_earlier_ones() {
        let a = frame_layer(solid(2, 2, [255, 0, 0, 255]), (0.0, 0.0, 4.0, 4.0));
        let b = Layer::color(0x00FF00, (1.0, 1.0, 2.0, 2.0), 1.0);
        let out = render(&[a, b], 4, 4, 0).unwrap();
        assert_eq!(px(&out, 0, 0), [255, 0, 0, 255]);
        assert_eq!(px(&out, 1, 1), [0, 255, 0, 255]);
    }

    #[test]
    fn opacity_blends_with_what_is_below() {
        let out = render(&[Layer::color(0xFFFFFF, (0.0, 0.0, 2.0, 2.0), 0.5)], 2, 2, 0).unwrap();
        let [b, g, r, a] = px(&out, 0, 0);
        assert!((127..=129).contains(&b) && b == g && g == r && a == 255, "{b}");
    }

    #[test]
    fn a_translucent_source_pixel_blends_too() {
        let layer = frame_layer(solid(2, 2, [255, 255, 255, 128]), (0.0, 0.0, 2.0, 2.0));
        let out = render(&[layer], 2, 2, 0).unwrap();
        assert!((126..=130).contains(&px(&out, 0, 0)[0]));
    }

    /// Compara el compositor de GPU con el de CPU en una escena con de todo.
    #[test]
    fn the_gpu_compositor_matches_the_cpu_one() {
        if platform::gpu::get().is_none_or(|gpu| gpu.software) {
            return;
        }
        let (w, h) = (320usize, 180usize);
        let gradient = |fw: usize, fh: usize| {
            let mut data = Vec::with_capacity(fw * fh * 4);
            for y in 0..fh {
                for x in 0..fw {
                    data.extend_from_slice(&[(x * 255 / fw) as u8, (y * 255 / fh) as u8, ((x + y) * 255 / (fw + fh)) as u8, 255]);
                }
            }
            PixelBuffer::from_bgra(fw, fh, fw * 4, data).unwrap()
        };
        let shape = Shape { w: 100.0, h: 70.0, radius: 14.0, border: 4.0, border_rgb: 0x33CC99 };
        let layers = vec![
            // Una captura grande reducida al lienzo.
            frame_layer(gradient(640, 360), (0.0, 0.0, 320.0, 180.0)),
            Layer::color(0x2244AA, (20.5, 10.25, 60.0, 40.0), 0.6),
            Layer { shadow: Some((12.0, 0.5)), shape: Some(shape), x: 150.0, y: 20.0, w: 100.0, h: 70.0, ..Layer::color(0, (0.0, 0.0, 1.0, 1.0), 1.0) },
            Layer { shape: Some(shape), region: [0.25, 0.25, 0.75, 0.75], opacity: 0.9, ..frame_layer(gradient(64, 48), (162.0, 32.0, 100.0, 70.0)) },
            Layer { shape: Some(Shape { w: 60.0, h: 60.0, radius: 1.0e6, border: 0.0, border_rgb: 0 }), ..frame_layer(gradient(30, 30), (30.0, 100.0, 60.0, 60.0)) },
        ];
        let (gpu, cpu) = (platform::render::render(&layers, w, h, 0x101010).expect("GPU"), render_cpu(&layers, w, h, 0x101010).unwrap());
        let (g, c) = (gpu.to_tight_bgra(), cpu.to_tight_bgra());
        let diffs: Vec<u32> = g.iter().zip(&c).map(|(a, b)| u32::from(a.abs_diff(*b))).collect();
        let mean = diffs.iter().sum::<u32>() as f64 / diffs.len() as f64;
        let big = diffs.iter().filter(|d| **d > 12).count();
        println!("diferencia media {mean:.3}, canales con más de 12 de diferencia: {big} de {}", diffs.len());
        assert!(mean < 0.8, "media {mean}");
        assert!(big * 100 < diffs.len(), "{big} canales muy distintos");
    }

    #[test]
    fn a_region_shows_only_part_of_the_frame() {
        // Mitad izquierda azul, mitad derecha roja; se enseña sólo la derecha.
        let mut data = Vec::new();
        for _ in 0..2 {
            data.extend_from_slice(&[255, 0, 0, 255, 255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 255]);
        }
        let frame = PixelBuffer::from_bgra(4, 2, 16, data).unwrap();
        let mut layer = frame_layer(frame, (0.0, 0.0, 2.0, 2.0));
        layer.region = [0.5, 0.0, 1.0, 1.0];
        let out = render(&[layer], 2, 2, 0).unwrap();
        assert_eq!(px(&out, 0, 0), [0, 0, 255, 255]);
        assert_eq!(px(&out, 1, 1), [0, 0, 255, 255]);
    }

    #[test]
    fn a_layer_partly_off_the_canvas_is_clipped_without_panicking() {
        let out = render(&[Layer::color(0xFFFFFF, (-5.0, -5.0, 8.0, 8.0), 1.0), Layer::color(0xFF0000, (3.0, 3.0, 50.0, 50.0), 1.0)], 4, 4, 0).unwrap();
        assert_eq!(px(&out, 0, 0), [255, 255, 255, 255]);
        assert_eq!(px(&out, 3, 3), [0, 0, 255, 255]);
    }

    #[test]
    fn rounded_corners_cut_the_corner_but_not_the_middle() {
        let mut layer = Layer::color(0xFFFFFF, (0.0, 0.0, 20.0, 20.0), 1.0);
        layer.shape = Some(Shape { w: 20.0, h: 20.0, radius: 8.0, border: 0.0, border_rgb: 0 });
        let out = render(&[layer], 20, 20, 0).unwrap();
        assert_eq!(px(&out, 0, 0)[0], 0, "esquina");
        assert_eq!(px(&out, 10, 10)[0], 255, "centro");
        assert_eq!(px(&out, 10, 0)[0], 255, "borde recto");
    }

    #[test]
    fn a_circle_mask_is_round() {
        let mut layer = Layer::color(0xFFFFFF, (0.0, 0.0, 20.0, 20.0), 1.0);
        layer.shape = Some(Shape { w: 20.0, h: 20.0, radius: 1.0e6, border: 0.0, border_rgb: 0 });
        let out = render(&[layer], 20, 20, 0).unwrap();
        assert_eq!(px(&out, 1, 1)[0], 0);
        assert_eq!(px(&out, 10, 10)[0], 255);
        assert_eq!(px(&out, 19, 0)[0], 0);
        assert!(px(&out, 10, 0)[0] > 200, "el círculo toca el centro de cada lado");
    }

    #[test]
    fn a_border_is_drawn_inside_the_shape() {
        let mut layer = Layer::color(0x000000, (0.0, 0.0, 20.0, 20.0), 1.0);
        layer.shape = Some(Shape { w: 20.0, h: 20.0, radius: 0.0, border: 3.0, border_rgb: 0xFF0000 });
        let out = render(&[layer], 20, 20, 0x0000FF).unwrap();
        assert_eq!(px(&out, 1, 10), [0, 0, 255, 255], "borde rojo");
        assert_eq!(px(&out, 10, 10), [0, 0, 0, 255], "interior negro");
    }

    #[test]
    fn a_shadow_darkens_around_the_shape_and_fades_out() {
        let mut layer = Layer::color(0, (10.0, 10.0, 40.0, 40.0), 1.0);
        layer.shape = Some(Shape { w: 20.0, h: 20.0, radius: 0.0, border: 0.0, border_rgb: 0 });
        layer.shadow = Some((8.0, 0.5));
        let out = render(&[layer], 60, 60, 0xFFFFFF).unwrap();
        assert!(px(&out, 30, 30)[0] < 160, "bajo la forma");
        assert!(px(&out, 30, 18)[0] < 255, "alrededor se oscurece");
        assert_eq!(px(&out, 2, 2)[0], 255, "lejos no");
    }

    #[test]
    fn layers_for_skips_hidden_and_tiny_sources_and_keeps_order() {
        let mut scene = Scene::new("s");
        let mut shown = Source::new("a", SourceKind::Color { rgb: 0xFF0000 }, (100, 100));
        shown.w = 50.0;
        shown.h = 50.0;
        let mut hidden = shown.clone();
        hidden.visible = false;
        let mut tiny = shown.clone();
        tiny.w = 0.5;
        let mut second = shown.clone();
        second.kind = SourceKind::Color { rgb: 0x00FF00 };
        scene.sources = vec![shown, hidden, tiny, second];
        let layers = layers_for(&scene, |_| None, |_, _| {}, |_| None);
        assert_eq!(layers.len(), 2);
        assert!(matches!(layers[0].content, Content::Color(0xFF0000)));
        assert!(matches!(layers[1].content, Content::Color(0x00FF00)));
    }

    #[test]
    fn layers_for_fits_the_visible_part_inside_the_rectangle_without_stretching() {
        let mut scene = Scene::new("s");
        let mut source = Source::new("d", SourceKind::Display { display_id: 1, show_cursor: false, uuid: None }, (200, 100));
        source.x = 0.0;
        source.y = 0.0;
        source.w = 100.0;
        source.h = 100.0;
        scene.sources = vec![source];
        let mut noted = None;
        let layers = layers_for(&scene, |_| Some(solid(200, 100, [1, 2, 3, 255])), |id, size| noted = Some((id, size)), |_| None);
        assert_eq!(noted.unwrap().1, (200.0, 100.0));
        let layer = &layers[0];
        assert_eq!((layer.w, layer.h), (100.0, 50.0));
        assert_eq!((layer.x, layer.y), (0.0, 25.0));
    }

    #[test]
    fn crop_selects_the_region_and_resizes_the_layer() {
        let mut scene = Scene::new("s");
        let mut source = Source::new("d", SourceKind::Display { display_id: 1, show_cursor: false, uuid: None }, (200, 100));
        source.w = 200.0;
        source.h = 100.0;
        source.crop = Crop { left: 100.0, top: 0.0, right: 0.0, bottom: 0.0 };
        scene.sources = vec![source];
        let layers = layers_for(&scene, |_| Some(solid(200, 100, [0; 4])), |_, _| {}, |_| None);
        assert_eq!(layers[0].region, [0.5, 0.0, 1.0, 1.0]);
        assert_eq!((layers[0].x, layers[0].y, layers[0].w, layers[0].h), (50.0, 0.0, 100.0, 100.0));
    }

    #[test]
    fn chat_sources_are_resolved_by_the_special_hook_in_scene_order() {
        let mut scene = Scene::new("s");
        let mut below = Source::new("a", SourceKind::Color { rgb: 0xFF0000 }, (10, 10));
        (below.w, below.h) = (10.0, 10.0);
        let mut chat = Source::new("Chat", SourceKind::Chat(Default::default()), (10, 10));
        (chat.w, chat.h) = (10.0, 10.0);
        let mut above = below.clone();
        above.kind = SourceKind::Color { rgb: 0x00FF00 };
        scene.sources = vec![below, chat, above];
        let layers = layers_for(&scene, |_| None, |_, _| {}, |_| Some(vec![Layer::color(0x0000FF, (0.0, 0.0, 1.0, 1.0), 1.0)]));
        let colors: Vec<_> = layers.iter().map(|l| match l.content { Content::Color(c) => c, _ => 0 }).collect();
        assert_eq!(colors, vec![0xFF0000, 0x0000FF, 0x00FF00]);
        // Sin nada que mostrar, la fuente no aporta capas.
        assert_eq!(layers_for(&scene, |_| None, |_, _| {}, |_| None).len(), 2);
    }

    #[test]
    fn effects_add_a_shadow_layer_below_the_source() {
        let mut scene = Scene::new("s");
        let mut source = Source::new("d", SourceKind::Display { display_id: 1, show_cursor: false, uuid: None }, (100, 100));
        source.w = 100.0;
        source.h = 100.0;
        source.effects = Effects { shadow: true, ..Effects::default() };
        scene.sources = vec![source];
        let layers = layers_for(&scene, |_| Some(solid(100, 100, [0; 4])), |_, _| {}, |_| None);
        assert_eq!(layers.len(), 2);
        assert!(layers[0].shadow.is_some() && layers[1].shadow.is_none());
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    #[test]
    #[ignore = "mide el tiempo de un fotograma 1080p: cargo test --release -- --ignored --nocapture"]
    fn one_1080p_frame_with_a_scaled_display_and_a_rounded_camera() {
        let big = PixelBuffer::from_bgra(2560, 1440, 2560 * 4, vec![90; 2560 * 1440 * 4]).unwrap();
        let cam = PixelBuffer::from_bgra(1280, 720, 1280 * 4, vec![200; 1280 * 720 * 4]).unwrap();
        let screen = Layer { content: Content::Frame(big), x: 0.0, y: 0.0, w: 1920.0, h: 1080.0, opacity: 1.0, region: FULL_REGION, shape: None, shadow: None };
        let shape = Shape { w: 480.0, h: 270.0, radius: 32.0, border: 4.0, border_rgb: 0xFFFFFF };
        let shadow = Layer { content: Content::Color(0), x: 1380.0, y: 760.0, w: 480.0 + 48.0, h: 270.0 + 48.0, opacity: 1.0, region: FULL_REGION, shape: Some(shape), shadow: Some((13.0, 0.5)) };
        let camera = Layer { content: Content::Frame(cam), x: 1400.0, y: 780.0, w: 480.0, h: 270.0, opacity: 1.0, region: FULL_REGION, shape: Some(shape), shadow: None };
        let layers = [screen, shadow, camera];
        let start = std::time::Instant::now();
        for _ in 0..20 {
            render(&layers, 1920, 1080, 0).unwrap();
        }
        println!("1080p: {:?} por fotograma", start.elapsed() / 20);
    }
}
