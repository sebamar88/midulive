//! Codificador AAC-LC (AudioToolbox `AudioConverter`).

use objc2_audio_toolbox::{
    AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterGetProperty, AudioConverterNew,
    AudioConverterPrimeInfo, AudioConverterRef, AudioConverterReset, AudioConverterSetProperty,
    kAudioConverterEncodeBitRate, kAudioConverterPrimeInfo,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioStreamPacketDescription, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsPacked, kAudioFormatLinearPCM, kAudioFormatMPEG4AAC,
};
use std::ffi::c_void;
use std::ptr::NonNull;

/// Codifica bloques de PCM float32 intercalado en paquetes AAC-LC crudos.
pub struct AacEncoder {
    converter: NonNull<c_void>,
    channels: u32,
    frames_per_packet: u32,
    out: Vec<u8>,
    /// Copias propias de los dos últimos bloques de entrada (se alternan): el
    /// conversor puede seguir leyendo un bloque hasta que vuelve a pedir datos,
    /// que puede ser ya en la siguiente llamada a `encode`.
    input: [Vec<f32>; 2],
    next_input: usize,
    leading_frames: u32,
}

// SAFETY: el conversor no está ligado a un hilo y todos los usos pasan por
// `&mut self` (nunca se usa desde dos hilos a la vez).
unsafe impl Send for AacEncoder {}

/// Código propio ('midu') con el que la entrada indica que no hay más datos.
const NO_MORE_DATA: i32 = 0x6D69_6475;

struct InputState {
    data: *const f32,
    frames: u32,
    channels: u32,
    consumed: bool,
}

unsafe extern "C-unwind" fn input_proc(
    _converter: AudioConverterRef,
    io_packets: NonNull<u32>,
    io_data: NonNull<AudioBufferList>,
    _out_desc: *mut *mut AudioStreamPacketDescription,
    user: *mut c_void,
) -> i32 {
    crate::from_system_or(-50, || {
        // SAFETY: `user` es el `InputState` de `encode`, vivo durante toda la
        // llamada a FillComplexBuffer; `io_packets` e `io_data` son válidos y con
        // al menos un buffer, como garantiza AudioConverter.
        unsafe {
            let state = &mut *(user as *mut InputState);
            let list = &mut *io_data.as_ptr();
            if state.consumed {
                *io_packets.as_ptr() = 0;
                list.mBuffers[0].mData = std::ptr::null_mut();
                list.mBuffers[0].mDataByteSize = 0;
                return NO_MORE_DATA;
            }
            state.consumed = true;
            *io_packets.as_ptr() = state.frames;
            list.mNumberBuffers = 1;
            list.mBuffers[0].mNumberChannels = state.channels;
            list.mBuffers[0].mData = state.data as *mut c_void;
            list.mBuffers[0].mDataByteSize = state.frames.saturating_mul(state.channels).saturating_mul(4);
            0
        }
    })
}

