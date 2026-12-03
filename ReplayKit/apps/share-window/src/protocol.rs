// shared memory layout matching protocol/share_protocol.hpp byte-for-byte
use std::sync::atomic::{AtomicU32, AtomicU64};

// the bytes RKSW in memory
pub const MAGIC: u32 = 0x5753_4B52;
pub const AUDIO_SLOTS: usize = 4;
pub const AUDIO_MAX_CHANNELS: usize = 8;
// half a second at 48 khz, the most the window ever holds back
pub const AUDIO_RING_FRAMES: usize = 24_000;
pub const DEVICE_ID_CHARS: usize = 512;

pub const PRODUCER_NONE: u32 = 0;
pub const PRODUCER_LIVE: u32 = 1;
#[allow(dead_code)]
pub const PRODUCER_CLOSING: u32 = 2;

#[repr(C)]
pub struct AudioSlot {
    pub generation: AtomicU32,
    pub active: AtomicU32,
    pub sample_rate: AtomicU32,
    pub channels: AtomicU32,
    pub written_frames: AtomicU64,
    pub ring: [f32; AUDIO_RING_FRAMES * AUDIO_MAX_CHANNELS],
}

#[repr(C)]
pub struct SharedState {
    // written once by the window before anything else
    pub magic: u32,
    pub protocol: u32,
    pub size: u32,
    pub window_pid: u32,
    pub window_hwnd: u64,

    // the texture, published like a seqlock: odd while the window rebuilds it
    pub texture_seq: AtomicU32,
    pub texture_handle: u32,
    pub texture_width: u32,
    pub texture_height: u32,
    pub texture_format: u32,
    pub window_adapter_luid: u64,

    // written by the plugin that claimed the state
    pub producer_pid: AtomicU32,
    pub producer_state: AtomicU32,
    pub producer_adapter_luid: AtomicU64,
    pub want_width: AtomicU32,
    pub want_height: AtomicU32,
    pub frames_written: AtomicU64,
    pub frame_texture_seq: AtomicU32,
    pub rejected_texture_seq: AtomicU32,

    // the device obs monitors to, the same seqlock way as the texture
    pub device_seq: AtomicU32,
    pub monitor_device_id: [u16; DEVICE_ID_CHARS],

    pub audio: [AudioSlot; AUDIO_SLOTS],
}

pub fn adapter_luid_value(low: u32, high: i32) -> u64 {
    ((high as u32 as u64) << 32) | (low as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn layout_matches_cpp_share_protocol_hpp() {
        assert_eq!(align_of::<AudioSlot>(), 8);
        assert_eq!(offset_of!(AudioSlot, generation), 0);
        assert_eq!(offset_of!(AudioSlot, active), 4);
        assert_eq!(offset_of!(AudioSlot, sample_rate), 8);
        assert_eq!(offset_of!(AudioSlot, channels), 12);
        assert_eq!(offset_of!(AudioSlot, written_frames), 16);
        assert_eq!(offset_of!(AudioSlot, ring), 24);
        assert_eq!(size_of::<AudioSlot>(), 768_024);

        assert_eq!(align_of::<SharedState>(), 8);
        assert_eq!(offset_of!(SharedState, magic), 0);
        assert_eq!(offset_of!(SharedState, protocol), 4);
        assert_eq!(offset_of!(SharedState, size), 8);
        assert_eq!(offset_of!(SharedState, window_pid), 12);
        assert_eq!(offset_of!(SharedState, window_hwnd), 16);
        assert_eq!(offset_of!(SharedState, texture_seq), 24);
        assert_eq!(offset_of!(SharedState, texture_handle), 28);
        assert_eq!(offset_of!(SharedState, texture_width), 32);
        assert_eq!(offset_of!(SharedState, texture_height), 36);
        assert_eq!(offset_of!(SharedState, texture_format), 40);
        assert_eq!(offset_of!(SharedState, window_adapter_luid), 48);
        assert_eq!(offset_of!(SharedState, producer_pid), 56);
        assert_eq!(offset_of!(SharedState, producer_state), 60);
        assert_eq!(offset_of!(SharedState, producer_adapter_luid), 64);
        assert_eq!(offset_of!(SharedState, want_width), 72);
        assert_eq!(offset_of!(SharedState, want_height), 76);
        assert_eq!(offset_of!(SharedState, frames_written), 80);
        assert_eq!(offset_of!(SharedState, frame_texture_seq), 88);
        assert_eq!(offset_of!(SharedState, rejected_texture_seq), 92);
        assert_eq!(offset_of!(SharedState, device_seq), 96);
        assert_eq!(offset_of!(SharedState, monitor_device_id), 100);
        assert_eq!(offset_of!(SharedState, audio), 1128);
        assert_eq!(size_of::<SharedState>(), 3_073_224);
    }
}
