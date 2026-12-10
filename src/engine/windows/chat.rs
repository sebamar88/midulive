//! «Chat individual»: el mensaje elegido en el panel del chat, como tarjeta que entra y sale
//! animada. Equivale a `chat_card`, `ChatPose` y `shown_chat` de `compositor.rs` en macOS.

use super::card::{Card, CardImage, Fill, Rect, rasterize};
use super::compose::{Content, FULL_REGION, Layer, Shape};
use crate::config::{ChatHighlight, ChatOverlayStyle, Source, TwitchAlert};
use crate::engine::sys::PixelBuffer;
use platform::text::{self, TextStyle};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Lo que tarda en entrar el mensaje del chat.
pub const CHAT_ENTRANCE: Duration = Duration::from_millis(700);
/// Lo que tarda en irse.
pub const CHAT_EXIT: Duration = Duration::from_millis(300);
/// Fondo de la tarjeta del chat (y color de la inicial del autor).
pub const CHAT_BACKGROUND: u32 = 0x101116;
/// Radio de la tarjeta del chat, en proporción al tamaño de letra.
pub const CHAT_RADIUS: f32 = 0.55;
/// Ocupa en el texto el sitio de un emoji con imagen.
pub const EMOTE: char = '\u{FFFC}';
/// Al principio del texto, deja un hueco para lo que vaya delante.
pub const LEAD: char = '\u{FFFB}';

/// Suavizado de las transiciones (entra y sale despacio).
pub fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Dónde está el mensaje del chat mientras entra o sale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChatPose {
    /// Cuánto le falta por subir: de 1 (abajo del todo) a 0 (en su sitio).
    pub drop: f32,
    pub opacity: f32,
}

impl ChatPose {
    pub const RESTED: Self = Self { drop: 0.0, opacity: 1.0 };

    /// Sube como un muelle sin rebote (arranca y frena poco a poco) y aparece del todo en el
    /// primer tercio, para que se vea subir.
    pub fn entering(elapsed: Duration) -> Self {
        const STIFFNESS: f32 = 8.0;
        let t = elapsed.as_secs_f32() / CHAT_ENTRANCE.as_secs_f32();
        if t >= 1.0 {
            return Self::RESTED;
        }
        let spring = |t: f32| (1.0 + STIFFNESS * t) * (-STIFFNESS * t).exp();
        Self { drop: (spring(t) - spring(1.0)) / (1.0 - spring(1.0)), opacity: ease(t * 3.0) }
    }

    /// Baja y se desvanece desde donde estuviera; `None` cuando ya se ha ido.
    pub fn leaving(self, elapsed: Duration) -> Option<Self> {
        let t = elapsed.as_secs_f32() / CHAT_EXIT.as_secs_f32();
        (t < 1.0).then(|| Self { drop: self.drop + (1.0 - self.drop) * t * t, opacity: self.opacity * (1.0 - ease(t)) })
    }
}

/// Lo que se puede mostrar con la animación del chat: se distingue por su clave.
pub trait Keyed: PartialEq {
    fn key(&self) -> u64;
}

impl Keyed for ChatHighlight {
    fn key(&self) -> u64 {
        self.key
    }
}

impl Keyed for TwitchAlert {
    fn key(&self) -> u64 {
        self.key
    }
}

/// El mensaje que se muestra y el que se está yendo.
pub struct ChatState<T = ChatHighlight> {
    chat: Option<Arc<T>>,
    /// Cuándo empieza a entrar ese mensaje (al acabar de irse el anterior).
    since: Option<Instant>,
    /// Mensaje que se está yendo, desde cuándo y dónde estaba.
    leaving: Option<(Arc<T>, Instant, ChatPose)>,
}

impl<T> Default for ChatState<T> {
    fn default() -> Self {
        Self { chat: None, since: None, leaving: None }
    }
}

impl<T: Keyed> ChatState<T> {
    /// Cambia el mensaje (o lo quita). Si sólo cambia lo demás del mismo mensaje (llega su
    /// avatar), no vuelve a animarse.
    pub fn set(&mut self, chat: Option<Arc<T>>, now: Instant) {
        let same_message = matches!((&self.chat, &chat), (Some(old), Some(new)) if old.key() == new.key());
        if self.chat != chat && !same_message {
            let pose = self.entrance(now);
            if let Some(old) = self.chat.take().filter(|_| pose.opacity > 0.0) {
                self.leaving = Some((old, now, pose));
            }
            let free = self.leaving.as_ref().map_or(now, |(_, since, _)| now.max(*since + CHAT_EXIT));
            self.since = chat.is_some().then_some(free);
        }
        self.chat = chat;
    }

