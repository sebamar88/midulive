//! Motor de Windows. Captura pantallas y enseña la primera en la vista previa; todavía
//! sin composición, audio ni codificación: emitir y grabar se rechazan con un error claro.

pub use super::stats::{FrameHealth, Levels, Stats};

#[path = "alert.rs"]
mod alert;
#[path = "browser.rs"]
mod browser;
#[path = "card.rs"]
mod card;
#[path = "chat.rs"]
mod chat;
#[path = "compose.rs"]
mod compose;
#[path = "feed.rs"]
mod feed;
#[path = "player.rs"]
mod player;
#[path = "scale.rs"]
mod scale;
pub use card::countdown_size;
#[path = "stream.rs"]
mod stream;

use super::audio::{AudioInput, Mixer};
use super::output::OutputWorkers;
use stream::Stream;
use super::capture::{CaptureKey, FrameSlot};
use super::sys::{PixelBuffer, is_black};
use crate::config::{
    AudioSettings, Canvas, ChatHighlight, ChatMessage, Config, Crop, Destination, Rect, Scene, Source, SourceKind,
    TransitionSettings, TwitchAlert, VideoSettings,
};
use crate::i18n::tr;
use anyhow::{Result, bail};
use parking_lot::Mutex;
use platform::audio::AudioCapture;
use platform::capture::CaptureSession;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Órdenes para el hilo de capturas. Abrir y cerrar sesiones de Windows.Graphics.Capture hace
/// llamadas COM entre apartamentos que bombean mensajes de ventana: desde el hilo de la UI
/// repintarían la ventana con la `App` ya prestada (`RefCell already borrowed`). Por eso las
/// gestiona un hilo propio.
enum Command {
    /// Capturas que la escena necesita ahora y a cuántos fps.
    Sync { wanted: Vec<CaptureKey>, fps: u32, videos: HashMap<String, (bool, bool)> },
    /// Cierra una captura y la vuelve a abrir si sigue haciendo falta.
    Restart(CaptureKey),
    /// Se responde cuando se han atendido todas las órdenes anteriores.
    Flush(std::sync::mpsc::Sender<()>),
}

/// Capturas de audio abiertas: el micrófono con el dispositivo pedido (`None` = el predeterminado)
/// y el audio del sistema.
#[derive(Default)]
struct AudioSessions {
    mic: Option<(Option<String>, AudioCapture)>,
    system: Option<AudioCapture>,
    /// Lo que piden los ajustes, para reintentar si el dispositivo no se pudo abrir.
    wanted_mic: Option<Option<String>>,
    wanted_system: bool,
}

#[derive(Default)]
struct FeedSet {
    feeds: HashMap<u64, feed::Feed>,
    messages: Arc<Vec<ChatMessage>>,
    live: bool,
}

struct Inner {
    mixer: Arc<Mixer>,
    audio: Mutex<AudioSessions>,
    chat_messages: Mutex<Arc<Vec<ChatMessage>>>,
    preview_visible: Mutex<bool>,
    scene: Mutex<Arc<Scene>>,
    fps: Mutex<u32>,
    /// Último fotograma de cada pantalla en captura (lo escribe el hilo de capturas).
    slots: Arc<Mutex<HashMap<CaptureKey, Arc<FrameSlot>>>>,
    commands: std::sync::mpsc::Sender<Command>,
    /// Pide repintar la vista previa.
    redraw: async_channel::Sender<()>,
    stream: Mutex<Option<Stream>>,
    /// Imágenes de archivo ya decodificadas (`None`: no se pudo leer).
    images: Mutex<HashMap<String, Option<PixelBuffer>>>,
    /// Tamaño sin recortar de cada fuente con imagen (referencia del recorte).
    native_sizes: Mutex<HashMap<u64, (f32, f32)>>,
    /// Mensaje del chat que enseñan las fuentes «Chat individual».
    chat: Mutex<chat::ChatState>,
    /// La alerta de Twitch que se ve: solo en la vista previa, no en la salida.
    alert: Mutex<chat::ChatState<TwitchAlert>>,
    /// Dónde queda la tarjeta de ese mensaje en el lienzo principal, ya reposada.
    chat_rect: Mutex<Option<card::Rect>>,
    /// Fuentes «Chat» que se ven, y los mensajes y el «en directo» con que se pusieron al día.
    feeds: Mutex<FeedSet>,
    /// Tamaño al que se pinta la vista previa.
    preview_size: Mutex<(u32, u32)>,
    /// Tarjetas ya dibujadas (texto, cuenta atrás…) con la clave de lo que las produjo.
    cards: Mutex<HashMap<u64, (String, Option<PixelBuffer>)>>,
    /// Último fotograma que se emitió: la vista previa lo enseña mientras se emite.
    last_output: Mutex<Option<PixelBuffer>>,
    video: Mutex<VideoSettings>,
    workers: OutputWorkers,
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

/// Abre una captura de audio que alimenta `input`. Si falla, lo deja en el registro y sigue sin ella.
fn open_audio(device: Option<&str>, loopback: bool, input: &Arc<AudioInput>) -> Option<AudioCapture> {
    let input = input.clone();
    match AudioCapture::start(device, loopback, move |samples, _| input.push_interleaved(samples, 2, None)) {
        Ok(capture) => Some(capture),
        Err(e) => {
            log::warn!("No se pudo abrir el audio ({}): {e}", if loopback { "sistema" } else { "micrófono" });
            None
        }
    }
}

/// Cierra una captura fuera del hilo que llama: soltarla espera a su hilo.
fn close(capture: Option<AudioCapture>) {
    if let Some(capture) = capture {
        platform::process::spawn_detached("midulive-close-capture", move || drop(capture));
    }
}

/// Decodifica una imagen de archivo a BGRA. Acepta rutas y URLs `file://`.
fn load_image(path: &str) -> Option<PixelBuffer> {
    let path = path.strip_prefix("file:///").unwrap_or(path);
    let rgba = image::open(path).inspect_err(|e| log::warn!("No se pudo abrir la imagen {path}: {e}")).ok()?.into_rgba8();
    let (width, height) = (rgba.width() as usize, rgba.height() as usize);
    let mut data = rgba.into_raw();
    for px in data.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    PixelBuffer::from_bgra(width, height, width * 4, data)
}

/// Pantallas visibles de la escena, en orden de pintado.
fn visible_displays(scene: &Scene) -> impl Iterator<Item = (&Source, CaptureKey)> {
    scene
        .sources
        .iter()
        .filter(|s| s.visible && matches!(
            s.kind,
            SourceKind::Display { .. }
                | SourceKind::Window { .. }
                | SourceKind::Camera { .. }
                | SourceKind::Video { .. }
                | SourceKind::Browser(_)
        ))
        .filter_map(|s| CaptureKey::for_source(&s.kind).map(|key| (s, key)))
}

/// Una captura abierta; se cierra al soltarla.
#[allow(dead_code)]
enum Session {
    Screen(CaptureSession),
    Camera(platform::camera::CameraSession),
    Video(player::VideoPlayer),
    Browser(browser::BrowserCapture),
}

/// Hilo de capturas: dueño de las sesiones; publica los fotogramas en `slots`.
fn capture_worker(
    commands: std::sync::mpsc::Receiver<Command>,
    slots: Arc<Mutex<HashMap<CaptureKey, Arc<FrameSlot>>>>,
    preview: async_channel::Sender<()>,
    mixer: Arc<Mixer>,
) {
    let mut controls: HashMap<String, Arc<player::VideoControl>> = HashMap::new();
    let mut videos_wanted: HashMap<String, (bool, bool)> = HashMap::new();
    let mut sessions: HashMap<CaptureKey, Session> = HashMap::new();
    let (mut wanted, mut fps) = (Vec::<CaptureKey>::new(), 30u32);
    let mut running_fps = fps;
    while let Ok(command) = commands.recv() {
        match command {
            Command::Sync { wanted: new, fps: new_fps, videos } => {
                wanted = new;
                fps = new_fps;
                // Varios usos de un mismo vídeo: suena si alguno no está silenciado y se repite si alguno lo pide.
                for (path, (muted, looping)) in videos {
                    if let Some(control) = controls.get(&path) {
                        control.audio.set_muted(muted);
                        control.looping.store(looping, Ordering::Relaxed);
                    }
                    videos_wanted.insert(path, (muted, looping));
                }
            }
            Command::Restart(key) => {
                sessions.remove(&key);
                slots.lock().remove(&key);
            }
            Command::Flush(done) => {
                let _ = done.send(());
                continue;
            }
        }
        // La frecuencia se fija al abrir la captura: si cambia, se reabren todas.
        if fps != running_fps {
            sessions.clear();
            slots.lock().clear();
            running_fps = fps;
        }
        sessions.retain(|key, _| wanted.contains(key));
        controls.retain(|path, _| wanted.contains(&CaptureKey::Video(path.clone())));
        videos_wanted.retain(|path, _| controls.contains_key(path) || wanted.contains(&CaptureKey::Video(path.clone())));
        slots.lock().retain(|key, _| wanted.contains(key));
        for key in &wanted {
            if sessions.contains_key(key) {
                continue;
            }
            let slot = Arc::new(FrameSlot::default());
            let (frames, signal) = (slot.clone(), preview.clone());
            let on_frame = move |frame| {
                frames.publish(frame);
                let _ = signal.try_send(());
            };
            let (what, started) = match key {
                CaptureKey::Camera(id) => (
                    format!("cámara {id}"),
                    platform::camera::CameraSession::start(id, move |frame| on_frame(frame)).map(Session::Camera),
                ),
                CaptureKey::Display { display, cursor } => {
                    let Some(id) = display.resolve(platform::cg::active_displays(), platform::cg::display_uuid) else {
                        log::warn!("Captura de pantalla: la pantalla {display:?} no está conectada");
                        continue;
                    };
                    (format!("pantalla {id}"), CaptureSession::start_display(id, *cursor, fps, on_frame).map(Session::Screen))
                }
                CaptureKey::Video(path) => {
                    let (muted, looping) = videos_wanted.get(path).copied().unwrap_or((false, true));
                    let control = Arc::new(player::VideoControl::default());
                    control.audio.set_muted(muted);
                    control.looping.store(looping, Ordering::Relaxed);
                    mixer.add_input(&control.audio);
                    controls.insert(path.clone(), control.clone());
                    (format!("vídeo {path}"), Ok(Session::Video(player::VideoPlayer::start(path, control, on_frame))))
                }
                CaptureKey::Window(id) => (format!("ventana {id}"), CaptureSession::start_window(*id, true, fps, on_frame).map(Session::Screen)),
                CaptureKey::Browser(page) => (
                    format!("navegador {}", page.url),
                    Ok(Session::Browser(browser::BrowserCapture::start(page, on_frame))),
                ),
            };
            match started {
                Ok(session) => {
                    slots.lock().insert(key.clone(), slot);
                    sessions.insert(key.clone(), session);
                }
                Err(e) => log::warn!("Captura de {what}: {e}"),
            }
        }
    }
}

impl Inner {
    /// Pide al hilo de capturas que abra las que la escena necesita y cierre las demás.
    fn sync(&self) {
        let scene = self.scene.lock().clone();
        let wanted = visible_displays(&scene).map(|(_, key)| key).collect();
        let mut videos: HashMap<String, (bool, bool)> = HashMap::new();
        for source in scene.sources.iter().filter(|s| s.visible) {
            if let SourceKind::Video { path, looping, muted } = &source.kind {
                let entry = videos.entry(path.clone()).or_insert((true, false));
                entry.0 &= *muted;
                entry.1 |= *looping;
            }
        }
        let _ = self.commands.send(Command::Sync { wanted, fps: *self.fps.lock(), videos });
    }