impl AacEncoder {
    /// `frames_per_packet` es el tamaño de bloque de `encode` (1024 en AAC-LC).
    /// Si `output_rate` no es `sample_rate`, AudioToolbox convierte la frecuencia.
    pub fn new(
        sample_rate: u32,
        output_rate: u32,
        channels: u32,
        frames_per_packet: u32,
        bitrate_bps: u32,
    ) -> Result<Self, i32> {
        if !(8_000..=384_000).contains(&sample_rate)
            || !(8_000..=96_000).contains(&output_rate)
            || !(1..=8).contains(&channels)
            || !(1..=4096).contains(&frames_per_packet)
        {
            return Err(-50); // paramErr
        }
        let bytes_per_frame = channels * 4;
        let mut input = AudioStreamBasicDescription {
            mSampleRate: sample_rate as f64,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: bytes_per_frame,
            mFramesPerPacket: 1,
            mBytesPerFrame: bytes_per_frame,
            mChannelsPerFrame: channels,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let mut output = AudioStreamBasicDescription {
            mSampleRate: output_rate as f64,
            mFormatID: kAudioFormatMPEG4AAC,
            mFormatFlags: 2, // kMPEG4Object_AAC_LC
            mBytesPerPacket: 0,
            mFramesPerPacket: frames_per_packet,
            mBytesPerFrame: 0,
            mChannelsPerFrame: channels,
            mBitsPerChannel: 0,
            mReserved: 0,
        };
        let mut converter: AudioConverterRef = std::ptr::null_mut();
        // SAFETY: descripciones y salida son variables locales válidas.
        let status =
            unsafe { AudioConverterNew(NonNull::from(&mut input), NonNull::from(&mut output), NonNull::from(&mut converter)) };
        let converter = match NonNull::new(converter.cast::<c_void>()) {
            Some(converter) if status == 0 => converter,
            _ => return Err(if status != 0 { status } else { -50 }),
        };
        let mut bitrate = bitrate_bps;
        // SAFETY: conversor válido; la propiedad es un UInt32 de 4 bytes.
        let br_status = unsafe {
            AudioConverterSetProperty(converter.as_ptr().cast(), kAudioConverterEncodeBitRate, 4, NonNull::from(&mut bitrate).cast())
        };
        if br_status != 0 {
            log::warn!("AAC: no se pudo fijar el bitrate de {bitrate_bps} bps (código {br_status})");
        }
        let mut prime = AudioConverterPrimeInfo { leadingFrames: 0, trailingFrames: 0 };
        let mut size = size_of::<AudioConverterPrimeInfo>() as u32;
        // SAFETY: conversor válido; `prime` tiene el tamaño indicado en `size`.
        let rc = unsafe {
            AudioConverterGetProperty(
                converter.as_ptr().cast(),
                kAudioConverterPrimeInfo,
                NonNull::from(&mut size),
                NonNull::from(&mut prime).cast(),
            )
        };
        let leading_frames = if rc == 0 { prime.leadingFrames } else { 0 };
        let samples = (frames_per_packet * channels) as usize;
        Ok(Self {
            converter,
            channels,
            frames_per_packet,
            out: vec![0u8; 8192],
            input: [vec![0.0; samples], vec![0.0; samples]],
            next_input: 0,
            leading_frames,
        })
    }

    /// Frames de retardo del codificador.
    pub fn leading_frames(&self) -> u32 {
        self.leading_frames
    }

    /// Codifica exactamente un bloque (`frames_per_packet` frames intercalados).
    /// Devuelve el paquete AAC crudo, o `None` si el codificador aún lo retiene.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
        let samples = (self.frames_per_packet as usize).saturating_mul(self.channels as usize);
        if pcm.len() != samples {
            return Err(-50); // paramErr
        }
        let input = &mut self.input[self.next_input];
        self.next_input ^= 1;
        input.copy_from_slice(pcm);
        let mut state =
            InputState { data: input.as_ptr(), frames: self.frames_per_packet, channels: self.channels, consumed: false };
        let mut packets: u32 = 1;
        let mut desc = AudioStreamPacketDescription { mStartOffset: 0, mVariableFramesInPacket: 0, mDataByteSize: 0 };
        let mut list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: self.channels,
                mDataByteSize: self.out.len() as u32,
                mData: self.out.as_mut_ptr() as *mut c_void,
            }],
        };
        // SAFETY: `state` apunta a una copia propia del bloque (con los frames
        // que declara) que no se toca hasta dos llamadas después, y vive toda la
        // llamada; `list` apunta a `self.out` con su tamaño real y `desc` tiene
        // sitio para 1 paquete (`packets == 1`).
        let status = unsafe {
            AudioConverterFillComplexBuffer(
                self.converter.as_ptr().cast(),
                Some(input_proc),
                (&raw mut state).cast(),
                NonNull::from(&mut packets),
                NonNull::from(&mut list),
                &mut desc,
            )
        };
        if status != 0 && status != NO_MORE_DATA {
            return Err(status);
        }
        let raw_len = if desc.mDataByteSize > 0 { desc.mDataByteSize } else { list.mBuffers[0].mDataByteSize };
        let start = (desc.mStartOffset.max(0) as usize).min(self.out.len());
        let end = start.saturating_add(raw_len as usize).min(self.out.len());
        Ok((packets > 0 && end > start).then(|| &self.out[start..end]))
    }

    /// Descarta lo que retiene el codificador (tras una discontinuidad).
    pub fn reset(&mut self) {
        // SAFETY: conversor válido.
        unsafe { AudioConverterReset(self.converter.as_ptr().cast()) };
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        // SAFETY: conversor propio, que se libera una vez.
        unsafe { AudioConverterDispose(self.converter.as_ptr().cast()) };
    }
}
