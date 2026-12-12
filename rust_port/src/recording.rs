//! Back-pressure policy for the H.264 → MOV → SD recording pipeline.
//!
//! The stock camera can continue accepting encoded video after an SD card has
//! fallen behind.  That eventually loses a whole clip or leaves an all-zero MOV.
//! This module owns the decision boundary: it never silently grows an unbounded
//! queue, drops only disposable inter-frames, and requests a clean stop before the
//! muxer metadata can be lost.  The hardware-specific DMA and FAT adapters will
//! report writes through [`Recorder::acknowledge_write`].

use crate::cfgloader::{recommended_bitrate_limit, StorageClass};

/// A conservative queue delay. It absorbs ordinary FAT allocation latency without
/// concealing a sustained card-speed failure.
pub const DEFAULT_MAX_QUEUE_MS: u32 = 750;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordingConfig {
    pub bitrate_mbit: u32,
    pub storage: StorageClass,
    pub max_queue_ms: u32,
}

impl RecordingConfig {
    pub fn new(bitrate_mbit: u32, storage: StorageClass) -> Self {
        Self {
            bitrate_mbit,
            storage,
            max_queue_ms: DEFAULT_MAX_QUEUE_MS,
        }
    }

    /// Average payload bytes emitted each millisecond at the requested bitrate.
    pub fn bytes_per_ms(&self) -> u32 {
        // Mbit/s -> bytes/ms: 1_000_000 / 8 / 1_000 = 125.
        self.bitrate_mbit.saturating_mul(125)
    }

