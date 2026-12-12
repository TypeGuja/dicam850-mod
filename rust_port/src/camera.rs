//! High-level camera state machine for the Rust firmware.
//!
//! This layer intentionally has no MMIO addresses. Board code supplies sensor, CDSP,
//! encoder, filesystem, display and button adapters below it; the application logic
//! stays host-testable and makes every transition explicit.

use crate::cfgloader::{parse_config, IsoCap, StorageClass, VideoMode, MAX_ISO_CAPS};
use crate::recording::{FrameAction, Recorder, RecorderState, StartError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CameraState {
    Preview,
    Recording,
    Draining,
    Fault,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CameraError {
    BadMode,
    AlreadyRecording,
    NotRecording,
    StorageUnsafe {
        requested_mbit: u32,
        recommended_mbit: u32,
    },
}

/// Application-owned camera state. `N` is the board's fixed video mode count;
/// DiCam 850 has ten public recording slots in the current firmware.
pub struct Camera<const N: usize> {
    stock_modes: [VideoMode; N],
    modes: [VideoMode; N],
    iso_caps: [Option<IsoCap>; MAX_ISO_CAPS],
    selected_mode: usize,
    storage: StorageClass,
    state: CameraState,
    recorder: Option<Recorder>,
}

impl<const N: usize> Camera<N> {
    pub fn new(stock_modes: [VideoMode; N], storage: StorageClass) -> Self {
        Self {
            modes: stock_modes,
            stock_modes,
            iso_caps: [None; MAX_ISO_CAPS],
            selected_mode: 0,
            storage,
            state: CameraState::Preview,
            recorder: None,
        }
    }

    pub fn state(&self) -> CameraState {
        self.state
    }

    pub fn modes(&self) -> &[VideoMode; N] {
        &self.modes
    }

    pub fn selected_mode(&self) -> VideoMode {
        self.modes[self.selected_mode]
    }

    pub fn iso_cap_for_selected_mode(&self) -> Option<u16> {
        let fps = self.selected_mode().fps;
        self.iso_caps
            .iter()
            .flatten()
            .find(|cap| cap.fps == fps)
            .map(|cap| cap.iso)
    }

    /// Configuration is transactional from the application's perspective: reset to
    /// stock first, then apply the whole file. Removing a directive therefore takes
    /// effect on the next preview entry instead of leaving stale RAM-table edits.
    pub fn load_config(&mut self, bytes: &[u8]) -> Result<(), CameraError> {
        if self.state != CameraState::Preview {
            return Err(CameraError::AlreadyRecording);
        }
        self.modes = self.stock_modes;
        self.iso_caps = parse_config(bytes).apply_to_modes(&mut self.modes);
        Ok(())
    }

    pub fn select_mode(&mut self, index: usize) -> Result<(), CameraError> {
        if self.state != CameraState::Preview {
            return Err(CameraError::AlreadyRecording);
        }
        if index >= N {
            return Err(CameraError::BadMode);
        }
        self.selected_mode = index;
        Ok(())
    }

    /// Start a recording after checking card class against the selected bitrate.
    pub fn start_recording(&mut self) -> Result<(), CameraError> {
        if self.state != CameraState::Preview {
            return Err(CameraError::AlreadyRecording);
        }
        let mode = self.selected_mode();
        match Recorder::start(crate::recording::RecordingConfig::new(
            mode.bitrate_mbit,
            self.storage,
        )) {
            Ok(recorder) => {
                self.recorder = Some(recorder);
                self.state = CameraState::Recording;
                Ok(())
            }
            Err(StartError::UnsafeBitrate {
                requested_mbit,
                recommended_mbit,
            }) => Err(CameraError::StorageUnsafe {
                requested_mbit,
                recommended_mbit,
            }),
        }
    }

    /// Begin despite a card-speed warning after the UI has received explicit user
    /// confirmation. Normal start never takes this route automatically.
    pub fn start_recording_override(&mut self) -> Result<(), CameraError> {
        if self.state != CameraState::Preview {
            return Err(CameraError::AlreadyRecording);
        }
        let mode = self.selected_mode();
        self.recorder = Some(Recorder::start_unchecked(
            crate::recording::RecordingConfig::new(mode.bitrate_mbit, self.storage),
        ));
        self.state = CameraState::Recording;
        Ok(())
    }

    /// Undo a start attempt when the board refuses to start its encoder. No payload
    /// was submitted at this point, so returning to preview is safe.
    pub fn cancel_start(&mut self) {
        if self.state == CameraState::Recording {
            self.recorder = None;
            self.state = CameraState::Preview;
        }
    }

    pub fn on_encoded_frame(
        &mut self,
        bytes: u32,
        keyframe: bool,
    ) -> Result<FrameAction, CameraError> {
        let recorder = self.recorder.as_mut().ok_or(CameraError::NotRecording)?;
        let action = recorder.push_frame(bytes, keyframe);
        if action == FrameAction::StopCleanly {
            self.state = CameraState::Draining;
        }
        Ok(action)
    }

    pub fn on_storage_commit(&mut self, bytes: u32) -> Result<bool, CameraError> {
        let recorder = self.recorder.as_mut().ok_or(CameraError::NotRecording)?;
        recorder.acknowledge_write(bytes);
        if recorder.state() == RecorderState::Fault {
            self.state = CameraState::Fault;
        }
        Ok(recorder.ready_to_finalize())
    }

    pub fn request_stop(&mut self) -> Result<bool, CameraError> {
        let recorder = self.recorder.as_mut().ok_or(CameraError::NotRecording)?;
        recorder.request_stop();
        self.state = CameraState::Draining;
        Ok(recorder.ready_to_finalize())
    }

    /// Called only after the MOV writer has written its index/trailer.
    pub fn finish_file(&mut self, success: bool) -> Result<(), CameraError> {
        let recorder = self.recorder.as_mut().ok_or(CameraError::NotRecording)?;
        recorder.mark_finalized(success);
        self.state = match recorder.state() {
            RecorderState::Finalized => CameraState::Preview,
            RecorderState::Fault => CameraState::Fault,
            _ => CameraState::Draining,
        };
        if self.state == CameraState::Preview {
            self.recorder = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modes() -> [VideoMode; 2] {
        [
            VideoMode {
                width: 3840,
                height: 2160,
                fps: 30,
                bitrate_mbit: 60,
            },
            VideoMode {
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_mbit: 40,
            },
        ]
    }

    #[test]
    fn config_resets_stale_changes_and_shares_iso_by_fps() {
        let mut camera = Camera::new(modes(), StorageClass::V90);
        camera.load_config(b"mode=3840,30,90,235,800\n").unwrap();
        assert_eq!(camera.modes()[0].height, 1632);
        assert_eq!(camera.iso_cap_for_selected_mode(), Some(800));
        camera.load_config(b"mode=1920,60,40,0\n").unwrap();
        assert_eq!(camera.modes()[0], modes()[0]);
        assert_eq!(camera.iso_cap_for_selected_mode(), None);
    }

    #[test]
    fn unsafe_card_blocks_start_until_explicit_override() {
        let mut camera = Camera::new(modes(), StorageClass::Class10);
        assert_eq!(
            camera.start_recording(),
            Err(CameraError::StorageUnsafe {
                requested_mbit: 60,
                recommended_mbit: 30
            })
        );
        camera.start_recording_override().unwrap();
        assert_eq!(camera.state(), CameraState::Recording);
    }

    #[test]
    fn clean_stop_waits_for_storage_and_mov_trailer() {
        let mut camera = Camera::new(modes(), StorageClass::V90);
        camera.start_recording().unwrap();
        assert_eq!(camera.on_encoded_frame(1000, true), Ok(FrameAction::Write));
        assert_eq!(camera.request_stop(), Ok(false));
        assert_eq!(camera.on_storage_commit(1000), Ok(true));
        camera.finish_file(true).unwrap();
        assert_eq!(camera.state(), CameraState::Preview);
    }
}
