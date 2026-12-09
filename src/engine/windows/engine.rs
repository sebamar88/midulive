//! Motor de Windows. Todavía sin captura, composición ni codificación: mantiene el
//! estado que la UI espera y rechaza con un error claro emitir o grabar.

pub use super::stats::{FrameHealth, Levels, Stats};

use super::audio::Mixer;
use super::sys::PixelBuffer;
use crate::config::{
    AudioSettings, Canvas, ChatHighlight, ChatMessage, Config, Crop, Destination, Rect, Scene, SourceKind,
    TransitionSettings, TwitchAlert, VideoSettings,
};
use crate::i18n::tr;
use anyhow::{Result, bail};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone)]
pub struct Engine {
    mixer: Arc<Mixer>,
    chat_messages: Arc<Mutex<Arc<Vec<ChatMessage>>>>,
    preview_visible: Arc<Mutex<bool>>,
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

impl Engine {
    pub fn new(_config: &Config) -> (Self, async_channel::Receiver<()>) {
        let (_preview_tx, preview_rx) = async_channel::bounded(1);
        let engine = Self {
            mixer: Mixer::start(),
            chat_messages: Arc::default(),
            preview_visible: Arc::default(),
        };
        (engine, preview_rx)
    }

    pub fn mixer(&self) -> &Arc<Mixer> {
        &self.mixer
    }

    pub fn set_chat_messages(&self, messages: Vec<ChatMessage>) {
        *self.chat_messages.lock() = Arc::new(messages);
    }

    pub fn chat_messages(&self) -> Arc<Vec<ChatMessage>> {
        self.chat_messages.lock().clone()
    }

    pub fn set_chat_highlight(&self, _chat: Option<ChatHighlight>) {}
    pub fn set_twitch_alert(&self, _alert: Option<TwitchAlert>) {}
    pub fn set_scene(&self, _scene: &Scene) {}
    pub fn set_scenes(&self, _scenes: &[Scene]) {}
    pub fn set_source_geometry(&self, _id: u64, _canvas: Canvas, _rect: Rect, _crop: Crop) {}
    pub fn set_transition(&self, _transition: TransitionSettings) {}

    pub fn in_transition(&self) -> bool {
        false
    }

    pub fn set_video(&self, _video: &VideoSettings) {}
    pub fn set_vertical(&self, _size: Option<(u32, u32)>) {}
    pub fn set_preview_canvases(&self, _canvases: &[Canvas]) {}
    pub fn restart_capture(&self, _kind: &SourceKind) {}
    pub fn apply_audio(&self, _audio: &AudioSettings) {}
    pub fn check_audio_devices(&self) {}

    pub fn frame_health(&self, scene: &Scene) -> Vec<(u64, FrameHealth)> {
        scene.sources.iter().map(|source| (source.id, FrameHealth::Missing)).collect()
    }

    pub fn preview_frame(&self, _canvas: Canvas) -> Option<PixelBuffer> {
        None
    }

    pub fn set_preview_size(&self, _canvas: Canvas, _width: u32, _height: u32) {}

    pub fn preview_seen(&self) {
        *self.preview_visible.lock() = true;
    }

    pub fn preview_visible(&self) -> bool {
        *self.preview_visible.lock()
    }

    pub fn chat_rect(&self, _canvas: Canvas) -> Option<(f32, f32, f32, f32)> {
        None
    }

    pub fn native_size(&self, _source_id: u64) -> Option<(f32, f32)> {
        None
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
    pub fn shutdown(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_and_recording_report_unsupported() {
        let config = Config::default();
        let (engine, _preview) = Engine::new(&config);
        assert!(engine.start_stream(&config).is_err());
        assert!(engine.start_record(&config).is_err());
        assert!(!engine.is_streaming() && !engine.is_recording());
    }
}
