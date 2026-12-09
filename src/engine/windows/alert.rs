//! Fuente «Alertas de Twitch»: suscripciones y regalos. Equivale a `compositor/twitch_alerts.rs`
//! de macOS. Sus capas no entran en la salida común: se ponen encima del fotograma que se enseña
//! en la vista previa.

use super::card::{Card, CardImage, Fill, rasterize};
use super::chat::{CHAT_BACKGROUND, CHAT_RADIUS, chat_initial, chat_lines, decode_image, rich_text};
use super::compose::{Content, FULL_REGION, Layer, Shape};
use super::chat::ChatPose;
use crate::config::{CountdownFont, Source, TwitchAlert, TwitchAlertEvent, TwitchAlertStyle};
use crate::engine::sys::PixelBuffer;
use platform::text::{self, Family, TextStyle};

fn family(font: CountdownFont) -> Family {
    match font {
        CountdownFont::System => Family::Ui,
        CountdownFont::Mono => Family::Mono,
        CountdownFont::Rounded => Family::Rounded,
        CountdownFont::Serif => Family::Serif,
    }
}

/// Tarjeta de la alerta: la foto del autor (o un círculo de su color con su inicial), su nombre y
/// qué ha hecho, y debajo su mensaje partido en líneas de como mucho `max_width` píxeles.
pub fn alert_card(alert: &TwitchAlert, style: &TwitchAlertStyle, max_width: f32) -> Option<Card> {
    let size = style.size.clamp(8.0, 400.0);
    let (pad_x, pad_y) = ((size * 0.7).round(), (size * 0.6).round());
    let avatar = (size * 1.9).round();
    let (beside, below) = ((size * 0.45).round(), (size * 0.4).round());
    let base = TextStyle { size, weight: 700, family: family(style.font), name: None, rgb: style.rgb };
    let title_style = TextStyle { size: size * 0.62, weight: 600, ..base.clone() };
    let text_size = size * 0.72;
    let text_style = TextStyle { size: text_size, weight: 500, ..base.clone() };
    let name = text::render(alert.name.trim(), &base, None)?;
    let icon = match alert.event {
        TwitchAlertEvent::Subscription | TwitchAlertEvent::Resubscription => "⭐",
        TwitchAlertEvent::Gift => "🎁",
    };
    let title = text::render(&format!("{icon} {}", alert.title.trim()), &title_style, None);
    let dims = |block: &PixelBuffer| (block.width() as f32, block.height() as f32);
    let (name_w, name_h) = dims(&name);
    let (title_w, title_h) = title.as_ref().map_or((0.0, 0.0), dims);
    let header_h = avatar.max(name_h + title_h);
    let header_w = avatar + beside + name_w.max(title_w);
    let (body, emotes) = if style.message { rich_text(&alert.text, &alert.emotes) } else { Default::default() };
    let inner = (max_width - pad_x * 2.0).max(size * 4.0);
    let lines = if body.trim().is_empty() { Vec::new() } else { chat_lines(&body, text_size, inner, 0.0, &text_style) };
    let lines_w = lines.iter().map(|line| line.width).fold(0.0, f32::max);
    let lines_h: f32 = lines.iter().map(|line| line.height).sum();
    let spacing = if lines.is_empty() { 0.0 } else { below };
    let (w, h) = ((header_w.max(lines_w) + pad_x * 2.0).ceil(), (header_h + spacing + lines_h + pad_y * 2.0).ceil());
    let alpha = style.bg_opacity.clamp(0.0, 1.0);
    let mut fills = vec![Fill::whole((w, h), style.bg_rgb, alpha, size * CHAT_RADIUS)];
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    let circle_top = pad_y + ((header_h - avatar) / 2.0).round();
    let circle = (pad_x, circle_top, avatar, avatar);
    fills.push(Fill { rect: circle, rgb: alert.color, alpha: 1.0, radius: avatar / 2.0 });
    if let Some(image) = alert.avatar.as_deref().and_then(decode_image) {
        images.push(CardImage { image, rect: circle, radius: avatar / 2.0 });
    } else if let Some(letter) = chat_initial(&alert.name)
        .and_then(|c| text::render(&c, &TextStyle { size: size * 0.95, rgb: CHAT_BACKGROUND, ..base.clone() }, None))
    {
        let (lw, lh) = dims(&letter);
        texts.push((letter, pad_x + ((avatar - lw) / 2.0).round(), circle_top + ((avatar - lh) / 2.0).round()));
    }
    // Nombre y título, juntos y centrados junto al círculo.
    let left = pad_x + avatar + beside;
    let top = pad_y + ((header_h - name_h - title_h) / 2.0).round();
    texts.push((name, left, top));
    if let Some(title) = title {
        texts.push((title, left, top + name_h));
    }
    let mut card = Card { size: (w, h), fills, images, texts, shadow: 0.0 };
    card.add_lines(lines, emotes, &text_style, pad_x, pad_y + header_h + spacing);
    Some(card)
}

