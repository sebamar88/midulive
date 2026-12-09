//! Motor de Windows. Captura pantallas y enseña la primera en la vista previa; todavía
//! sin composición, audio ni codificación: emitir y grabar se rechazan con un error claro.

pub use super::stats::{FrameHealth, Levels, Stats};

use super::audio::Mixer;
use super::capture::{CaptureKey, FrameSlot};
use super::sys::{PixelBuffer, is_black};
use crate::config::{
    AudioSettings, Canvas, ChatHighlight, ChatMessage, Config, Crop, Destination, Rect, Scene, Source, SourceKind,
    TransitionSettings, TwitchAlert, VideoSettings,
};
use crate::i18n::tr;
use anyhow::{Result, bail};
use parking_lot::Mutex;
use platform::capture::CaptureSession;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Una pantalla en captura: su último fotograma y la sesión que lo produce.
struct Capture {
    slot: Arc<FrameSlot>,
    _session: CaptureSession,
}

struct Inner {
    mixer: Arc<Mixer>,
    chat_messages: Mutex<Arc<Vec<ChatMessage>>>,
    preview_visible: Mutex<bool>,
    preview_tx: async_channel::Sender<()>,
    scene: Mutex<Arc<Scene>>,
    fps: Mutex<u32>,
    captures: Mutex<HashMap<CaptureKey, Capture>>,
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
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

impl Inner {
    /// Abre las capturas que la escena necesita y cierra las que ya no.
    fn sync(&self) {
        let scene = self.scene.lock().clone();
        let wanted: Vec<CaptureKey> = visible_displays(&scene).map(|(_, key)| key).collect();
        let fps = *self.fps.lock();
        let mut captures = self.captures.lock();
        captures.retain(|key, _| wanted.contains(key));
        for key in wanted {
            if captures.contains_key(&key) {
                continue;
            }
            let CaptureKey::Display { display, cursor } = &key else { continue };
            let ids = platform::cg::active_displays();
            let Some(id) = display.resolve(ids, platform::cg::display_uuid) else {
                log::warn!("Captura de pantalla: la pantalla {display:?} no está conectada");
                continue;
            };
            let slot = Arc::new(FrameSlot::default());
            let (frames, preview) = (slot.clone(), self.preview_tx.clone());
            let started = CaptureSession::start_display(id, *cursor, fps, move |frame| {
                frames.publish(frame);
                let _ = preview.try_send(());
            });
            match started {
                Ok(session) => {
                    captures.insert(key, Capture { slot, _session: session });
                }
                Err(e) => log::warn!("Captura de pantalla {id}: {e}"),
            }
        }
    }

    fn frame_of(&self, source: &Source) -> Option<PixelBuffer> {
        let key = CaptureKey::for_source(&source.kind)?;
        self.captures.lock().get(&key)?.slot.get()
    }
}

impl Engine {
    pub fn new(config: &Config) -> (Self, async_channel::Receiver<()>) {
        let (preview_tx, preview_rx) = async_channel::bounded(1);
        let inner = Arc::new(Inner {
            mixer: Mixer::start(),
            chat_messages: Mutex::default(),
            preview_visible: Mutex::default(),
            preview_tx,
            scene: Mutex::new(Arc::new(config.active_scene().clone())),
            fps: Mutex::new(config.video.fps),
            captures: Mutex::default(),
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
            // La frecuencia se fija al abrir la captura: se reabren con la nueva.
            self.inner.captures.lock().clear();
            self.inner.sync();
        }
    }

    pub fn set_vertical(&self, _size: Option<(u32, u32)>) {}
    pub fn set_preview_canvases(&self, _canvases: &[Canvas]) {}

    pub fn restart_capture(&self, kind: &SourceKind) {
        if let Some(key) = CaptureKey::for_source(kind) {
            self.inner.captures.lock().remove(&key);
            self.inner.sync();
        }
    }

    pub fn apply_audio(&self, _audio: &AudioSettings) {}
    pub fn check_audio_devices(&self) {}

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
        let scene = self.inner.scene.lock().clone();
        visible_displays(&scene).find_map(|(source, _)| self.inner.frame_of(source))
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
        false
    }

    pub fn is_recording(&self) -> bool {
        false
    }

    pub fn start_stream(&self, _config: &Config) -> Result<()> {
        bail!(unsupported())
    }

    pub fn add_destination(&self, _dest: &Destination, _config: &Config) -> Result<()> {
        bail!(unsupported())
    }

    pub fn remove_destination(&self, _id: u64) {}

    pub fn resync_stream(&self) -> bool {
        false
    }

    pub fn stop_stream(&self) {}

    pub fn start_record(&self, _config: &Config) -> Result<PathBuf> {
        bail!(unsupported())
    }

    pub fn stop_record(&self) -> Option<PathBuf> {
        None
    }

    pub fn levels(&self) -> Levels {
        Levels::default()
    }

    pub fn stats(&self) -> Stats {
        Stats::default()
    }

    pub fn wait_for_outputs(&self) {}

    pub fn shutdown(&self) {
        self.inner.captures.lock().clear();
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
    fn streaming_and_recording_report_unsupported() {
        let config = Config::default();
        let (engine, _preview) = Engine::new(&config);
        assert!(engine.start_stream(&config).is_err());
        assert!(engine.start_record(&config).is_err());
        assert!(!engine.is_streaming() && !engine.is_recording());
    }

    #[test]
    fn without_display_sources_nothing_is_captured() {
        let (engine, _preview) = Engine::new(&Config::default());
        assert!(engine.preview_frame(Canvas::Main).is_none());
        assert!(engine.inner.captures.lock().is_empty());
    }

    #[test]
    fn a_hidden_display_is_not_captured() {
        let mut config = config_with_display();
        config.active_scene_mut().sources[0].visible = false;
        let (engine, _preview) = Engine::new(&config);
        assert!(engine.inner.captures.lock().is_empty());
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
        assert!(engine.inner.captures.lock().is_empty());
    }
}