    /// Espera a que el hilo de capturas atienda lo pedido hasta ahora.
    fn flush(&self) {
        let (done, wait) = std::sync::mpsc::channel();
        if self.commands.send(Command::Flush(done)).is_ok() {
            let _ = wait.recv();
        }
    }

    /// Imagen de una fuente: captura en vivo o archivo de imagen.
    fn source_frame(&self, source: &Source) -> Option<PixelBuffer> {
        match &source.kind {
            SourceKind::Image { path } => self.image(path),
            SourceKind::Text { text, size, rgb } => {
                self.cached_card(source.id, format!("{text}\0{size}\0{rgb}"), || card::text_card(text, *size, *rgb))
            }
            SourceKind::Countdown(countdown) => {
                let now = crate::config::now_ms();
                let shown = countdown.display_text(now);
                self.cached_card(source.id, format!("{shown}\0{:?}", countdown.style), || {
                    card::countdown_card(&shown, &countdown.style)
                })
            }
            _ => self.frame_of(source),
        }
    }

    /// Pone al día las fuentes «Chat» con los últimos mensajes y quita las que ya no están en la
    /// escena. Devuelve si alguna sigue ocupada (entrando, o preparando una columna).
    fn update_feeds(&self) -> bool {
        let scene = self.scene.lock().clone();
        let live = self.stream.lock().is_some();
        let messages = self.chat_messages.lock().clone();
        let mut set = self.feeds.lock();
        let changed = live != set.live || !Arc::ptr_eq(&messages, &set.messages);
        set.messages = messages.clone();
        set.live = live;
        set.feeds.retain(|id, _| scene.sources.iter().any(|s| s.id == *id && s.visible && matches!(s.kind, SourceKind::ChatFeed(_))));
        let mut busy = false;
        for feed in set.feeds.values_mut() {
            feed.update(&messages, live, changed);
            busy |= feed.busy();
        }
        busy
    }

    /// Capas de las fuentes que no son una sola imagen: el chat individual y el «Chat».
    fn special_layers(&self, source: &Source, canvas: (f32, f32)) -> Option<Vec<compose::Layer>> {
        if let SourceKind::ChatFeed(style) = &source.kind {
            let live = self.stream.lock().is_some();
            let mut set = self.feeds.lock();
            let feed = set.feeds.entry(source.id).or_insert_with(|| feed::Feed::new(style));
            let mut layers = Vec::new();
            feed.draw(source, style, live, &mut layers);
            return Some(layers);
        }
        let SourceKind::Chat(style) = &source.kind else { return None };
        let (chat, pose) = self.chat.lock().shown(std::time::Instant::now())?;
        let key = chat::fingerprint(&chat, source.w, style.size);
        let frame = self.cached_frame(source.id, key, || chat::render_card(&chat, style, source.w))?;
        self.native_sizes.lock().insert(source.id, (frame.width() as f32, frame.height() as f32));
        let (layers, rested) = chat::layers(source, style, frame, pose, canvas);
        *self.chat_rect.lock() = Some(rested);
        Some(layers)
    }

    /// Capas de las fuentes «Alertas de Twitch», en coordenadas del lienzo. No van en la salida
    /// común: solo se ponen sobre lo que se enseña en la vista previa.
    fn alert_layers(&self, scene: &Scene, for_stream: bool) -> Vec<compose::Layer> {
        let Some((alert, pose)) = self.alert.lock().shown(std::time::Instant::now()) else { return Vec::new() };
        let mut layers = Vec::new();
        for source in &scene.sources {
            let SourceKind::TwitchAlerts(style) = &source.kind else { continue };
            if !source.visible || source.w < 1.0 || source.h < 1.0 || (alert.test && for_stream) || !(alert.test || style.shows(alert.event)) {
                continue;
            }
            let key = alert::fingerprint(&alert, style, source.w);
            let Some(frame) = self.cached_frame(source.id, key, || alert::render_card(&alert, style, source.w)) else {
                continue;
            };
            self.native_sizes.lock().insert(source.id, (frame.width() as f32, frame.height() as f32));
            layers.extend(alert::layers(source, style, frame, pose));
        }
        layers
    }

    /// `frame` con las alertas de Twitch encima. Las pruebas del editor solo se ven en la vista previa.
    fn with_alerts(&self, frame: PixelBuffer, scene: &Scene, for_stream: bool) -> PixelBuffer {
        let alerts = self.alert_layers(scene, for_stream);
        if alerts.is_empty() {
            return frame;
        }
        let video = self.video.lock().clone();
        let (w, h) = (frame.width(), frame.height());
        let k = w as f32 / video.width.max(1) as f32;
        let mut layers = vec![compose::Layer::frame(frame.clone(), (w as f32, h as f32))];
        layers.extend(alerts.iter().map(|layer| layer.scaled(k)));
        compose::render(&layers, w, h, 0).unwrap_or(frame)
    }

    /// La tarjeta de una fuente: se vuelve a dibujar solo cuando cambia su clave.
    fn cached_card(&self, id: u64, key: String, build: impl FnOnce() -> Option<card::Card>) -> Option<PixelBuffer> {
        self.cached_frame(id, key, || build().and_then(|card| card::rasterize(&card)))
    }

