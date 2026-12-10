//! Tarjetas: imágenes hechas de rectángulos redondeados, imágenes y textos (la cuenta atrás, el
//! texto suelto, el chat). Equivalen a `Card` de `compositor.rs` en macOS, con el origen arriba a la
//! izquierda y rasterizadas en CPU. El resultado es un `PixelBuffer` BGRA de alfa directo, igual que
//! las capturas, que entra en el compositor como cualquier otra fuente.

use crate::config::{Countdown, CountdownFont, CountdownStyle, CountdownWeight};
use crate::engine::sys::PixelBuffer;
use platform::text::{self, Family, TextStyle};

pub type Rect = (f32, f32, f32, f32);

/// Rectángulo redondeado relleno de un color.
pub struct Fill {
    pub rect: Rect,
    pub rgb: u32,
    pub alpha: f32,
    pub radius: f32,
}

impl Fill {
    /// Ocupa toda la tarjeta (el fondo).
    pub fn whole(size: (f32, f32), rgb: u32, alpha: f32, radius: f32) -> Self {
        Self { rect: (0.0, 0.0, size.0, size.1), rgb, alpha, radius }
    }
}

pub struct CardImage {
    pub image: PixelBuffer,
    pub rect: Rect,
    /// Recorta la imagen a un rectángulo con esta esquina (un avatar: la mitad del lado).
    pub radius: f32,
}

impl CardImage {
    /// `image` entera y centrada en `area`, sin deformarla.
    pub fn contained(image: PixelBuffer, area: Rect) -> Self {
        let (iw, ih) = (image.width().max(1) as f32, image.height().max(1) as f32);
        let scale = (area.2 / iw).min(area.3 / ih);
        let (w, h) = (iw * scale, ih * scale);
        Self { image, rect: (area.0 + (area.2 - w) / 2.0, area.1 + (area.3 - h) / 2.0, w, h), radius: 0.0 }
    }
}

#[derive(Default)]
pub struct Card {
    pub size: (f32, f32),
    /// Se pintan en orden, antes que las imágenes y los textos.
    pub fills: Vec<Fill>,
    pub images: Vec<CardImage>,
    /// Cada texto ya dibujado, con la esquina superior izquierda de su caja.
    pub texts: Vec<(PixelBuffer, f32, f32)>,
    /// Desenfoque de la sombra de imágenes y textos (0 = sin sombra).
    pub shadow: f32,
}

impl Card {
    /// Un texto suelto, del tamaño de su caja.
    pub fn text(block: PixelBuffer) -> Self {
        Self { size: (block.width() as f32, block.height() as f32), texts: vec![(block, 0.0, 0.0)], ..Self::default() }
    }

    pub fn pixel_size(&self) -> (f32, f32) {
        (self.size.0.ceil(), self.size.1.ceil())
    }
}

// ---------- Rasterizado ----------

/// Sobre `dst` (alfa directo) pone `rgb` con cobertura `alpha`.
fn over(dst: &mut [u8], b: f32, g: f32, r: f32, alpha: f32) {
    if alpha <= 0.0 {
        return;
    }
    let da = f32::from(dst[3]) / 255.0;
    let out = alpha + da * (1.0 - alpha);
    let weight = alpha / out;
    dst[0] = (b * weight + f32::from(dst[0]) * (1.0 - weight) + 0.5) as u8;
    dst[1] = (g * weight + f32::from(dst[1]) * (1.0 - weight) + 0.5) as u8;
    dst[2] = (r * weight + f32::from(dst[2]) * (1.0 - weight) + 0.5) as u8;
    dst[3] = (out * 255.0 + 0.5) as u8;
}

fn rgb_parts(rgb: u32) -> (f32, f32, f32) {
    (f32::from(rgb as u8), f32::from((rgb >> 8) as u8), f32::from((rgb >> 16) as u8))
}

/// Cobertura de un rectángulo redondeado en el punto (px, py).
fn rounded(rect: Rect, radius: f32, px: f32, py: f32) -> f32 {
    let (hw, hh) = (rect.2 / 2.0, rect.3 / 2.0);
    let r = radius.clamp(0.0, hw.min(hh));
    let (qx, qy) = ((px - (rect.0 + hw)).abs() - (hw - r), (py - (rect.1 + hh)).abs() - (hh - r));
    let d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r;
    (0.5 - d).clamp(0.0, 1.0)
}

