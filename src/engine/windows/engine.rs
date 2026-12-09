//! Motor de Windows. Captura pantallas y enseña la primera en la vista previa; todavía
//! sin composición, audio ni codificación: emitir y grabar se rechazan con un error claro.

pub use super::stats::{FrameHealth, Levels, Stats};

#[path = "scale.rs"]
mod scale;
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

/// Órdenes para el hilo de capturas. Abrir y cerrar sesiones de Windows.Graphics.Capture hace
/// llamadas COM entre apartamentos que bombean mensajes de ventana: desde el hilo de la UI
/// repintarían la ventana con la `App` ya prestada (`RefCell already borrowed`). Por eso las
/// gestiona un hilo propio.
enum Command {
    /// Capturas que la escena necesita ahora y a cuántos fps.
    Sync { wanted: Vec<CaptureKey>, fps: u32 },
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
    stream: Mutex<Option<Stream>>,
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

fn unsupported() -> anyhow::Error {
    anyhow::anyhow!(
        "{}",
        tr(
            "La emisión y la grabación todavía no están disponibles en Windows",
            "Streaming and recording are not available on Windows yet"
        )
    )
}

/// Pantallas visibles de la escena, en orden de pintado.
fn visible_displays(scene: &Scene) -> impl Iterator<Item = (&Source, CaptureKey)> {
    scene
        .sources
        .iter()
        .filter(|s| s.visible && matches!(s.kind, SourceKind::Display { .. }))
        .filter_map(|s| CaptureKey::for_source(&s.kind).map(|key| (s, key)))
}

/// Hilo de capturas: dueño de las sesiones; publica los fotogramas en `slots`.
fn capture_worker(
    commands: std::sync::mpsc::Receiver<Command>,
    slots: Arc<Mutex<HashMap<CaptureKey, Arc<FrameSlot>>>>,
    preview: async_channel::Sender<()>,
) {
    let mut sessions: HashMap<CaptureKey, CaptureSession> = HashMap::new();
    let (mut wanted, mut fps) = (Vec::<CaptureKey>::new(), 30u32);
    let mut running_fps = fps;
    while let Ok(command) = commands.recv() {
        match command {
            Command::Sync { wanted: new, fps: new_fps } => {
                wanted = new;
                fps = new_fps;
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
        slots.lock().retain(|key, _| wanted.contains(key));
        for key in &wanted {
            if sessions.contains_key(key) {
                continue;
            }
            let CaptureKey::Display { display, cursor } = key else { continue };
            let Some(id) = display.resolve(platform::cg::active_displays(), platform::cg::display_uuid) else {
                log::warn!("Captura de pantalla: la pantalla {display:?} no está conectada");
                continue;
            };
            let slot = Arc::new(FrameSlot::default());
            let (frames, signal) = (slot.clone(), preview.clone());
            match CaptureSession::start_display(id, *cursor, fps, move |frame| {
                frames.publish(frame);
                let _ = signal.try_send(());
            }) {
                Ok(session) => {
                    slots.lock().insert(key.clone(), slot);
                    sessions.insert(key.clone(), session);
                }
                Err(e) => log::warn!("Captura de pantalla {id}: {e}"),
            }
        }
    }
}

impl Inner {
    /// Pide al hilo de capturas que abra las que la escena necesita y cierre las demás.
    fn sync(&self) {
        let scene = self.scene.lock().clone();
        let wanted = visible_displays(&scene).map(|(_, key)| key).collect();
        let _ = self.commands.send(Command::Sync { wanted, fps: *self.fps.lock() });
    }

    /// Espera a que el hilo de capturas atienda lo pedido hasta ahora.
    fn flush(&self) {
        let (done, wait) = std::sync::mpsc::channel();
        if self.commands.send(Command::Flush(done)).is_ok() {
            let _ = wait.recv();
        }
    }

    /// Fotograma del lienzo principal: la primera pantalla visible (sin compositor todavía).
    fn main_frame(&self) -> Option<PixelBuffer> {
        let scene = self.scene.lock().clone();
        visible_displays(&scene).find_map(|(source, _)| self.frame_of(source))
    }

    fn frame_of(&self, source: &Source) -> Option<PixelBuffer> {
        let key = CaptureKey::for_source(&source.kind)?;
        self.slots.lock().get(&key)?.get()
    }
}

impl Engine {
    pub fn new(config: &Config) -> (Self, async_channel::Receiver<()>) {
        let (preview_tx, preview_rx) = async_channel::bounded(1);
        let (commands, receiver) = std::sync::mpsc::channel();
        let slots = Arc::<Mutex<HashMap<CaptureKey, Arc<FrameSlot>>>>::default();
        let worker_slots = slots.clone();
        let spawned = std::thread::Builder::new()
            .name("midulive-capture".into())
            .spawn(move || capture_worker(receiver, worker_slots, preview_tx));
        if let Err(e) = spawned {
            log::error!("No se pudo crear el hilo de capturas: {e}");
        }
        let inner = Arc::new(Inner {
            mixer: Mixer::start(),
            audio: Mutex::default(),
            chat_messages: Mutex::default(),
            preview_visible: Mutex::default(),
            scene: Mutex::new(Arc::new(config.active_scene().clone())),
            fps: Mutex::new(config.video.fps),
            slots,
            commands,
            stream: Mutex::default(),
            workers: OutputWorkers::default(),
        });
        inner.sync();
        (Self { inner }, preview_rx)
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

    pub fn set_chat_highlight(&self, _chat: Option<ChatHighlight>) {}
    pub fn set_twitch_alert(&self, _alert: Option<TwitchAlert>) {}

    pub fn set_scene(&self, scene: &Scene) {
        *self.inner.scene.lock() = Arc::new(scene.clone());
        self.inner.sync();
    }

    pub fn set_scenes(&self, _scenes: &[Scene]) {}
    pub fn set_source_geometry(&self, _id: u64, _canvas: Canvas, _rect: Rect, _crop: Crop) {}
    pub fn set_transition(&self, _transition: TransitionSettings) {}

    pub fn in_transition(&self) -> bool {
        false
    }

    pub fn set_video(&self, video: &VideoSettings) {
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
    }

    pub fn frame_health(&self, scene: &Scene) -> Vec<(u64, FrameHealth)> {
        visible_displays(scene)
            .map(|(source, _)| {
                let health = match self.inner.frame_of(source) {
                    None => FrameHealth::Missing,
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
        self.inner.main_frame()
    }

    pub fn set_preview_size(&self, _canvas: Canvas, _width: u32, _height: u32) {}

    pub fn preview_seen(&self) {
        *self.inner.preview_visible.lock() = true;
    }

    pub fn preview_visible(&self) -> bool {
        *self.inner.preview_visible.lock()
    }

    pub fn chat_rect(&self, _canvas: Canvas) -> Option<(f32, f32, f32, f32)> {
        None
    }

    pub fn native_size(&self, source_id: u64) -> Option<(f32, f32)> {
        let scene = self.inner.scene.lock().clone();
        let source = scene.sources.iter().find(|s| s.id == source_id)?;
        let frame = self.inner.frame_of(source)?;
        Some((frame.width() as f32, frame.height() as f32))
    }

    pub fn is_streaming(&self) -> bool {
        self.inner.stream.lock().is_some()
    }

    pub fn is_recording(&self) -> bool {
        false
    }

    pub fn start_stream(&self, config: &Config) -> Result<()> {
        let mut slot = self.inner.stream.lock();
        if slot.is_some() {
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
        let weak = Arc::downgrade(&self.inner);
        let source: stream::FrameSource = Arc::new(move || weak.upgrade()?.main_frame());
        let stream = Stream::start(config, &main, &self.inner.mixer, self.inner.workers.clone(), source)?;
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
            self.stop_stream();
        }
    }

    pub fn resync_stream(&self) -> bool {
        self.inner.stream.lock().as_ref().is_some_and(|stream| stream.resync(&self.inner.mixer))
    }

    pub fn stop_stream(&self) {
        let Some(stream) = self.inner.stream.lock().take() else { return };
        let started = stream.started();
        stream.stop(&self.inner.mixer);
        log::info!("Emisión detenida tras {} s", started.elapsed().as_secs());
    }

    pub fn start_record(&self, _config: &Config) -> Result<PathBuf> {
        bail!(unsupported())
    }

    pub fn stop_record(&self) -> Option<PathBuf> {
        None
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
            stats.streaming = true;
            stats.stream_secs = stream.started().elapsed().as_secs();
            stream.fill_stats(&mut stats, Canvas::Main);
        }
        stats
    }

    pub fn wait_for_outputs(&self) {
        self.inner.workers.wait();
    }

    pub fn shutdown(&self) {
        self.stop_stream();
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
    fn streaming_needs_a_destination_and_recording_is_unsupported() {
        let config = Config::default();
        let (engine, _preview) = Engine::new(&config);
        assert!(engine.start_stream(&config).is_err());
        assert!(engine.start_record(&config).is_err());
        assert!(!engine.is_streaming() && !engine.is_recording());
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

    #[test]
    fn without_display_sources_nothing_is_captured() {
        let (engine, _preview) = Engine::new(&Config::default());
        engine.inner.flush();
        assert!(engine.preview_frame(Canvas::Main).is_none());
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