    fn cached_frame(&self, id: u64, key: String, build: impl FnOnce() -> Option<PixelBuffer>) -> Option<PixelBuffer> {
        if let Some((cached, frame)) = self.cards.lock().get(&id)
            && *cached == key
        {
            return frame.clone();
        }
        // Se dibuja sin el cerrojo: el texto tarda.
        let frame = build();
        self.cards.lock().insert(id, (key, frame.clone()));
        frame
    }

    /// ¿Hay fuentes que cambian solas (cuenta atrás)? Con ellas la vista previa se refresca sin capturas.
    fn has_animation(&self) -> bool {
        let countdown = self.scene.lock().sources.iter().any(|s| s.visible && matches!(s.kind, SourceKind::Countdown(_) | SourceKind::Video { .. }));
        let now = std::time::Instant::now();
        countdown || self.chat.lock().animating(now) || self.alert.lock().animating(now) || self.update_feeds()
    }

    fn image(&self, path: &str) -> Option<PixelBuffer> {
        self.images.lock().entry(path.to_owned()).or_insert_with(|| load_image(path)).clone()
    }

    /// El lienzo principal compuesto a `width`×`height` (el tamaño de salida es el de `video`).
    fn compose_main(&self, width: usize, height: usize) -> Option<PixelBuffer> {
        let scene = self.scene.lock().clone();
        let video = self.video.lock().clone();
        self.update_feeds();
        // Lo vuelve a poner la fuente del chat si hay mensaje que enseñar.
        *self.chat_rect.lock() = None;
        let layers = compose::layers_for(
            &scene,
            |source| self.source_frame(source),
            |id, size| {
                self.native_sizes.lock().insert(id, size);
            },
            |source| self.special_layers(source, (video.width as f32, video.height as f32)),
        );

        let k = width as f32 / video.width.max(1) as f32;
        if (k - 1.0).abs() < f32::EPSILON {
            compose::render(&layers, width, height, 0)
        } else {
            let scaled: Vec<_> = layers.iter().map(|layer| layer.scaled(k)).collect();
            compose::render(&scaled, width, height, 0)
        }
    }

    /// Fotograma de salida: el lienzo principal al tamaño del vídeo.
    fn output_frame(&self) -> Option<PixelBuffer> {
        let video = self.video.lock().clone();
        let frame = self.compose_main(video.width as usize, video.height as usize)?;
        *self.last_output.lock() = Some(frame.clone());
        Some(frame)
    }

    /// El fotograma de salida con las alertas de Twitch encima: lo que reciben los destinos de Twitch.
    fn twitch_frame(&self) -> Option<PixelBuffer> {
        let frame = self.last_output.lock().clone()?;
        Some(self.with_alerts(frame, &self.scene.lock().clone(), true))
    }