/// Pone `src` (alfa directo) escalada al rectángulo `rect` sobre `canvas`, con esquinas redondeadas.
fn blit(canvas: &mut [u8], width: usize, height: usize, src: &PixelBuffer, rect: Rect, radius: f32) {
    let Some(lock) = src.lock_read() else { return };
    let Some(plane) = lock.plane(0) else { return };
    let (sw, sh) = (src.width(), src.height());
    if sw == 0 || sh == 0 || rect.2 <= 0.0 || rect.3 <= 0.0 {
        return;
    }
    let (x0, y0) = (rect.0.floor().max(0.0) as usize, rect.1.floor().max(0.0) as usize);
    let (x1, y1) = ((rect.0 + rect.2).ceil().min(width as f32) as usize, (rect.1 + rect.3).ceil().min(height as f32) as usize);
    for y in y0..y1 {
        let v = ((y as f32 + 0.5 - rect.1) / rect.3 * sh as f32 - 0.5).clamp(0.0, sh as f32 - 1.0);
        let (ra, wy) = (v.floor() as usize, v - v.floor());
        let rb = (ra + 1).min(sh - 1);
        for x in x0..x1 {
            let u = ((x as f32 + 0.5 - rect.0) / rect.2 * sw as f32 - 0.5).clamp(0.0, sw as f32 - 1.0);
            let (ca, wx) = (u.floor() as usize, u - u.floor());
            let cb = (ca + 1).min(sw - 1);
            let at = |r: usize, c: usize| &plane.data[r * plane.stride + c * 4..r * plane.stride + c * 4 + 4];
            let (p00, p01, p10, p11) = (at(ra, ca), at(ra, cb), at(rb, ca), at(rb, cb));
            // Se mezcla premultiplicado: un borde transparente no tiñe de negro la imagen.
            let mix = |k: usize| {
                let pm = |p: &[u8]| if k == 3 { f32::from(p[3]) } else { f32::from(p[k]) * f32::from(p[3]) / 255.0 };
                let top = pm(p00) * (1.0 - wx) + pm(p01) * wx;
                let bottom = pm(p10) * (1.0 - wx) + pm(p11) * wx;
                top * (1.0 - wy) + bottom * wy
            };
            let a = mix(3) / 255.0;
            if a <= 0.0 {
                continue;
            }
            let mask = if radius > 0.0 { rounded(rect, radius, x as f32 + 0.5, y as f32 + 0.5) } else { 1.0 };
            let un = |k: usize| mix(k) / a;
            over(&mut canvas[(y * width + x) * 4..][..4], un(0), un(1), un(2), a * mask);
        }
    }
}