    fn entrance(&self, now: Instant) -> ChatPose {
        self.since.map_or(ChatPose::RESTED, |since| ChatPose::entering(now.saturating_duration_since(since)))
    }

    /// El mensaje que toca pintar y dónde: el que se está yendo o, en cuanto deja el sitio, el actual.
    pub fn shown(&self, now: Instant) -> Option<(Arc<T>, ChatPose)> {
        if let Some((chat, since, from)) = &self.leaving
            && let Some(pose) = from.leaving(now.saturating_duration_since(*since))
        {
            return Some((chat.clone(), pose));
        }
        self.chat.as_ref().map(|chat| (chat.clone(), self.entrance(now)))
    }

    /// Sigue entrando o saliendo: hay que componer cada fotograma.
    pub fn animating(&self, now: Instant) -> bool {
        match &self.chat {
            Some(_) => self.since.is_some_and(|since| now < since + CHAT_ENTRANCE),
            None => self.leaving.as_ref().is_some_and(|(_, since, _)| now < *since + CHAT_EXIT),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.chat.is_none() && self.leaving.is_none()
    }
}

// ---------- Texto ----------

/// Inicial del autor para su círculo: la primera letra o cifra del nombre (sin la @ de YouTube),
/// en mayúscula.
pub fn chat_initial(name: &str) -> Option<String> {
    let name = name.trim();
    let first = name.chars().find(|c| c.is_alphanumeric()).or_else(|| name.chars().next())?;
    Some(first.to_uppercase().collect())
}

/// Decodifica una imagen (avatar o emoji) a BGRA de alfa directo.
pub fn decode_image(bytes: &[u8]) -> Option<PixelBuffer> {
    let rgba = image::load_from_memory(bytes).ok()?.into_rgba8();
    let (width, height) = (rgba.width() as usize, rgba.height() as usize);
    let mut data = rgba.into_raw();
    for px in data.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    PixelBuffer::from_bgra(width, height, width * 4, data)
}

/// El texto del mensaje con `EMOTE` en lugar de cada emoji con imagen, y esas imágenes en orden.
/// Las que no se pueden leer se quedan como texto; las que aún no han llegado (sin bytes), como un hueco.
pub fn rich_text(message: &str, emotes: &[(std::ops::Range<usize>, Arc<[u8]>)]) -> (String, Vec<Option<PixelBuffer>>) {
    let (mut out, mut images, mut at) = (String::new(), Vec::new(), 0);
    let plain = |part: &str| part.replace([EMOTE, LEAD], "");
    for (range, bytes) in emotes {
        let (Some(before), true) = (message.get(at..range.start), message.is_char_boundary(range.end)) else { continue };
        let image = decode_image(bytes);
        if image.is_none() && !bytes.is_empty() {
            continue;
        }
        out.push_str(&plain(before));
        out.push(EMOTE);
        images.push(image);
        at = range.end;
    }
    out.push_str(&plain(message.get(at..).unwrap_or_default()));
    (out, images)
}

/// Reparte `text` en líneas que no superan `max` según `measure`. Las palabras más largas que una
/// línea se parten por caracteres. Busca cada corte por bisección: medir texto es lo que más
/// cuesta, y un enlace o un mensaje de spam de cientos de caracteres no puede costar una medida
/// por carácter.
pub fn wrap_lines(text: &str, max: f32, mut measure: impl FnMut(&str) -> f32) -> Vec<String> {
    // El mayor `n` de `1..=len` con el que cabe `text(n)`; 0 si no cabe ninguno.
    let mut longest = |len: usize, text: &dyn Fn(usize) -> String| {
        let (mut lo, mut hi, mut mid) = (0, len, len);
        while lo < hi {
            if measure(&text(mid)) <= max { lo = mid } else { hi = mid - 1 }
            mid = (lo + hi).div_ceil(2);
        }
        lo
    };
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut words: std::collections::VecDeque<String> = paragraph.split_whitespace().map(String::from).collect();
        while !words.is_empty() {
            let line = |n: usize| words.range(..n).map(String::as_str).collect::<Vec<_>>().join(" ");
            let fit = longest(words.len(), &line);
            if fit > 0 {
                lines.push(line(fit));
                words.drain(..fit);
                continue;
            }
            // No cabe ni una palabra: lo que quepa de ella, y el resto sigue en la siguiente línea.
            let chars: Vec<char> = words.pop_front().unwrap_or_default().chars().collect();
            let fit = longest(chars.len(), &|n| chars[..n].iter().collect()).max(1);
            lines.push(chars.iter().take(fit).collect());
            if fit < chars.len() {
                words.push_front(chars[fit..].iter().collect());
            }
        }
    }
    lines
}

