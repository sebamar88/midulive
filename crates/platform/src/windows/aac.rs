//! Codificador AAC. Todavía no hay implementación con Media Foundation: `new`
//! devuelve siempre error y el motor lo avisa al abrir la emisión.

/// Código de «no soportado» (`E_NOTIMPL` de Win32).
const NOT_IMPLEMENTED: i32 = 0x8000_4001u32 as i32;

pub struct AacEncoder(std::convert::Infallible);

impl AacEncoder {
    pub fn new(
        _sample_rate: u32,
        _output_rate: u32,
        _channels: u32,
        _frames_per_packet: u32,
        _bitrate_bps: u32,
    ) -> Result<Self, i32> {
        Err(NOT_IMPLEMENTED)
    }

    pub fn leading_frames(&self) -> u32 {
        match self.0 {}
    }

    pub fn encode(&mut self, _pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        match self.0 {}
    }

    pub fn reset(&mut self) {
        match self.0 {}
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn new_reports_not_implemented_until_media_foundation_lands() {
        assert!(super::AacEncoder::new(48_000, 48_000, 2, 1024, 128_000).is_err());
    }
}