/// Rasteriza `card` en un buffer BGRA de alfa directo.
pub fn rasterize(card: &Card) -> Option<PixelBuffer> {
    let (w, h) = (card.size.0.ceil(), card.size.1.ceil());
    if !(w.is_finite() && h.is_finite()) || w < 1.0 || h < 1.0 || w > 16384.0 || h > 16384.0 {
        return None;
    }
    let (wu, hu) = (w as usize, h as usize);
    let mut canvas = vec![0u8; wu * hu * 4];
    for fill in &card.fills {
        let (b, g, r) = rgb_parts(fill.rgb);
        let rect = fill.rect;
        let (x0, y0) = (rect.0.floor().max(0.0) as usize, rect.1.floor().max(0.0) as usize);
        let (x1, y1) = ((rect.0 + rect.2).ceil().min(w) as usize, (rect.1 + rect.3).ceil().min(h) as usize);
        for y in y0..y1 {
            for x in x0..x1 {
                let coverage = rounded(rect, fill.radius, x as f32 + 0.5, y as f32 + 0.5);
                over(&mut canvas[(y * wu + x) * 4..][..4], b, g, r, coverage * fill.alpha);
            }
        }
    }
    // Imágenes y textos, aparte: si hay sombra sale de su silueta.
    let mut overlay = vec![0u8; wu * hu * 4];
    for item in &card.images {
        blit(&mut overlay, wu, hu, &item.image, item.rect, item.radius);
    }
    for (block, x, y) in &card.texts {
        blit(&mut overlay, wu, hu, block, (x.round(), y.round(), block.width() as f32, block.height() as f32), 0.0);
    }
    if card.shadow > 0.0 {
        let mut mask: Vec<f32> = overlay.chunks_exact(4).map(|p| f32::from(p[3]) / 255.0).collect();
        let radius = ((card.shadow / 2.0) * 0.8).round().max(1.0) as usize;
        for _ in 0..3 {
            super::compose::box_blur(&mut mask, wu, hu, radius);
        }
        // Cae hacia abajo un cuarto del desenfoque.
        let dy = (card.shadow * 0.25).round() as usize;
        for y in 0..hu {
            for x in 0..wu {
                let source_y = y.saturating_sub(dy);
                over(&mut canvas[(y * wu + x) * 4..][..4], 0.0, 0.0, 0.0, mask[source_y * wu + x] * 0.9);
            }
        }
    }
    for (dst, src) in canvas.chunks_exact_mut(4).zip(overlay.chunks_exact(4)) {
        if src[3] > 0 {
            over(dst, f32::from(src[0]), f32::from(src[1]), f32::from(src[2]), f32::from(src[3]) / 255.0);
        }
    }
    PixelBuffer::from_bgra(wu, hu, wu * 4, canvas)
}

// ---------- Texto y cuenta atrás ----------

/// Texto suelto en negrita del sistema.
pub fn text_card(text: &str, size: f32, rgb: u32) -> Option<Card> {
    let style = TextStyle::new(size.clamp(4.0, 2000.0), 700, rgb);
    text::render(text, &style, None).map(Card::text)
}

fn countdown_style(style: &CountdownStyle) -> TextStyle {
    TextStyle {
        size: style.size.clamp(4.0, 2000.0),
        weight: match style.weight {
            CountdownWeight::Regular => 400,
            CountdownWeight::Semibold => 600,
            CountdownWeight::Bold => 700,
            CountdownWeight::Black => 900,
        },
        family: match style.font {
            CountdownFont::System => Family::Ui,
            CountdownFont::Mono => Family::Mono,
            CountdownFont::Rounded => Family::Rounded,
            CountdownFont::Serif => Family::Serif,
        },
        name: style.font_name.clone(),
        rgb: style.rgb,
    }
}

/// Texto de la cuenta atrás con su caja de fondo opcional (esquinas redondeadas).
pub fn countdown_card(text: &str, style: &CountdownStyle) -> Option<Card> {
    let block = text::render(text, &countdown_style(style), None)?;
    if !style.background {
        return Some(Card::text(block));
    }
    let pad = style.bg_padding.clamp(0.0, 1000.0).round();
    let (w, h) = (block.width() as f32 + pad * 2.0, block.height() as f32 + pad * 2.0);
    let radius = style.bg_radius.max(0.0).min(w.min(h) / 2.0);
    let background = Fill::whole((w, h), style.bg_rgb, style.bg_opacity.clamp(0.0, 1.0), radius);
    Some(Card { size: (w, h), fills: vec![background], texts: vec![(block, pad, pad)], ..Card::default() })
}

