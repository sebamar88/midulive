//! Datos de estado que la UI lee del motor. Son independientes de la plataforma.

use super::enhanced::EnhancedState;
use super::gpu::{EncoderStatus, GpuStats};
use super::output::DestState;
use crate::config::Canvas;

#[derive(Clone, Debug, Default)]
pub struct DestStats {
    pub id: u64,
    pub state: Option<DestState>,
    pub kbps: u32,
    pub dropped_frames: u64,
    /// Fotogramas de vídeo que llegaron a este destino (enviados + descartados).
    pub total_frames: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Levels {
    pub mic: (f32, f32),
    pub system: (f32, f32),
    pub master: (f32, f32),
    pub mic_live: bool,
    pub system_live: bool,
    /// El micrófono llega recortado del dispositivo (ver `AudioInput::clipping`).
    pub mic_clipping: bool,
}

/// Bitrate de vídeo de un lienzo en marcha: el configurado y el que usa ahora
/// (menor si el bitrate dinámico lo ha bajado por congestión).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanvasBitrate {
    pub canvas: Canvas,
    pub current: u32,
    pub target: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub render_fps: f32,
    pub streaming: bool,
    pub recording: bool,
    pub stream_secs: u64,
    pub record_secs: u64,
    pub frames_encoded: u64,
    pub frames_lagged: u64,
    /// Frames que el codificador no pudo procesar.
    pub frames_failed: u64,
    pub total_kbps: u32,
    pub dests: Vec<DestStats>,
    pub bitrates: Vec<CanvasBitrate>,
    pub record_bytes: u64,
    pub record_error: Option<String>,
    pub cpu_percent: f32,
    pub mem_mb: f32,
    pub gpu: GpuStats,
    /// Codificadores activos (uno por lienzo que emite o graba, más las
    /// calidades de Twitch Enhanced Broadcasting).
    pub encoders: Vec<EncoderStatus>,
    /// Twitch Enhanced Broadcasting en la emisión en curso.
    pub enhanced: Option<EnhancedState>,
}

/// Estado de la imagen de una fuente antes de emitir.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameHealth {
    /// Todavía no ha llegado ningún frame (permiso denegado, dispositivo ocupado…).
    Missing,
    /// La imagen es negra.
    Black,
    Ok,
}
