//! Glue between the portable Rust camera logic and board-specific drivers.
//!
//! This is the replacement firmware's narrow hardware boundary.  All unsafe MMIO,
//! ThreadX replacement, DMA completion and vendor codec calls remain below this
//! trait; configuration, recording lifetime and error handling remain testable.

use crate::camera::{Camera, CameraError, CameraState};
use crate::cfgloader::{StorageClass, VideoMode};
use crate::recording::FrameAction;

pub trait BoardRuntime {
    type Error;

    /// Reconfigure sensor + CDSP + H.264 for a preview mode.
    fn apply_video_mode(
        &mut self,
        mode: VideoMode,
        iso_cap: Option<u16>,
    ) -> Result<(), Self::Error>;
    fn start_encoder(&mut self) -> Result<(), Self::Error>;
    fn stop_encoder(&mut self) -> Result<(), Self::Error>;
    /// The DMA/FAT adapter owns the payload after this returns successfully.
    fn submit_video(&mut self, encoded: &[u8]) -> Result<(), Self::Error>;
    /// Write the MOV index/trailer only after all submitted payload is committed.
    fn finalize_movie(&mut self) -> Result<(), Self::Error>;
    fn abort_movie(&mut self);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeError<E> {
    Camera(CameraError),
    Board(E),
}

/// Owns one camera application and the concrete board driver that serves it.
pub struct Runtime<B, const N: usize> {
    board: B,
    camera: Camera<N>,
}

impl<B: BoardRuntime, const N: usize> Runtime<B, N> {
    pub fn new(board: B, modes: [VideoMode; N], storage: StorageClass) -> Self {
        Self {
            board,
            camera: Camera::new(modes, storage),
        }
    }

    pub fn camera(&self) -> &Camera<N> {
        &self.camera
    }
    pub fn board(&self) -> &B {
        &self.board
    }
    pub fn board_mut(&mut self) -> &mut B {
        &mut self.board
    }

    pub fn configure(&mut self, config: &[u8]) -> Result<(), RuntimeError<B::Error>> {
        self.camera
            .load_config(config)
            .map_err(RuntimeError::Camera)?;
        self.apply_selected_mode()
    }

    pub fn select_mode(&mut self, index: usize) -> Result<(), RuntimeError<B::Error>> {
        self.camera
            .select_mode(index)
            .map_err(RuntimeError::Camera)?;
        self.apply_selected_mode()
    }

    fn apply_selected_mode(&mut self) -> Result<(), RuntimeError<B::Error>> {
        self.board
            .apply_video_mode(
                self.camera.selected_mode(),
                self.camera.iso_cap_for_selected_mode(),
            )
            .map_err(RuntimeError::Board)
    }

    pub fn start_recording(
        &mut self,
        override_card_warning: bool,
    ) -> Result<(), RuntimeError<B::Error>> {
        if override_card_warning {
            self.camera.start_recording_override()
        } else {
            self.camera.start_recording()
        }
        .map_err(RuntimeError::Camera)?;
        if let Err(error) = self.board.start_encoder() {
            // The application must not stay in Recording when the hardware failed.
            self.board.abort_movie();
            self.camera.cancel_start();
            return Err(RuntimeError::Board(error));
        }
        Ok(())
    }

    /// Called by the codec completion path for one complete H.264 access unit.
    pub fn on_encoded_video(
        &mut self,
        encoded: &[u8],
        keyframe: bool,
    ) -> Result<FrameAction, RuntimeError<B::Error>> {
        let action = self
            .camera
            .on_encoded_frame(encoded.len() as u32, keyframe)
            .map_err(RuntimeError::Camera)?;
        match action {
            FrameAction::Write => self
                .board
                .submit_video(encoded)
                .map_err(RuntimeError::Board)?,
            FrameAction::StopCleanly => self.board.stop_encoder().map_err(RuntimeError::Board)?,
            FrameAction::DropInterFrame | FrameAction::Reject => {}
        }
        Ok(action)
    }

    /// Called from SD/FAT completion, with bytes known to be durable.
    pub fn on_storage_commit(&mut self, bytes: u32) -> Result<(), RuntimeError<B::Error>> {
        if self
            .camera
            .on_storage_commit(bytes)
            .map_err(RuntimeError::Camera)?
        {
            self.complete_movie()?;
        }
        Ok(())
    }

    pub fn stop_recording(&mut self) -> Result<(), RuntimeError<B::Error>> {
        let ready = self.camera.request_stop().map_err(RuntimeError::Camera)?;
        self.board.stop_encoder().map_err(RuntimeError::Board)?;
        if ready {
            self.complete_movie()?;
        }
        Ok(())
    }

    fn complete_movie(&mut self) -> Result<(), RuntimeError<B::Error>> {
        match self.board.finalize_movie() {
            Ok(()) => self.camera.finish_file(true).map_err(RuntimeError::Camera),
            Err(error) => {
                self.board.abort_movie();
                let _ = self.camera.finish_file(false);
                Err(RuntimeError::Board(error))
            }
        }
    }

    pub fn state(&self) -> CameraState {
        self.camera.state()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockBoard {
        calls: [u8; 8],
        len: usize,
        submitted: usize,
    }
    impl MockBoard {
        fn call(&mut self, id: u8) {
            self.calls[self.len] = id;
            self.len += 1;
        }
        fn calls(&self) -> &[u8] {
            &self.calls[..self.len]
        }
    }
    impl BoardRuntime for MockBoard {
        type Error = ();
        fn apply_video_mode(&mut self, _: VideoMode, _: Option<u16>) -> Result<(), ()> {
            self.call(1);
            Ok(())
        }
        fn start_encoder(&mut self) -> Result<(), ()> {
            self.call(2);
            Ok(())
        }
        fn stop_encoder(&mut self) -> Result<(), ()> {
            self.call(3);
            Ok(())
        }
        fn submit_video(&mut self, encoded: &[u8]) -> Result<(), ()> {
            self.call(4);
            self.submitted += encoded.len();
            Ok(())
        }
        fn finalize_movie(&mut self) -> Result<(), ()> {
            self.call(5);
            Ok(())
        }
        fn abort_movie(&mut self) {
            self.call(6);
        }
    }
    fn modes() -> [VideoMode; 1] {
        [VideoMode {
            width: 1920,
            height: 1080,
            fps: 30,
            bitrate_mbit: 30,
        }]
    }

    #[test]
    fn runtime_orders_configuration_recording_flush_and_finalization() {
        let mut r = Runtime::new(MockBoard::default(), modes(), StorageClass::Class10);
        r.configure(b"mode=1920,30,30,0,800\n").unwrap();
        r.start_recording(false).unwrap();
        assert_eq!(r.on_encoded_video(&[1; 100], true), Ok(FrameAction::Write));
        r.stop_recording().unwrap();
        r.on_storage_commit(100).unwrap();
        assert_eq!(r.state(), CameraState::Preview);
        assert_eq!(r.board().submitted, 100);
        assert_eq!(r.board().calls(), &[1, 2, 4, 3, 5]);
    }
}