/// Tamaño de la caja de una cuenta atrás: el de su texto más ancho (duración completa o texto
/// final), en píxeles de lienzo.
pub fn countdown_size(countdown: &Countdown) -> Option<(f32, f32)> {
    countdown
        .layout_texts()
        .iter()
        .filter_map(|text| countdown_card(text, &countdown.style))
        .map(|card| card.pixel_size())
        .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(frame: &PixelBuffer, x: usize, y: usize) -> [u8; 4] {
        let lock = frame.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        plane.data[y * plane.stride + x * 4..][..4].try_into().unwrap()
    }

    fn solid(w: usize, h: usize, bgra: [u8; 4]) -> PixelBuffer {
        PixelBuffer::from_bgra(w, h, w * 4, bgra.repeat(w * h)).unwrap()
    }

    #[test]
    fn a_background_fill_is_translucent_and_rounded() {
        let card = Card { size: (40.0, 40.0), fills: vec![Fill::whole((40.0, 40.0), 0xFF0000, 0.5, 12.0)], ..Card::default() };
        let out = rasterize(&card).unwrap();
        assert_eq!(px(&out, 0, 0)[3], 0, "la esquina redondeada es transparente");
        let [b, g, r, a] = px(&out, 20, 20);
        assert_eq!((b, g, r), (0, 0, 255));
        assert!((126..=129).contains(&a), "{a}");
    }

    #[test]
    fn an_image_is_scaled_into_its_rect_and_can_be_clipped_to_a_circle() {
        let mut card = Card { size: (20.0, 20.0), ..Card::default() };
        card.images.push(CardImage { image: solid(2, 2, [0, 255, 0, 255]), rect: (0.0, 0.0, 20.0, 20.0), radius: 10.0 });
        let out = rasterize(&card).unwrap();
        assert_eq!(px(&out, 10, 10), [0, 255, 0, 255]);
        assert_eq!(px(&out, 0, 0)[3], 0);
    }

    #[test]
    fn contained_images_keep_their_aspect() {
        let item = CardImage::contained(solid(40, 10, [0; 4]), (0.0, 0.0, 20.0, 20.0));
        assert_eq!(item.rect, (0.0, 7.5, 20.0, 5.0));
    }

    #[test]
    fn a_shadow_appears_around_a_text_and_below_it() {
        let mut card = Card { size: (40.0, 40.0), shadow: 6.0, ..Card::default() };
        card.texts.push((solid(10, 10, [255, 255, 255, 255]), 15.0, 12.0));
        let out = rasterize(&card).unwrap();
        assert_eq!(px(&out, 20, 16), [255, 255, 255, 255], "el texto va encima");
        assert!(px(&out, 20, 24)[3] > 20, "sombra bajo el texto");
        assert_eq!(px(&out, 1, 1)[3], 0, "lejos no hay");
    }

    #[test]
    fn text_cards_are_as_big_as_their_text() {
        let small = text_card("Hola", 20.0, 0xFFFFFF).unwrap();
        let big = text_card("Hola", 80.0, 0xFFFFFF).unwrap();
        assert!(big.pixel_size().0 > small.pixel_size().0 * 3.0);
        assert!(text_card("", 20.0, 0xFFFFFF).is_none());
    }

    #[test]
    fn a_countdown_card_adds_padding_and_background() {
        let style = CountdownStyle { size: 40.0, bg_padding: 10.0, background: true, ..CountdownStyle::default() };
        let bare = countdown_card("12:34", &CountdownStyle { background: false, ..style.clone() }).unwrap();
        let boxed = countdown_card("12:34", &style).unwrap();
        assert_eq!(boxed.pixel_size().0, bare.pixel_size().0 + 20.0);
        let out = rasterize(&boxed).unwrap();
        assert!(px(&out, 12, 12)[3] > 100, "el fondo es translúcido y se ve");
    }

    #[test]
    fn a_named_system_font_overrides_the_preset_and_a_missing_one_falls_back() {
        let base = CountdownStyle { background: false, ..CountdownStyle::default() };
        let preset = countdown_card("Empezamos", &base).unwrap().pixel_size().0;
        let named = CountdownStyle { font_name: Some("Consolas".into()), ..base.clone() };
        assert!((countdown_card("Empezamos", &named).unwrap().pixel_size().0 - preset).abs() > 1.0);
        let missing = CountdownStyle { font_name: Some("No Existe 123".into()), ..base };
        assert_eq!(countdown_card("Empezamos", &missing).unwrap().pixel_size().0, preset);
    }

    #[test]
    fn countdown_digits_have_the_same_width() {
        let style = CountdownStyle { background: false, ..CountdownStyle::default() };
        let a = countdown_card("11:11", &style).unwrap().pixel_size().0;
        let b = countdown_card("00:00", &style).unwrap().pixel_size().0;
        assert!((a - b).abs() <= 1.0, "cifras tabulares: {a} y {b}");
    }
}