pub fn emote_size(size: f32) -> f32 {
    (size * 1.35).round()
}

/// Un trozo de línea: un texto (con su medida) o un emoji (`None`), con su x.
pub struct Piece {
    pub x: f32,
    pub text: Option<(String, (f32, f32))>,
}

/// Línea del mensaje: textos y emojis, cada uno con su x.
pub struct ChatLine {
    pub parts: Vec<Piece>,
    pub width: f32,
    pub height: f32,
    /// Lado de sus emojis.
    pub emote: f32,
}

/// Reparte el texto de un mensaje (ver `rich_text`) en líneas de como mucho `max` píxeles, con sus
/// textos y emojis colocados. Si empieza por `LEAD`, deja ahí un hueco de ancho `lead`.
pub fn chat_lines(text: &str, size: f32, max: f32, lead: f32, style: &TextStyle) -> Vec<ChatLine> {
    let (emote, space) = (emote_size(size), (size * 0.28).round());
    let place = |line: &str| {
        let (line, mut x) = line.strip_prefix(LEAD).map_or((line, 0.0), |rest| (rest, lead));
        let mut parts = Vec::new();
        for (i, part) in line.split(EMOTE).enumerate() {
            if i > 0 {
                parts.push(Piece { x, text: None });
                x += emote;
            }
            let word = part.trim();
            if part.starts_with(' ') {
                x += space;
            }
            if let Some((width, height)) = text::measure(word, style, None) {
                let (width, height) = (width.ceil(), height.ceil());
                parts.push(Piece { x, text: Some((word.to_owned(), (width, height))) });
                x += width;
                if part.ends_with(' ') {
                    x += space;
                }
            }
        }
        (parts, x)
    };
    wrap_lines(text, max, |line| place(line).1)
        .iter()
        .map(|line| {
            let (parts, width) = place(line);
            let height = parts.iter().map(|p| p.text.as_ref().map_or(emote, |(_, (_, h))| *h)).fold(0.0, f32::max);
            ChatLine { width: width.ceil(), height, parts, emote }
        })
        .filter(|line| line.width > 0.0)
        .collect()
}

impl Card {
    /// Pone las líneas de un mensaje, con sus emojis en orden, desde `top` hacia abajo.
    pub fn add_lines(&mut self, lines: Vec<ChatLine>, emotes: Vec<Option<PixelBuffer>>, style: &TextStyle, left: f32, mut top: f32) {
        let mut emotes = emotes.into_iter();
        for line in lines {
            for part in line.parts {
                let height = part.text.as_ref().map_or(line.emote, |(_, (_, h))| *h);
                let y = top + ((line.height - height) / 2.0).round();
                match part.text {
                    Some((word, _)) => {
                        if let Some(block) = text::render(&word, style, None) {
                            self.texts.push((block, left + part.x, y));
                        }
                    }
                    None => self.images.extend(
                        emotes
                            .next()
                            .flatten()
                            .map(|image| CardImage::contained(image, (left + part.x, y, line.emote, line.emote))),
                    ),
                }
            }
            top += line.height;
        }
    }
}