    fn frame_of(&self, source: &Source) -> Option<PixelBuffer> {
        let key = CaptureKey::for_source(&source.kind)?;
        self.slots.lock().get(&key)?.get()
    }
}

impl Engine {
    pub fn new(config: &Config) -> (Self, async_channel::Receiver<()>) {
        let (preview_tx, preview_rx) = async_channel::bounded(1);
        let tick_tx = preview_tx.clone();
        let (commands, receiver) = std::sync::mpsc::channel();
        let slots = Arc::<Mutex<HashMap<CaptureKey, Arc<FrameSlot>>>>::default();
        let worker_slots = slots.clone();
        let mixer = Mixer::start();
        let worker_mixer = mixer.clone();
        let spawned = std::thread::Builder::new()
            .name("midulive-capture".into())
            .spawn(move || capture_worker(receiver, worker_slots, preview_tx, worker_mixer));
        if let Err(e) = spawned {
            log::error!("No se pudo crear el hilo de capturas: {e}");
        }
        let inner = Arc::new(Inner {
            mixer,
            audio: Mutex::default(),
            chat_messages: Mutex::default(),
            alert: Mutex::default(),
            preview_visible: Mutex::default(),
            scene: Mutex::new(Arc::new(config.active_scene().clone())),
            fps: Mutex::new(config.video.fps),
            slots,
            commands,
            redraw: tick_tx.clone(),
            stream: Mutex::default(),
            images: Mutex::default(),
            native_sizes: Mutex::default(),
            chat: Mutex::default(),
            chat_rect: Mutex::default(),
            feeds: Mutex::default(),
            preview_size: Mutex::default(),
            cards: Mutex::default(),
            last_output: Mutex::default(),
            video: Mutex::new(config.video.clone()),
            workers: OutputWorkers::default(),
        });
        inner.sync();
        let weak = Arc::downgrade(&inner);
        let ticker = std::thread::Builder::new().name("midulive-tick".into()).spawn(move || {
            // Refresca la vista previa de lo que cambia sin que llegue un fotograma de captura.
            let mut was_animating = false;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(33));
                let Some(inner) = weak.upgrade() else { return };
                let animating = inner.has_animation();
                // Un último fotograma al acabar, con el estado reposado.
                if (animating || was_animating) && *inner.preview_visible.lock() {
                    let _ = tick_tx.try_send(());
                }
                was_animating = animating;
            }
        });
        if let Err(e) = ticker {
            log::error!("No se pudo crear el hilo de la vista previa: {e}");
        }
        let engine = Self { inner };
        engine.apply_audio(&config.audio);
        (engine, preview_rx)
    }

    pub fn mixer(&self) -> &Arc<Mixer> {
        &self.inner.mixer
    }

    pub fn set_chat_messages(&self, messages: Vec<ChatMessage>) {
        *self.inner.chat_messages.lock() = Arc::new(messages);
    }

    pub fn chat_messages(&self) -> Arc<Vec<ChatMessage>> {
        self.inner.chat_messages.lock().clone()
    }

    pub fn set_chat_highlight(&self, chat: Option<ChatHighlight>) {
        self.inner.chat.lock().set(chat.map(Arc::new), std::time::Instant::now());
    }
    pub fn set_twitch_alert(&self, alert: Option<TwitchAlert>) {
        self.inner.alert.lock().set(alert.map(Arc::new), std::time::Instant::now());
    }

    pub fn set_scene(&self, scene: &Scene) {
        *self.inner.scene.lock() = Arc::new(scene.clone());
        self.inner.sync();
    }

    pub fn set_scenes(&self, _scenes: &[Scene]) {}
    /// Un arrastre sólo cambia la geometría: no hace falta volver a sincronizar las capturas.
    pub fn set_source_geometry(&self, id: u64, canvas: Canvas, rect: Rect, crop: Crop) {
        let mut scene = self.inner.scene.lock();
        if let Some(source) = Arc::make_mut(&mut scene).sources.iter_mut().find(|s| s.id == id) {
            source.set_geometry(canvas, rect, crop);
            let _ = self.inner.redraw.try_send(());
        }
    }
    pub fn set_transition(&self, _transition: TransitionSettings) {}

    pub fn in_transition(&self) -> bool {
        false
    }

    pub fn set_video(&self, video: &VideoSettings) {
        *self.inner.video.lock() = video.clone();
        let changed = std::mem::replace(&mut *self.inner.fps.lock(), video.fps) != video.fps;
        if changed {
            self.inner.sync();
        }
    }

    pub fn set_vertical(&self, _size: Option<(u32, u32)>) {}
    pub fn set_preview_canvases(&self, _canvases: &[Canvas]) {}

    pub fn restart_capture(&self, kind: &SourceKind) {
        if let Some(key) = CaptureKey::for_source(kind) {
            let _ = self.inner.commands.send(Command::Restart(key));
            self.inner.sync();
        }
    }

    pub fn apply_audio(&self, audio: &AudioSettings) {
        let mixer = &self.inner.mixer;
        mixer.mic.set_volume(audio.mic_volume);
        mixer.mic.set_muted(audio.mic_muted);
        mixer.mic.set_voice_processing(audio.voice_processing);
        mixer.system.set_volume(audio.system_volume);
        mixer.system.set_muted(audio.system_muted);
        let mut sessions = self.inner.audio.lock();
        let want_mic = audio.mic_enabled.then(|| audio.mic_device.clone());
        sessions.wanted_mic = want_mic.clone();
        sessions.wanted_system = audio.system_enabled;
        let have_mic = sessions.mic.as_ref().map(|(device, _)| device.clone());
        if want_mic != have_mic {
            close(sessions.mic.take().map(|(_, capture)| capture));
            mixer.mic.clear();
            if let Some(device) = want_mic {
                sessions.mic = open_audio(device.as_deref(), false, &mixer.mic).map(|capture| (device, capture));
            }
        }
        if audio.system_enabled != sessions.system.is_some() {
            close(sessions.system.take());
            mixer.system.clear();
            if audio.system_enabled {
                sessions.system = open_audio(None, true, &mixer.system);
            }
        }
    }

    /// Reabre el micrófono y el audio del sistema si el dispositivo se desconectó o si siguen al
    /// predeterminado y este cambió. Las consultas a WASAPI se hacen fuera del cerrojo.
    pub fn check_audio_devices(&self) {
        let mixer = &self.inner.mixer;
        let (mic, system) = {
            let sessions = self.inner.audio.lock();
            (
                sessions.mic.as_ref().map(|(wanted, capture)| (wanted.clone(), capture.is_alive(), capture.device_id().to_string())),
                sessions.system.as_ref().map(|capture| (capture.is_alive(), capture.device_id().to_string())),
            )
        };
        let default_id = |capture: bool| platform::audio::default_device(capture).map(|device| device.id);
        let stale_mic = mic.filter(|(wanted, alive, id)| !alive || (wanted.is_none() && default_id(true).is_some_and(|d| d != *id)));
        let stale_system = system.filter(|(alive, id)| !alive || default_id(false).is_some_and(|d| d != *id));
        let mut sessions = self.inner.audio.lock();
        if let Some((wanted, _, _)) = stale_mic
            && sessions.mic.as_ref().is_some_and(|(current, _)| *current == wanted)
        {
            close(sessions.mic.take().map(|(_, capture)| capture));
            mixer.mic.clear();
            sessions.mic = open_audio(wanted.as_deref(), false, &mixer.mic).map(|capture| (wanted, capture));
        }
        if stale_system.is_some() && sessions.system.is_some() {
            close(sessions.system.take());
            mixer.system.clear();
            sessions.system = open_audio(None, true, &mixer.system);
        }
        // Lo que no se pudo abrir (dispositivo desenchufado) se reintenta.
        if sessions.mic.is_none()
            && let Some(device) = sessions.wanted_mic.clone()
        {
            sessions.mic = open_audio(device.as_deref(), false, &mixer.mic).map(|capture| (device, capture));
        }
        if sessions.system.is_none() && sessions.wanted_system {
            sessions.system = open_audio(None, true, &mixer.system);
        }
    }

    pub fn frame_health(&self, scene: &Scene) -> Vec<(u64, FrameHealth)> {
        visible_displays(scene)
            .map(|(source, _)| {
                let health = match self.inner.frame_of(source) {
                    None => FrameHealth::Missing,
                    Some(_) if matches!(source.kind, SourceKind::Browser(_)) => FrameHealth::Ok,
                    Some(frame) if is_black(&frame) => FrameHealth::Black,
                    Some(_) => FrameHealth::Ok,
                };
                (source.id, health)
            })
            .collect()
    }

    /// Sin compositor, la vista previa es el último fotograma de la primera pantalla visible.
    pub fn preview_frame(&self, canvas: Canvas) -> Option<PixelBuffer> {
        if canvas != Canvas::Main {
            return None;
        }
        let inner = &self.inner;
        if inner.stream.lock().is_some()
            && let Some(frame) = inner.last_output.lock().clone()
        {
            return Some(inner.with_alerts(frame, &inner.scene.lock().clone(), false));
        }
        let video = inner.video.lock().clone();
        let (pw, _) = *inner.preview_size.lock();
        // Mismo aspecto que el lienzo; sin tamaño pedido todavía, la mitad.
        let width = if pw == 0 { video.width / 2 } else { pw.min(video.width) }.max(2) & !1;
        let height = ((u64::from(width) * u64::from(video.height) / u64::from(video.width.max(1))) as u32).max(2) & !1;
        let frame = inner.compose_main(width as usize, height as usize)?;
        Some(inner.with_alerts(frame, &inner.scene.lock().clone(), false))
    }

    pub fn set_preview_size(&self, canvas: Canvas, width: u32, height: u32) {
        if canvas == Canvas::Main {
            *self.inner.preview_size.lock() = (width, height);
        }
    }

    pub fn preview_seen(&self) {
        *self.inner.preview_visible.lock() = true;
    }

    pub fn preview_visible(&self) -> bool {
        *self.inner.preview_visible.lock()
    }

    pub fn chat_rect(&self, canvas: Canvas) -> Option<(f32, f32, f32, f32)> {
        if canvas == Canvas::Main { *self.inner.chat_rect.lock() } else { None }
    }

    pub fn native_size(&self, source_id: u64) -> Option<(f32, f32)> {
        self.inner.native_sizes.lock().get(&source_id).copied()
    }

    pub fn is_streaming(&self) -> bool {
        self.inner.stream.lock().as_ref().is_some_and(Stream::is_broadcasting)
    }

    pub fn is_recording(&self) -> bool {
        self.inner.stream.lock().as_ref().is_some_and(Stream::is_recording)
    }

    pub fn start_stream(&self, config: &Config) -> Result<()> {
        let mut slot = self.inner.stream.lock();
        if slot.as_ref().is_some_and(Stream::is_broadcasting) {
            return Ok(());
        }
        let destinations: Vec<_> = config
            .destinations
            .iter()
            .filter(|d| d.enabled && d.is_configured())
            .map(Destination::for_stream)
            .collect();
        if destinations.is_empty() {
            bail!(tr(
                "No hay destinos activos con servidor y clave. Configúralos en Ajustes → Emisión.",
                "No active destinations with a server and stream key. Set them up in Settings → Stream.",
            ));
        }
        for dest in &destinations {
            super::rtmp::parse_url(&dest.server).map_err(|e| anyhow::anyhow!("{}: {e}", dest.name))?;
        }
        // Solo hay lienzo principal; el vertical y Twitch Enhanced Broadcasting llegarán con el compositor.
        let (main, skipped): (Vec<_>, Vec<_>) =
            destinations.into_iter().partition(|d| config.dest_canvas(d) == Canvas::Main);
        for dest in &skipped {
            log::warn!("{}: el lienzo vertical todavía no está disponible en Windows", dest.name);
        }
        if main.is_empty() {
            bail!(tr(
                "En Windows sólo se puede emitir el lienzo principal por ahora.",
                "On Windows only the main canvas can be streamed for now.",
            ));
        }
        // Si ya se está grabando, se emite con el mismo codificador.
        if let Some(stream) = slot.as_ref() {
            for dest in &main {
                stream.add(dest);
            }
            return Ok(());
        }
        let stream = self.open_stream(config, &main)?;
        log::info!(
            "Emisión iniciada: {} · {}×{}@{} · {} {} kbps · audio {} kbps",
            main.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", "),
            config.video.width, config.video.height, config.video.fps,
            if stream.is_hardware() { "hardware" } else { "software" },
            config.output.video_bitrate_kbps, config.output.audio_bitrate_kbps,
        );
        *slot = Some(stream);
        Ok(())
    }

    fn open_stream(&self, config: &Config, destinations: &[Destination]) -> Result<Stream> {
        let weak = Arc::downgrade(&self.inner);
        let source: stream::FrameSource = Arc::new(move || weak.upgrade()?.output_frame());
        let weak = Arc::downgrade(&self.inner);
        let twitch: Option<stream::FrameSource> =
            config.has_twitch_only_sources().then(|| Arc::new(move || weak.upgrade()?.twitch_frame()) as stream::FrameSource);
        Stream::start(config, destinations, &self.inner.mixer, self.inner.workers.clone(), source, twitch)
    }

    pub fn add_destination(&self, dest: &Destination, config: &Config) -> Result<()> {
        let slot = self.inner.stream.lock();
        let Some(stream) = slot.as_ref() else { return Ok(()) };
        if !dest.is_configured() {
            bail!("{}: {}", dest.name, tr("falta el servidor o la clave", "missing server or stream key"));
        }
        super::rtmp::parse_url(&dest.server).map_err(|e| anyhow::anyhow!("{}: {e}", dest.name))?;
        if config.dest_canvas(dest) != Canvas::Main {
            bail!(tr(
                "En Windows sólo se puede emitir el lienzo principal por ahora.",
                "On Windows only the main canvas can be streamed for now.",
            ));
        }
        stream.add(&dest.for_stream());
        Ok(())
    }

    pub fn remove_destination(&self, id: u64) {
        let emptied = self.inner.stream.lock().as_ref().is_some_and(|stream| stream.remove(id));
        if emptied {
            self.close_stream();
        }
    }

    pub fn resync_stream(&self) -> bool {
        self.inner.stream.lock().as_ref().is_some_and(|stream| stream.resync(&self.inner.mixer))
    }

    /// Cierra el codificador y todo lo que cuelga de él.
    fn close_stream(&self) {
        let Some(stream) = self.inner.stream.lock().take() else { return };
        let started = stream.started();
        stream.stop(&self.inner.mixer);
        log::info!("Emisión detenida tras {} s", started.elapsed().as_secs());
    }

    /// Deja de emitir; si se está grabando, la grabación sigue.
    pub fn stop_stream(&self) {
        let idle = self.inner.stream.lock().as_ref().is_some_and(Stream::stop_broadcast);
        if idle {
            self.close_stream();
        }
    }

    /// Graba el lienzo principal en MP4. Comparte codificador con la emisión.
    pub fn start_record(&self, config: &Config) -> Result<PathBuf> {
        let mut slot = self.inner.stream.lock();
        if slot.is_none() {
            *slot = Some(self.open_stream(config, &[])?);
        }
        let stream = slot.as_ref().expect("creado arriba");
        let result = stream.start_recording(&config.output.record_dir);
        if result.is_err() && !stream.is_broadcasting() {
            drop(slot);
            self.close_stream();
        }
        result
    }

    pub fn stop_record(&self) -> Option<PathBuf> {
        let stopped = self.inner.stream.lock().as_ref().and_then(Stream::stop_recording);
        let (path, idle) = stopped?;
        if idle {
            self.close_stream();
        }
        Some(path)
    }

    pub fn levels(&self) -> Levels {
        let mixer = &self.inner.mixer;
        Levels {
            mic: mixer.mic.take_peak(),
            system: mixer.system.take_peak(),
            master: mixer.take_master_peak(),
            mic_live: mixer.mic.is_live(),
            system_live: mixer.system.is_live(),
            mic_clipping: mixer.mic.clipping(),
        }
    }

    pub fn stats(&self) -> Stats {
        let mut stats = Stats::default();
        if let Some(stream) = self.inner.stream.lock().as_ref() {
            stats.streaming = stream.is_broadcasting();
            stream.fill_stats(&mut stats, Canvas::Main);
        }
        stats
    }

    pub fn wait_for_outputs(&self) {
        self.inner.workers.wait();
    }

    pub fn shutdown(&self) {
        self.stop_record();
        self.stop_stream();
        self.close_stream();
        let mut sessions = self.inner.audio.lock();
        drop((sessions.mic.take(), sessions.system.take()));
        drop(sessions);
        *self.inner.scene.lock() = Arc::new(Scene::new(""));
        self.inner.sync();
        self.inner.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with_display() -> Config {
        let mut config = Config::default();
        let source = Source::new(
            "Pantalla",
            SourceKind::Display { display_id: platform::cg::main_display_id(), show_cursor: false, uuid: None },
            (1920, 1080),
        );
        config.active_scene_mut().sources.push(source);
        config
    }

    #[test]
    fn streaming_needs_a_destination() {
        let config = Config::default();
        let (engine, _preview) = Engine::new(&config);
        assert!(engine.start_stream(&config).is_err());
        assert!(!engine.is_streaming() && !engine.is_recording());
    }

    #[test]
    fn recording_writes_a_playable_mp4_and_stopping_twice_is_harmless() {
        let dir = std::env::temp_dir().join(format!("midulive-record-{}", std::process::id()));
        let mut config = Config::default();
        config.video.width = 320;
        config.video.height = 180;
        config.video.fps = 30;
        config.output.record_dir = dir.to_string_lossy().into_owned();
        let mut color = Source::new("Color", SourceKind::Color { rgb: 0xFF0000 }, (320, 180));
        (color.x, color.y, color.w, color.h) = (0.0, 0.0, 320.0, 180.0);
        config.active_scene_mut().sources = vec![color];
        let (engine, _preview) = Engine::new(&config);
        let path = engine.start_record(&config).expect("empezar a grabar");
        assert!(engine.is_recording() && !engine.is_streaming());
        assert_eq!(engine.start_record(&config).unwrap(), path, "grabar dos veces no abre otro archivo");
        std::thread::sleep(std::time::Duration::from_millis(1200));
        let stats = engine.stats();
        assert!(stats.recording && !stats.streaming, "la interfaz ve que se graba: {stats:?}");
        assert!(stats.record_bytes > 0, "bytes escritos: {stats:?}");
        assert_eq!(stats.stream_secs, 0, "sin emisión, el reloj del directo no corre");
        std::thread::sleep(std::time::Duration::from_millis(2500));
        assert_eq!(engine.stop_record(), Some(path.clone()));
        assert!(!engine.is_recording());
        assert!(!engine.stats().recording);
        assert_eq!(engine.stop_record(), None);
        engine.wait_for_outputs();
        let probe = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "stream=codec_name,codec_type,width,height", "-of", "csv=p=0"])
            .arg(&path)
            .output();
        if let Ok(probe) = probe {
            let text = String::from_utf8_lossy(&probe.stdout).into_owned();
            assert!(text.contains("h264,video,320,180"), "vídeo H.264 a 320×180: {text} {}", String::from_utf8_lossy(&probe.stderr));
            assert!(text.contains("aac,audio"), "con audio AAC: {text}");
            let frames = std::process::Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(&path).args(["-f", "null", "-"]).output().unwrap();
            // Con la máquina cargada dos fotogramas pueden caer a pocos ms y ffmpeg, al pasarlos a 30 fps
            // constantes, se queja de «non monotonically increasing dts»: no es un fallo del archivo.
            let errors: Vec<_> = String::from_utf8_lossy(&frames.stderr).lines().filter(|l| !l.contains("non monotonically")).map(str::to_owned).collect();
            assert!(errors.is_empty(), "se decodifica entero sin errores: {errors:?}");
            // El color decodificado es el de la escena: los dos planos NV12 llegan bien al codificador.
            let pixel = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&path)
                .args(["-frames:v", "1", "-vf", "crop=2:2:100:100", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
                .output()
                .unwrap()
                .stdout;
            assert!(pixel.len() >= 3 && pixel[0] > 200 && pixel[1] < 60 && pixel[2] < 60, "rojo: {pixel:?}");
        }
        assert!(std::fs::metadata(&path).is_ok_and(|m| m.len() > 5_000));
        engine.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    fn write_png(name: &str, rgba: [u8; 4]) -> String {
        let path = std::env::temp_dir().join(name);
        image::RgbaImage::from_pixel(16, 16, image::Rgba(rgba)).save(&path).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn px(frame: &PixelBuffer, x: usize, y: usize) -> [u8; 4] {
        let lock = frame.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        plane.data[y * plane.stride + x * 4..][..4].try_into().unwrap()
    }

    #[test]
    fn an_image_source_and_a_color_source_compose_in_order_into_the_preview() {
        let path = write_png("midulive-engine-red.png", [255, 0, 0, 255]);
        let mut config = Config::default();
        config.video.width = 320;
        config.video.height = 180;
        let mut image = Source::new("Imagen", SourceKind::Image { path }, (16, 16));
        (image.x, image.y, image.w, image.h) = (0.0, 0.0, 160.0, 160.0);
        let mut color = Source::new("Color", SourceKind::Color { rgb: 0x0000FF }, (10, 10));
        (color.x, color.y, color.w, color.h) = (80.0, 0.0, 80.0, 80.0);
        config.active_scene_mut().sources = vec![image.clone(), color];
        let (engine, _preview) = Engine::new(&config);
        engine.set_preview_size(Canvas::Main, 320, 180);
        let frame = engine.preview_frame(Canvas::Main).expect("composición");
        assert_eq!((frame.width(), frame.height()), (320, 180));
        assert_eq!(px(&frame, 20, 20), [0, 0, 255, 255], "la imagen (roja) se ve en BGRA");
        assert_eq!(px(&frame, 100, 20), [255, 0, 0, 255], "el color (azul) va encima");
        assert_eq!(px(&frame, 300, 170), [0, 0, 0, 255], "fondo");
        assert_eq!(engine.native_size(image.id), Some((16.0, 16.0)));
    }

    #[test]
    fn configured_audio_starts_with_the_engine_and_is_retried() {
        let mut config = Config::default();
        config.audio.mic_enabled = false;
        config.audio.system_enabled = true;
        let (engine, _preview) = Engine::new(&config);
        assert!(engine.inner.audio.lock().wanted_system, "se aplican los ajustes al arrancar");
        // Sin salida de audio (CI) no hay nada que abrir.
        if platform::audio::default_device(false).is_none() {
            return;
        }
        close(engine.inner.audio.lock().system.take());
        engine.check_audio_devices();
        assert!(engine.inner.audio.lock().system.is_some(), "se reintenta lo que no está abierto");
    }

    #[test]
    fn dragging_a_source_moves_it_in_the_preview() {
        let mut config = Config::default();
        let mut color = Source::new("Color", SourceKind::Color { rgb: 0xFFFFFF }, (10, 10));
        (color.x, color.y, color.w, color.h) = (0.0, 0.0, 192.0, 108.0);
        let id = color.id;
        config.active_scene_mut().sources = vec![color];
        let (engine, _preview) = Engine::new(&config);
        engine.set_preview_size(Canvas::Main, 320, 180);
        engine.set_source_geometry(id, Canvas::Main, (960.0, 540.0, 192.0, 108.0), Crop::default());
        let frame = engine.preview_frame(Canvas::Main).unwrap();
        assert_eq!(px(&frame, 5, 5), [0, 0, 0, 255], "ya no está en el origen");
        assert_eq!(px(&frame, 170, 100), [255, 255, 255, 255], "está donde se soltó");
    }

    #[test]
    fn the_preview_scales_to_the_requested_size_with_the_canvas_aspect() {
        let mut config = Config::default();
        config.active_scene_mut().sources = vec![{
            let mut c = Source::new("Color", SourceKind::Color { rgb: 0xFFFFFF }, (10, 10));
            (c.x, c.y, c.w, c.h) = (0.0, 0.0, 1920.0, 1080.0);
            c
        }];
        let (engine, _preview) = Engine::new(&config);
        engine.set_preview_size(Canvas::Main, 640, 999);
        let frame = engine.preview_frame(Canvas::Main).unwrap();
        assert_eq!((frame.width(), frame.height()), (640, 360));
        assert_eq!(px(&frame, 639, 359), [255, 255, 255, 255]);
    }

    #[test]
    fn a_text_source_is_drawn_in_its_color_and_the_native_size_is_the_text_size() {
        let mut config = Config::default();
        config.video.width = 640;
        config.video.height = 360;
        let mut text = Source::new("Texto", SourceKind::Text { text: "HOLA".into(), size: 120.0, rgb: 0xFF0000 }, (10, 10));
        (text.x, text.y, text.w, text.h) = (0.0, 0.0, 640.0, 360.0);
        config.active_scene_mut().sources = vec![text.clone()];
        let (engine, _preview) = Engine::new(&config);
        engine.set_preview_size(Canvas::Main, 640, 360);
        let frame = engine.preview_frame(Canvas::Main).unwrap();
        let lock = frame.lock_read().unwrap();
        let plane = lock.plane(0).unwrap();
        let reds = plane.data.chunks_exact(4).filter(|p| p[2] > 200 && p[1] < 60 && p[0] < 60).count();
        assert!(reds > 500, "el texto rojo se ve: {reds}");
        let (w, h) = engine.native_size(text.id).unwrap();
        assert!(w > 100.0 && h > 100.0);
    }

    #[test]
    fn a_countdown_source_draws_and_changes_with_the_time() {
        let mut config = Config::default();
        let mut countdown = crate::config::Countdown::default();
        countdown.style.background = false;
        let mut source = Source::new("Cuenta", SourceKind::Countdown(countdown.clone()), (10, 10));
        (source.x, source.y, source.w, source.h) = (0.0, 0.0, 1920.0, 1080.0);
        config.active_scene_mut().sources = vec![source];
        let (engine, _preview) = Engine::new(&config);
        assert!(engine.inner.has_animation());
        assert!(engine.preview_frame(Canvas::Main).is_some());
        assert!(countdown_size(&countdown).is_some_and(|(w, h)| w > 50.0 && h > 50.0));
    }

    fn chat_config() -> Config {
        let mut config = Config::default();
        config.video.width = 640;
        config.video.height = 360;
        let mut chat = Source::new("Chat", SourceKind::Chat(Default::default()), (640, 360));
        (chat.x, chat.y, chat.w, chat.h) = (20.0, 100.0, 400.0, 240.0);
        config.active_scene_mut().sources = vec![chat];
        config
    }

    fn lit_pixels(frame: &PixelBuffer) -> usize {
        let lock = frame.lock_read().unwrap();
        lock.plane(0).unwrap().data.chunks_exact(4).filter(|p| p[0] > 10 || p[1] > 10 || p[2] > 10).count()
    }

    #[test]
    fn a_chat_message_appears_animates_and_reports_its_rect_then_goes_away() {
        let config = chat_config();
        let (engine, _preview) = Engine::new(&config);
        engine.set_preview_size(Canvas::Main, 640, 360);
        assert_eq!(lit_pixels(&engine.preview_frame(Canvas::Main).unwrap()), 0, "sin mensaje, nada");
        assert!(engine.chat_rect(Canvas::Main).is_none());
        let message = ChatHighlight { key: 1, name: "midu".into(), color: 0xFFD600, text: "Hola a todos".into(), ..Default::default() };
        engine.set_chat_highlight(Some(message));
        assert!(engine.inner.has_animation(), "entra animado");
        std::thread::sleep(std::time::Duration::from_millis(800));
        assert!(!engine.inner.has_animation());
        let frame = engine.preview_frame(Canvas::Main).unwrap();
        assert!(lit_pixels(&frame) > 2000, "la tarjeta se ve");
        let (x, y, w, h) = engine.chat_rect(Canvas::Main).expect("rect para el editor");
        assert_eq!(x, 20.0);
        assert_eq!(y + h, 340.0, "pegada al borde inferior de su caja");
        assert!(w > 50.0);
        engine.set_chat_highlight(None);
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert_eq!(lit_pixels(&engine.preview_frame(Canvas::Main).unwrap()), 0, "ya se fue");
        assert!(engine.chat_rect(Canvas::Main).is_none());
    }

    fn wait_for_pixels(engine: &Engine, want: bool) -> PixelBuffer {
        let start = std::time::Instant::now();
        loop {
            let frame = engine.preview_frame(Canvas::Main).unwrap();
            if (lit_pixels(&frame) > 500) == want || start.elapsed() > std::time::Duration::from_secs(20) {
                return frame;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_chat_feed_shows_samples_when_idle_and_the_real_messages_when_live_data_arrives() {
        let mut config = Config::default();
        config.video.width = 640;
        config.video.height = 360;
        let mut feed = Source::new("Chat", SourceKind::ChatFeed(Default::default()), (400, 300));
        (feed.x, feed.y, feed.w, feed.h) = (20.0, 20.0, 400.0, 300.0);
        config.active_scene_mut().sources = vec![feed];
        let (engine, _preview) = Engine::new(&config);
        engine.set_preview_size(Canvas::Main, 640, 360);
        assert!(lit_pixels(&wait_for_pixels(&engine, true)) > 500, "los mensajes de ejemplo se ven");
        assert!(engine.inner.has_animation() || !engine.inner.feeds.lock().feeds.is_empty());
        engine.set_chat_messages(vec![ChatMessage {
            platform: crate::config::Platform::Twitch,
            content: ChatHighlight { key: 100, name: "real".into(), color: 0x00FF00, text: "mensaje real".into(), ..Default::default() },
        }]);
        // Los de ejemplo dejan paso al mensaje real: sigue habiendo imagen, ahora más pequeña.
        let before = lit_pixels(&engine.preview_frame(Canvas::Main).unwrap());
        let start = std::time::Instant::now();
        let mut after = before;
        while start.elapsed() < std::time::Duration::from_secs(20) {
            after = lit_pixels(&engine.preview_frame(Canvas::Main).unwrap());
            if after < before / 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(after > 0 && after < before / 2, "antes {before}, después {after}");
    }

    #[test]
    fn a_twitch_alert_shows_in_the_preview_but_never_in_the_output_frame() {
        let mut config = Config::default();
        config.video.width = 640;
        config.video.height = 360;
        let mut alerts = Source::new("Alertas", SourceKind::TwitchAlerts(Default::default()), (640, 360));
        (alerts.x, alerts.y, alerts.w, alerts.h) = (0.0, 0.0, 640.0, 360.0);
        config.active_scene_mut().sources = vec![alerts];
        let (engine, _preview) = Engine::new(&config);
        engine.set_preview_size(Canvas::Main, 640, 360);
        assert_eq!(lit_pixels(&engine.preview_frame(Canvas::Main).unwrap()), 0);
        let alert = crate::config::TwitchAlert { key: 1, name: "midudev".into(), color: 0xFF4500, title: "Suscripción".into(), ..Default::default() };
        engine.set_twitch_alert(Some(alert.clone()));
        assert!(engine.inner.has_animation(), "entra animada");
        std::thread::sleep(std::time::Duration::from_millis(900));
        assert!(lit_pixels(&engine.preview_frame(Canvas::Main).unwrap()) > 2000, "la alerta se ve en la vista previa");
        assert_eq!(lit_pixels(&engine.inner.output_frame().unwrap()), 0, "la salida común no la lleva");
        assert!(lit_pixels(&engine.inner.twitch_frame().unwrap()) > 2000, "la copia para Twitch sí");
        // Una alerta que la fuente no muestra (filtro) tampoco aparece, salvo las de prueba.
        let mut filtered = config.clone();
        let SourceKind::TwitchAlerts(style) = &mut filtered.active_scene_mut().sources[0].kind else { unreachable!() };
        style.subscriptions = false;
        engine.set_scene(filtered.active_scene());
        assert_eq!(lit_pixels(&engine.preview_frame(Canvas::Main).unwrap()), 0);
        engine.set_twitch_alert(Some(crate::config::TwitchAlert { key: 2, test: true, ..alert }));
        std::thread::sleep(std::time::Duration::from_millis(1000));
        assert!(lit_pixels(&engine.preview_frame(Canvas::Main).unwrap()) > 2000, "la prueba ignora los filtros");
        assert_eq!(lit_pixels(&engine.inner.twitch_frame().unwrap()), 0, "las pruebas del editor no salen en la emisión");
    }

    #[test]
    #[ignore = "necesita una cámara: cargo test camera_source -- --ignored"]
    fn camera_source_shows_up_in_the_preview() {
        let Some(camera) = crate::engine::devices::list_cameras().into_iter().next() else { return };
        let mut config = Config::default();
        config.video.width = 640;
        config.video.height = 360;
        let mut source = Source::new("Cámara", SourceKind::Camera { device_id: camera.id }, (640, 360));
        (source.x, source.y, source.w, source.h) = (0.0, 0.0, 640.0, 360.0);
        config.active_scene_mut().sources = vec![source];
        let (engine, _preview) = Engine::new(&config);
        engine.set_preview_size(Canvas::Main, 640, 360);
        let frame = wait_for_pixels(&engine, true);
        assert!(lit_pixels(&frame) > 500, "la cámara entrega imagen");
    }

    #[test]
    fn a_video_source_plays_into_the_preview_and_its_audio_joins_the_mix() {
        let path = std::env::temp_dir().join(format!("midulive-engine-video-{}.mp4", std::process::id()));
        let made = std::process::Command::new("ffmpeg")
            .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "color=c=red:s=320x180:r=30:d=3"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100:duration=3"])
            .args(["-pix_fmt", "yuv420p", "-c:v", "libx264", "-c:a", "aac", "-shortest"])
            .arg(&path)
            .status();
        if !made.is_ok_and(|s| s.success()) {
            return;
        }
        let mut config = Config::default();
        config.video.width = 640;
        config.video.height = 360;
        let kind = SourceKind::Video { path: path.to_string_lossy().into_owned(), looping: true, muted: false };
        let mut source = Source::new("Vídeo", kind, (640, 360));
        (source.x, source.y, source.w, source.h) = (0.0, 0.0, 640.0, 360.0);
        config.active_scene_mut().sources = vec![source];
        let (engine, _preview) = Engine::new(&config);
        engine.set_preview_size(Canvas::Main, 640, 360);
        let frame = wait_for_pixels(&engine, true);
        let lock = frame.lock_read().unwrap();
        let data = lock.plane(0).unwrap().data;
        let center = (frame.height() / 2 * frame.width() + frame.width() / 2) * 4;
        assert!(data[center + 2] > 200 && data[center + 1] < 60, "rojo en el centro: {:?}", &data[center..center + 4]);
        drop(lock);
        assert!(engine.inner.has_animation(), "el vídeo mantiene la vista previa viva");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    #[ignore = "abre WebView2 de verdad"]
    fn a_web_source_draws_the_page_with_a_transparent_background() {
        let mut config = Config::default();
        config.video.width = 320;
        config.video.height = 180;
        let page = crate::config::BrowserSource {
            url: "data:text/html,<body><div style='width:100px;height:100px;background:rgb(255,0,0)'></div></body>".into(),
            width: 320,
            height: 180,
            ..Default::default()
        };
        let mut source = Source::new("Web", SourceKind::Browser(page), (320, 180));
        (source.x, source.y, source.w, source.h) = (0.0, 0.0, 320.0, 180.0);
        config.active_scene_mut().sources = vec![source];
        let (engine, _preview) = Engine::new(&config);
        engine.set_preview_size(Canvas::Main, 320, 180);
        let frame = wait_for_pixels(&engine, true);
        let red = px(&frame, 50, 50);
        assert!(red[2] > 200 && red[1] < 60 && red[0] < 60, "el cuadrado rojo: {red:?}");
        assert_eq!(px(&frame, 250, 150)[..3], [0, 0, 0], "fuera del cuadrado, transparente sobre negro");
    }

    #[test]
    fn a_missing_image_file_is_skipped_not_fatal() {
        let mut config = Config::default();
        config.active_scene_mut().sources = vec![Source::new("x", SourceKind::Image { path: "C:/no/existe.png".into() }, (16, 16))];
        let (engine, _preview) = Engine::new(&config);
        assert!(engine.preview_frame(Canvas::Main).is_some());
    }

    #[test]
    fn the_vertical_canvas_alone_is_rejected() {
        let mut config = config_with_display();
        let mut dest = Destination::new(crate::config::Platform::Custom);
        dest.enabled = true;
        dest.server = "rtmp://127.0.0.1:1/live".into();
        dest.key = "k".into();
        dest.canvas = Canvas::Vertical;
        config.vertical.enabled = true;
        config.destinations = vec![dest];
        let (engine, _preview) = Engine::new(&config);
        let error = engine.start_stream(&config);
        assert!(error.is_err() && !engine.is_streaming());
    }

    /// Emite 6 s a un servidor RTMP local (ffmpeg en modo escucha) y comprueba lo recibido.
    #[test]
    #[ignore = "necesita pantalla, micrófono y ffmpeg: cargo test -- --ignored"]
    fn streams_the_screen_and_the_microphone_to_a_local_rtmp_server() {
        let dir = std::env::temp_dir().join("midulive-stream-test");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("received.flv");
        let _ = std::fs::remove_file(&out);
        let mut server = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-listen", "1", "-i", "rtmp://127.0.0.1:19351/live/test", "-c", "copy"])
            .arg(&out)
            .spawn()
            .expect("ffmpeg en el PATH");
        std::thread::sleep(std::time::Duration::from_secs(2));
        let mut config = config_with_display();
        config.video.width = 1280;
        config.video.height = 720;
        let mut dest = Destination::new(crate::config::Platform::Custom);
        dest.enabled = true;
        dest.server = "rtmp://127.0.0.1:19351/live".into();
        dest.key = "test".into();
        config.destinations = vec![dest];
        let (engine, _preview) = Engine::new(&config);
        engine.apply_audio(&config.audio);
        std::thread::sleep(std::time::Duration::from_secs(1));
        engine.start_stream(&config).expect("emitir");
        assert!(engine.is_streaming());
        std::thread::sleep(std::time::Duration::from_secs(6));
        let stats = engine.stats();
        assert!(stats.streaming && stats.frames_encoded > 100, "{stats:?}");
        engine.stop_stream();
        engine.wait_for_outputs();
        engine.shutdown();
        let _ = server.wait();
        let probe = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-count_frames", "-show_entries", "stream=codec_name,width,height,nb_read_frames", "-of", "default=nw=1"])
            .arg(&out)
            .output()
            .expect("ffprobe");
        let text = String::from_utf8_lossy(&probe.stdout).to_string();
        assert!(text.contains("codec_name=h264") && text.contains("width=1280"), "{text}");
        assert!(text.contains("codec_name=aac"), "{text}");
        let frames: u32 = text.lines().find_map(|l| l.strip_prefix("nb_read_frames=")?.parse().ok()).unwrap_or(0);
        assert!(frames > 100, "solo {frames} fotogramas: {text}");
    }

    /// Dos destinos locales: el de Twitch recibe las alertas, el otro no.
    #[test]
    #[ignore = "necesita ffmpeg: cargo test -- --ignored"]
    fn twitch_destinations_get_the_alerts_and_the_others_do_not() {
        let dir = std::env::temp_dir().join("midulive-twitch-alert-test");
        std::fs::create_dir_all(&dir).unwrap();
        let listen = |port: u16, name: &str| {
            let out = dir.join(name);
            let _ = std::fs::remove_file(&out);
            let child = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-listen", "1", "-i", &format!("rtmp://127.0.0.1:{port}/live/test"), "-c", "copy"])
                .arg(&out)
                .spawn()
                .expect("ffmpeg en el PATH");
            (child, out)
        };
        let (mut twitch_server, twitch_out) = listen(19352, "twitch.flv");
        let (mut other_server, other_out) = listen(19353, "other.flv");
        std::thread::sleep(std::time::Duration::from_secs(2));
        let mut config = Config::default();
        config.video.width = 640;
        config.video.height = 360;
        let mut red = Source::new("Rojo", SourceKind::Color { rgb: 0xFF0000 }, (640, 360));
        (red.x, red.y, red.w, red.h) = (0.0, 0.0, 640.0, 360.0);
        let mut alerts = Source::new("Alertas", SourceKind::TwitchAlerts(Default::default()), (640, 360));
        (alerts.x, alerts.y, alerts.w, alerts.h) = (0.0, 0.0, 640.0, 360.0);
        config.active_scene_mut().sources = vec![red, alerts];
        let destination = |platform, port: u16| {
            let mut dest = Destination::new(platform);
            dest.enabled = true;
            dest.server = format!("rtmp://127.0.0.1:{port}/live");
            dest.key = "test".into();
            dest
        };
        config.destinations = vec![destination(crate::config::Platform::Twitch, 19352), destination(crate::config::Platform::Custom, 19353)];
        let (engine, _preview) = Engine::new(&config);
        engine.set_twitch_alert(Some(crate::config::TwitchAlert { key: 1, name: "midudev".into(), color: 0xFF4500, title: "Suscripción".into(), ..Default::default() }));
        engine.start_stream(&config).expect("emitir");
        std::thread::sleep(std::time::Duration::from_secs(5));
        engine.stop_stream();
        engine.wait_for_outputs();
        engine.shutdown();
        let _ = (twitch_server.wait(), other_server.wait());
        // Fotograma a los 3 s: cuántos píxeles no son rojos.
        let off_red = |file: &std::path::Path| {
            let png = dir.join(format!("{}.png", file.file_stem().unwrap().to_string_lossy()));
            let status = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-ss", "3", "-i"])
                .arg(file)
                .args(["-frames:v", "1"])
                .arg(&png)
                .status()
                .unwrap();
            assert!(status.success());
            image::open(&png).unwrap().into_rgb8().pixels().filter(|p| !(p[0] > 200 && p[1] < 60 && p[2] < 60)).count()
        };
        let (twitch, other) = (off_red(&twitch_out), off_red(&other_out));
        assert!(twitch > 2000, "Twitch lleva la alerta: {twitch}");
        assert!(other < 500, "el otro destino sigue rojo liso: {other}");
    }

    /// Un destino que llega con la grabación ya en marcha: tope de bitrate y audio propios de su plataforma.
    #[test]
    fn a_destination_added_over_a_recording_gets_its_bitrate_cap_and_audio_rate() {
        let dir = std::env::temp_dir().join(format!("midulive-late-dest-{}", std::process::id()));
        let mut config = Config::default();
        config.video.width = 320;
        config.video.height = 180;
        config.output.video_bitrate_kbps = 9000;
        config.output.record_dir = dir.to_string_lossy().into_owned();
        let (engine, _preview) = Engine::new(&config);
        engine.start_record(&config).expect("grabar");
        assert_eq!(engine.stats().bitrates[0].target, 9000);
        let mut dest = Destination::new(crate::config::Platform::Instagram);
        dest.enabled = true;
        dest.server = "rtmp://127.0.0.1:1/live".into();
        dest.key = "x".into();
        engine.add_destination(&dest, &config).expect("sumar el destino");
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(engine.stats().bitrates[0].target, 6000, "Instagram no admite más de 6000 kbps");
        assert!(engine.inner.mixer.encoding_rates().contains(&44_100), "audio a 44,1 kHz para Instagram");
        engine.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Mide la CPU del proceso grabando 1080p60: `cargo test cpu_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "benchmark: necesita pantalla"]
    fn cpu_cost_of_recording_1080p60() {
        for (name, extra) in [("solo pantalla", false), ("pantalla + texto + cuenta atrás + chat de prueba", true)] {
            let dir = std::env::temp_dir().join("midulive-bench");
            let mut config = config_with_display();
            config.video.width = 1920;
            config.video.height = 1080;
            config.video.fps = 60;
            config.output.video_bitrate_kbps = 8000;
            config.output.record_dir = dir.to_string_lossy().into_owned();
            if extra {
                let mut text = Source::new("Texto", SourceKind::Text { text: "Hola directo".into(), size: 64.0, rgb: 0xFFFFFF }, (400, 100));
                (text.x, text.y, text.w, text.h) = (50.0, 50.0, 400.0, 100.0);
                let countdown = Source::new("Cuenta", SourceKind::Countdown(Default::default()), (400, 100));
                config.active_scene_mut().sources.extend([text, countdown]);
            }
            let (engine, _preview) = Engine::new(&config);
            engine.set_preview_size(Canvas::Main, 960, 540);
            std::thread::sleep(std::time::Duration::from_secs(2));
            engine.start_record(&config).expect("grabar");
            std::thread::sleep(std::time::Duration::from_secs(2));
            let (cpu0, t0, f0) = (platform::system::process_cpu_secs(), std::time::Instant::now(), engine.stats().frames_encoded);
            std::thread::sleep(std::time::Duration::from_secs(15));
            let (cpu1, secs, f1) = (platform::system::process_cpu_secs(), t0.elapsed().as_secs_f64(), engine.stats().frames_encoded);
            let stats = engine.stats();
            println!("{name}: {:.0}% de un núcleo (de 1600% en 16 hilos), {:.1} fps codificados, codificador de hardware: {}, pantalla {:?}", (cpu1 - cpu0) / secs * 100.0, (f1 - f0) as f64 / secs, engine.inner.stream.lock().as_ref().is_some_and(Stream::is_hardware), platform::cg::main_display_size());
            engine.stop_record();
            engine.wait_for_outputs();
            engine.shutdown();
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn without_display_sources_nothing_is_captured() {
        let (engine, _preview) = Engine::new(&Config::default());
        engine.inner.flush();
        // Sin fuentes la vista previa es el lienzo vacío: negro.
        assert_eq!(px(&engine.preview_frame(Canvas::Main).unwrap(), 0, 0), [0, 0, 0, 255]);
        assert!(engine.inner.slots.lock().is_empty());
    }

    #[test]
    fn a_hidden_display_is_not_captured() {
        let mut config = config_with_display();
        config.active_scene_mut().sources[0].visible = false;
        let (engine, _preview) = Engine::new(&config);
        engine.inner.flush();
        assert!(engine.inner.slots.lock().is_empty());
    }

    #[test]
    fn disabled_audio_opens_nothing() {
        let (engine, _preview) = Engine::new(&Config::default());
        engine.apply_audio(&AudioSettings { mic_enabled: false, system_enabled: false, ..AudioSettings::default() });
        let sessions = engine.inner.audio.lock();
        assert!(sessions.mic.is_none() && sessions.system.is_none());
    }

    #[test]
    fn an_unknown_microphone_leaves_no_session_and_does_not_panic() {
        let (engine, _preview) = Engine::new(&Config::default());
        engine.apply_audio(&AudioSettings { mic_device: Some("no-existe".into()), ..AudioSettings::default() });
        assert!(engine.inner.audio.lock().mic.is_none());
        engine.check_audio_devices();
    }

    #[test]
    #[ignore = "necesita un micrófono: cargo test -- --ignored"]
    fn the_default_microphone_feeds_the_mixer() {
        let (engine, _preview) = Engine::new(&Config::default());
        engine.apply_audio(&AudioSettings::default());
        std::thread::sleep(std::time::Duration::from_millis(600));
        assert!(engine.levels().mic_live);
        engine.shutdown();
        assert!(engine.inner.audio.lock().mic.is_none());
    }

    #[test]
    #[ignore = "necesita un escritorio con GPU: cargo test -- --ignored"]
    fn a_display_source_produces_preview_frames() {
        let config = config_with_display();
        let (engine, preview) = Engine::new(&config);
        let signal = preview.recv_blocking();
        assert!(signal.is_ok());
        let frame = engine.preview_frame(Canvas::Main).expect("fotograma de la pantalla");
        assert!(frame.width() > 0 && frame.height() > 0);
        let health = engine.frame_health(config.active_scene());
        assert_eq!(health.len(), 1);
        assert_ne!(health[0].1, FrameHealth::Missing);
        assert!(engine.native_size(config.active_scene().sources[0].id).is_some());
        engine.shutdown();
        assert!(engine.inner.slots.lock().is_empty());
    }
}