/// Lo que identifica una tarjeta ya dibujada (para no repetirla en cada fotograma).
pub fn fingerprint(alert: &TwitchAlert, style: &TwitchAlertStyle, wrap: f32) -> String {
    format!(
        "{}\0{}\0{}\0{}\0{}\0{:?}\0{}\0{}\0{wrap}\0{style:?}",
        alert.key,
        alert.name,
        alert.title,
        alert.text,
        alert.color,
        alert.event,
        alert.avatar.as_ref().map_or(0, |a| a.len()),
        alert.emotes.len(),
    )
}

pub fn render_card(alert: &TwitchAlert, style: &TwitchAlertStyle, source_w: f32) -> Option<PixelBuffer> {
    alert_card(alert, style, source_w.max(160.0)).and_then(|card| rasterize(&card))
}

/// Sombra y tarjeta de una alerta en `source`: centrada en su rectángulo y, si no cabe, reducida.
pub fn layers(source: &Source, style: &TwitchAlertStyle, frame: PixelBuffer, pose: ChatPose) -> Vec<Layer> {
    let (iw, ih) = (frame.width() as f32, frame.height() as f32);
    if iw < 1.0 || ih < 1.0 {
        return Vec::new();
    }
    let fit = (source.w / iw).min(source.h / ih).min(1.0);
    let (w, h) = (iw * fit, ih * fit);
    let x = source.x + (source.w - w) / 2.0;
    let y = source.y + (source.h - h) / 2.0 + pose.drop * (h * 0.4).clamp(16.0, 64.0);
    let opacity = source.opacity * pose.opacity;
    let size = style.size.clamp(8.0, 400.0) * fit;
    let blur = (size * 0.6).clamp(6.0, 48.0);
    let shadow = Layer {
        content: Content::Color(0),
        x: x - blur * 1.5,
        y: y - blur * 1.5 + blur * 0.45,
        w: w + blur * 3.0,
        h: h + blur * 3.0,
        opacity: opacity * style.bg_opacity.clamp(0.0, 1.0),
        region: FULL_REGION,
        shape: Some(Shape { w, h, radius: size * CHAT_RADIUS, border: 0.0, border_rgb: 0 }),
        shadow: Some((blur, 0.45)),
    };
    let card = Layer { content: Content::Frame(frame), x, y, w, h, opacity, region: FULL_REGION, shape: None, shadow: None };
    vec![shadow, card]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SourceKind;
    use std::time::Duration;

    fn alert(key: u64) -> TwitchAlert {
        TwitchAlert {
            key,
            name: "midudev".into(),
            color: 0xFF4500,
            title: "Suscripción de nivel 1 · 5 meses".into(),
            text: "¡Gracias por los directos!".into(),
            ..Default::default()
        }
    }

    #[test]
    fn card_grows_with_the_message() {
        let style = TwitchAlertStyle::default();
        let (w, h) = alert_card(&alert(1), &style, 800.0).unwrap().pixel_size();
        assert!(w > 200.0 && w <= 800.0, "{w}");
        let quiet = TwitchAlertStyle { message: false, ..style.clone() };
        let (_, short) = alert_card(&alert(1), &quiet, 800.0).unwrap().pixel_size();
        assert!(short < h, "sin mensaje es más baja: {short} vs {h}");
        let long = TwitchAlert { text: "Un mensaje muy largo que no cabe en una sola línea de la tarjeta de la alerta".repeat(2), ..alert(1) };
        let (lw, lh) = alert_card(&long, &style, 800.0).unwrap().pixel_size();
        assert!(lw <= 800.0 && lh > h, "se parte en líneas: {lw}×{lh}");
    }

    #[test]
    fn layers_are_centered_in_the_source_and_drop_while_entering() {
        let style = TwitchAlertStyle::default();
        let source = Source::new("Alertas", SourceKind::TwitchAlerts(style.clone()), (1920, 1080));
        let frame = render_card(&alert(1), &style, source.w).unwrap();
        let rested = layers(&source, &style, frame.clone(), ChatPose::RESTED);
        assert_eq!(rested.len(), 2, "sombra y tarjeta");
        let card = &rested[1];
        assert!(card.x >= source.x && card.x + card.w <= source.x + source.w + 0.01);
        assert!((card.y + card.h / 2.0 - (source.y + source.h / 2.0)).abs() < 1.0);
        let entering = layers(&source, &style, frame, ChatPose::entering(Duration::ZERO));
        assert!(entering[1].y > card.y && entering[1].opacity < card.opacity, "entra cayendo y apareciendo");
    }

    #[test]
    fn the_fingerprint_changes_with_the_avatar_but_not_between_frames() {
        let style = TwitchAlertStyle::default();
        let plain = alert(1);
        let with_avatar = TwitchAlert { avatar: Some(vec![1, 2, 3].into()), ..alert(1) };
        assert_eq!(fingerprint(&plain, &style, 800.0), fingerprint(&alert(1), &style, 800.0));
        assert_ne!(fingerprint(&plain, &style, 800.0), fingerprint(&with_avatar, &style, 800.0));
    }
}