/// Tarjeta del mensaje destacado: cabecera con la foto del autor (o un círculo de su color con su
/// inicial) y su nombre, y debajo el texto partido en líneas de como mucho `max_width` píxeles,
/// todo sobre una caja redondeada oscura.
pub fn chat_card(chat: &ChatHighlight, style: &ChatOverlayStyle, max_width: f32) -> Option<Card> {
    let size = style.size.clamp(8.0, 400.0);
    let (pad_x, pad_y) = ((size * 0.7).round(), (size * 0.6).round());
    let avatar = (size * 1.2).round();
    // Entre el círculo y el nombre, y entre la cabecera y el mensaje.
    let (beside, below) = ((size * 0.35).round(), (size * 0.35).round());
    let name_style = TextStyle::new(size * 0.8, 700, chat.color);
    let inner = (max_width - pad_x * 2.0).max(size * 4.0);
    let (background, text_color) = chat.background.map_or((CHAT_BACKGROUND, 0xFFFFFF), |rgb| (rgb, chat.color));
    let text_style = TextStyle::new(size, 500, text_color);
    let name = text::render(chat.name.trim(), &name_style, None);
    let (message, emotes) = rich_text(&chat.text, &chat.emotes);
    let lines = chat_lines(&message, size, inner, 0.0, &text_style);
    if name.is_none() && lines.is_empty() {
        return None;
    }
    let dims = |block: &PixelBuffer| (block.width() as f32, block.height() as f32);
    let (header_w, header_h) = name.as_ref().map_or((0.0, 0.0), |name| {
        let (w, h) = dims(name);
        (avatar + beside + w, avatar.max(h))
    });
    let lines_w = lines.iter().map(|line| line.width).fold(0.0, f32::max);
    let lines_h: f32 = lines.iter().map(|line| line.height).sum();
    let spacing = if name.is_some() && !lines.is_empty() { below } else { 0.0 };
    let (w, h) = ((header_w.max(lines_w) + pad_x * 2.0).ceil(), (header_h + spacing + lines_h + pad_y * 2.0).ceil());
    // El color de un Super Chat, sin transparencia para que sea el suyo.
    let alpha = if chat.background.is_some() { 1.0 } else { 0.92 };
    let mut card = Card {
        size: (w, h),
        fills: vec![Fill::whole((w, h), background, alpha, size * CHAT_RADIUS)],
        ..Card::default()
    };
    if let Some(name) = name {
        let circle_top = pad_y + ((header_h - avatar) / 2.0).round();
        let circle: Rect = (pad_x, circle_top, avatar, avatar);
        card.fills.push(Fill { rect: circle, rgb: chat.color, alpha: 1.0, radius: avatar / 2.0 });
        if let Some(image) = chat.avatar.as_deref().and_then(decode_image) {
            card.images.push(CardImage { image, rect: circle, radius: avatar / 2.0 });
        } else if let Some(letter) = chat_initial(&chat.name)
            .and_then(|c| text::render(&c, &TextStyle::new(size * 0.62, 700, background), None))
        {
            let (lw, lh) = dims(&letter);
            card.texts.push((letter, pad_x + ((avatar - lw) / 2.0).round(), circle_top + ((avatar - lh) / 2.0).round()));
        }
        let nh = dims(&name).1;
        card.texts.push((name, pad_x + avatar + beside, pad_y + ((header_h - nh) / 2.0).round()));
    }
    card.add_lines(lines, emotes, &text_style, pad_x, pad_y + header_h + spacing);
    Some(card)
}

/// Identifica lo que dibuja la tarjeta: si no cambia, no hace falta volver a dibujarla.
pub fn fingerprint(chat: &ChatHighlight, wrap: f32, size: f32) -> String {
    let emotes: Vec<_> = chat.emotes.iter().map(|(r, b)| (r.clone(), b.len())).collect();
    format!(
        "{}\0{}\0{}\0{}\0{:?}\0{}\0{:?}\0{wrap}\0{size}",
        chat.key,
        chat.name,
        chat.color,
        chat.text,
        chat.background,
        chat.avatar.as_ref().map_or(0, |a| a.len()),
        emotes,
    )
}

/// Capas de la tarjeta del chat en `source`: una sombra suave y la tarjeta. También dónde queda
/// la tarjeta ya reposada (x, y, ancho, alto), para el editor.
pub fn layers(
    source: &Source,
    style: &ChatOverlayStyle,
    frame: PixelBuffer,
    pose: ChatPose,
    canvas: (f32, f32),
) -> (Vec<Layer>, Rect) {
    let (iw, ih) = (frame.width() as f32, frame.height() as f32);
    // Si no cabe en su rectángulo, se reduce.
    let fit = (source.w / iw).min(source.h / ih).min(1.0);
    // Sólo se desplaza: cambiar el tamaño del texto en cada fotograma lo hace temblar.
    let opacity = source.opacity * pose.opacity;
    // En horizontal va pegado al borde inferior izquierdo del rectángulo (crece hacia arriba); en
    // vertical, centrado en él.
    let (w, h) = (iw * fit, ih * fit);
    let (x, y) = if canvas.1 > canvas.0 {
        (source.x + (source.w - w) / 2.0, source.y + (source.h - h) / 2.0)
    } else {
        (source.x, source.y + source.h - h)
    };
    let rested = (x, y, w, h);
    let y = y + pose.drop * (h * 0.4).clamp(16.0, 64.0);
    // Sombra suave con la forma de la tarjeta, para que se lea sobre lo que tape.
    let font = style.size.clamp(8.0, 400.0) * fit;
    let radius = font * CHAT_RADIUS;
    let blur = (font * 0.6).clamp(6.0, 48.0);
    let shadow = Layer {
        content: Content::Color(0),
        x: x - blur * 1.5,
        y: y - blur * 1.5 + blur * 0.45,
        w: w + blur * 3.0,
        h: h + blur * 3.0,
        opacity,
        region: FULL_REGION,
        shape: Some(Shape { w, h, radius, border: 0.0, border_rgb: 0 }),
        shadow: Some((blur, 0.45)),
    };
    let card = Layer { content: Content::Frame(frame), x, y, w, h, opacity, region: FULL_REGION, shape: None, shadow: None };
    (vec![shadow, card], rested)
}