    pub fn queue_limit_bytes(&self) -> u32 {
        self.bytes_per_ms().saturating_mul(self.max_queue_ms.max(1))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    UnsafeBitrate {
        requested_mbit: u32,
        recommended_mbit: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecorderState {
    Idle,
    Recording,
    /// No more frames are accepted; outstanding bytes must reach the card before
    /// the MOV index is finalised.
    Draining,
    Finalized,
    Fault,
}

/// How the producer should handle the current encoded frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameAction {
    /// Enqueue the complete encoded access unit.
    Write,
    /// Discard one non-key frame to preserve decodability of the clip.
    DropInterFrame,
    /// Stop the encoder and drain the queue before finalising MOV metadata.
    StopCleanly,
    /// The recorder is already stopped or faulted.
    Reject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordingStats {
    pub queued_bytes: u32,
    pub accepted_bytes: u64,
    pub committed_bytes: u64,
    pub dropped_inter_frames: u32,
}

/// Bounded recording controller. It owns no frame memory; the platform gives DMA
/// buffers to the SD writer only after [`FrameAction::Write`] is returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recorder {
    config: RecordingConfig,
    state: RecorderState,
    stats: RecordingStats,
}

impl Recorder {
    /// Reject a bitrate that is unsafe for the declared card class. A caller may
    /// offer an explicit expert override; that decision must not be implicit.
    pub fn start(config: RecordingConfig) -> Result<Self, StartError> {
        let recommended = recommended_bitrate_limit(config.storage);
        if config.bitrate_mbit > recommended {
            return Err(StartError::UnsafeBitrate {
                requested_mbit: config.bitrate_mbit,
                recommended_mbit: recommended,
            });
        }
        Ok(Self::start_unchecked(config))
    }

    /// Start after the UI has shown and accepted the card-speed warning.
    pub fn start_unchecked(config: RecordingConfig) -> Self {
        Self {
            config,
            state: RecorderState::Recording,
            stats: RecordingStats {
                queued_bytes: 0,
                accepted_bytes: 0,
                committed_bytes: 0,
                dropped_inter_frames: 0,
            },
        }
    }

    pub fn state(&self) -> RecorderState {
        self.state
    }

    pub fn stats(&self) -> RecordingStats {
        self.stats
    }

    /// Admit one H.264 access unit. `keyframe` must be true for IDR frames; never
    /// dropping them keeps every written part of the MOV independently decodable.
    pub fn push_frame(&mut self, bytes: u32, keyframe: bool) -> FrameAction {
        if self.state != RecorderState::Recording {
            return FrameAction::Reject;
        }
        let pending = self.stats.queued_bytes.saturating_add(bytes);
        let limit = self.config.queue_limit_bytes();
        if pending <= limit {
            self.stats.queued_bytes = pending;
            self.stats.accepted_bytes = self.stats.accepted_bytes.saturating_add(bytes as u64);
            return FrameAction::Write;
        }
        if !keyframe {
            self.stats.dropped_inter_frames = self.stats.dropped_inter_frames.saturating_add(1);
            return FrameAction::DropInterFrame;
        }
        self.state = RecorderState::Draining;
        FrameAction::StopCleanly
    }

    /// Report bytes durably accepted by the SD writer. Excess acknowledgements are
    /// a platform error: transition to Fault rather than underflowing accounting.
    pub fn acknowledge_write(&mut self, bytes: u32) {
        if !matches!(
            self.state,
            RecorderState::Recording | RecorderState::Draining
        ) {
            return;
        }
        if bytes > self.stats.queued_bytes {
            self.state = RecorderState::Fault;
            return;
        }
        self.stats.queued_bytes -= bytes;
        self.stats.committed_bytes = self.stats.committed_bytes.saturating_add(bytes as u64);
    }

    /// User-requested stop. The muxer may finalise only after `ready_to_finalize`.
    pub fn request_stop(&mut self) {
        if self.state == RecorderState::Recording {
            self.state = RecorderState::Draining;
        }
    }

    pub fn ready_to_finalize(&self) -> bool {
        self.state == RecorderState::Draining && self.stats.queued_bytes == 0
    }

    pub fn mark_finalized(&mut self, success: bool) {
        if self.ready_to_finalize() {
            self.state = if success {
                RecorderState::Finalized
            } else {
                RecorderState::Fault
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_card_requires_explicit_override_for_high_bitrate() {
        let err = Recorder::start(RecordingConfig::new(90, StorageClass::Unknown)).unwrap_err();
        assert_eq!(
            err,
            StartError::UnsafeBitrate {
                requested_mbit: 90,
                recommended_mbit: 30
            }
        );
        assert_eq!(
            Recorder::start_unchecked(RecordingConfig::new(90, StorageClass::Unknown)).state(),
            RecorderState::Recording
        );
    }

    #[test]
    fn ordinary_write_drains_and_finalizes() {
        let mut r = Recorder::start(RecordingConfig::new(40, StorageClass::U3V30)).unwrap();
        assert_eq!(r.push_frame(80_000, true), FrameAction::Write);
        r.acknowledge_write(80_000);
        r.request_stop();
        assert!(r.ready_to_finalize());
        r.mark_finalized(true);
        assert_eq!(r.state(), RecorderState::Finalized);
        assert_eq!(r.stats().committed_bytes, 80_000);
    }

    #[test]
    fn backpressure_drops_only_inter_frames_then_stops_at_idr() {
        let mut cfg = RecordingConfig::new(30, StorageClass::Class10);
        cfg.max_queue_ms = 10; // 37_500 B for a compact host test.
        let mut r = Recorder::start(cfg).unwrap();
        assert_eq!(r.push_frame(30_000, true), FrameAction::Write);
        assert_eq!(r.push_frame(10_000, false), FrameAction::DropInterFrame);
        assert_eq!(r.stats().dropped_inter_frames, 1);
        assert_eq!(r.push_frame(10_000, true), FrameAction::StopCleanly);
        assert_eq!(r.state(), RecorderState::Draining);
        r.acknowledge_write(30_000);
        assert!(r.ready_to_finalize());
    }

    #[test]
    fn impossible_completion_is_a_fault() {
        let mut r = Recorder::start(RecordingConfig::new(30, StorageClass::Class10)).unwrap();
        r.push_frame(100, true);
        r.acknowledge_write(101);
        assert_eq!(r.state(), RecorderState::Fault);
    }
}