/// Dibuja la tarjeta del mensaje de `chat` para una fuente de ancho `source_w`.
pub fn render_card(chat: &ChatHighlight, style: &ChatOverlayStyle, source_w: f32) -> Option<PixelBuffer> {
    chat_card(chat, style, source_w.max(120.0)).and_then(|card| rasterize(&card))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(text: &str) -> ChatHighlight {
        ChatHighlight { key: 1, name: "midu".into(), color: 0xFFD600, text: text.into(), ..Default::default() }
    }

    #[test]
    fn a_message_enters_over_700_ms_and_a_new_one_waits_for_the_old_to_leave() {
        let t0 = Instant::now();
        let mut state = ChatState::default();
        state.set(Some(Arc::new(message("Hola"))), t0);
        assert!(state.animating(t0));
        let (_, entering) = state.shown(t0).unwrap();
        assert!(entering.opacity < 0.5 && entering.drop > 0.9, "empieza abajo y casi transparente: {entering:?}");
        let settled = t0 + CHAT_ENTRANCE;
        assert!(!state.animating(settled));
        assert_eq!(state.shown(settled).unwrap().1, ChatPose::RESTED);
        // El mismo mensaje con más datos (llega el avatar) no se vuelve a animar.
        let with_avatar = ChatHighlight { avatar: Some([0u8; 4].into()), ..message("Hola") };
        state.set(Some(Arc::new(with_avatar)), settled);
        assert!(!state.animating(settled));
        // Otro mensaje: el anterior sale primero.
        state.set(Some(Arc::new(ChatHighlight { key: 2, ..message("Otro") })), settled);
        assert!(state.animating(settled));
        let (shown, leaving) = state.shown(settled + CHAT_EXIT / 2).unwrap();
        assert_eq!(shown.key, 1);
        assert!(leaving.opacity > 0.0 && leaving.opacity < 1.0);
        let (shown, _) = state.shown(settled + CHAT_EXIT).unwrap();
        assert_eq!(shown.key, 2, "al irse el primero, empieza el segundo");
        assert!(!state.animating(settled + CHAT_EXIT + CHAT_ENTRANCE));
    }

    #[test]
    fn removing_the_message_leaves_with_the_animation_reversed_and_then_nothing_is_shown() {
        let t0 = Instant::now();
        let mut state = ChatState::default();
        state.set(Some(Arc::new(message("Hola"))), t0);
        let settled = t0 + CHAT_ENTRANCE;
        state.set(None, settled);
        assert!(state.animating(settled));
        let (_, half) = state.shown(settled + CHAT_EXIT / 2).unwrap();
        assert!(half.opacity > 0.3 && half.opacity < 0.8 && half.drop > 0.0, "{half:?}");
        let done = settled + CHAT_EXIT;
        assert!(!state.animating(done) && state.shown(done).is_none());
    }

    #[test]
    fn chat_moves_in_small_steps_at_30_fps() {
        let frame = Duration::from_secs(1) / 30;
        let poses: Vec<_> = (0..=22).map(|i| ChatPose::entering(frame * i)).collect();
        assert_eq!(poses[0], ChatPose { drop: 1.0, opacity: 0.0 });
        assert_eq!(poses[22], ChatPose::RESTED);
        for pair in poses.windows(2) {
            assert!((pair[0].drop - pair[1].drop).abs() < 0.2, "salto: {pair:?}");
        }
    }

    #[test]
    fn initials_skip_symbols_and_uppercase() {
        assert_eq!(chat_initial("@midu").as_deref(), Some("M"));
        assert_eq!(chat_initial("  ñandú").as_deref(), Some("Ñ"));
        assert_eq!(chat_initial("   "), None);
    }

    #[test]
    fn wrapping_splits_long_words_and_keeps_paragraphs() {
        let lines = wrap_lines("aaaa bbbb\ncc", 4.0, |s| s.chars().count() as f32);
        assert_eq!(lines, vec!["aaaa", "bbbb", "cc"]);
        let long = wrap_lines("abcdefghij", 4.0, |s| s.chars().count() as f32);
        assert_eq!(long, vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn emotes_replace_their_range_with_a_marker_and_unreadable_ones_stay_as_text() {
        let png = {
            let mut bytes = Vec::new();
            image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
                .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
                .unwrap();
            bytes
        };
        let emotes: Vec<(std::ops::Range<usize>, Arc<[u8]>)> = vec![(3..7, png.into()), (8..9, Arc::from(&[1u8, 2, 3][..])), (10..11, Arc::from(&[][..]))];
        let (text, images) = rich_text("hi Kapp x y", &emotes);
        assert_eq!(text, format!("hi {EMOTE} x {EMOTE}"), "{text:?}");
        assert_eq!(images.len(), 2);
        assert!(images[0].is_some() && images[1].is_none(), "el que aún no llegó es un hueco");
    }

    #[test]
    fn the_card_grows_with_the_text_and_wraps_at_the_maximum_width() {
        let style = ChatOverlayStyle::default();
        let short = chat_card(&message("Hola"), &style, 900.0).unwrap().pixel_size();
        let long = chat_card(&message(&"palabra ".repeat(40)), &style, 900.0).unwrap().pixel_size();
        assert!(long.1 > short.1 * 2.0 && long.0 <= 900.0 + 1.0, "{short:?} {long:?}");
    }

    #[test]
    fn a_card_without_name_or_text_is_nothing_and_a_super_chat_uses_its_own_background() {
        let style = ChatOverlayStyle::default();
        assert!(chat_card(&ChatHighlight::default(), &style, 600.0).is_none());
        let super_chat = ChatHighlight { background: Some(0x00FF00), color: 0x000000, ..message("gracias") };
        let frame = render_card(&super_chat, &style, 600.0).unwrap();
        let lock = frame.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        let at = (frame.height() / 2) * plane.stride + 6 * 4;
        assert_eq!(&plane.data[at..at + 4], &[0, 255, 0, 255], "fondo verde y sin transparencia");
    }

    #[test]
    fn the_layers_sit_bottom_left_on_wide_canvases_and_centered_on_tall_ones() {
        let style = ChatOverlayStyle::default();
        let frame = render_card(&message("Hola"), &style, 600.0).unwrap();
        let (w, h) = (frame.width() as f32, frame.height() as f32);
        let mut source = Source::new("Chat", crate::config::SourceKind::Chat(style.clone()), (1920, 1080));
        (source.x, source.y, source.w, source.h) = (50.0, 600.0, 900.0, 400.0);
        let (layers, rested) = layers(&source, &style, frame.clone(), ChatPose::RESTED, (1920.0, 1080.0));
        assert_eq!(layers.len(), 2);
        assert_eq!(rested, (50.0, 1000.0 - h, w, h));
        assert!(layers[0].shadow.is_some() && layers[1].shadow.is_none());
        let (_, centered) = super::layers(&source, &style, frame, ChatPose::RESTED, (1080.0, 1920.0));
        assert!(((centered.0 + w / 2.0) - (source.x + source.w / 2.0)).abs() < 0.5);
        assert!(((centered.1 + h / 2.0) - (source.y + source.h / 2.0)).abs() < 0.5);
    }

    #[test]
    fn entering_cards_start_lower_and_translucent() {
        let style = ChatOverlayStyle::default();
        let frame = render_card(&message("Hola"), &style, 600.0).unwrap();
        let mut source = Source::new("Chat", crate::config::SourceKind::Chat(style.clone()), (1920, 1080));
        (source.x, source.y, source.w, source.h) = (0.0, 600.0, 900.0, 400.0);
        let (rested, _) = layers(&source, &style, frame.clone(), ChatPose::RESTED, (1920.0, 1080.0));
        let (entering, _) = layers(&source, &style, frame, ChatPose::entering(Duration::ZERO), (1920.0, 1080.0));
        assert!(entering[1].y > rested[1].y && entering[1].opacity < 0.1 && rested[1].opacity == 1.0);
    }
}
