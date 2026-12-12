//! Strict, allocation-free parser for `DICAM.CFG` and its recording policy.
//!
//! This is deliberately independent from firmware addresses and file-system calls.
//! The current injected hook, and the replacement Rust firmware, can both feed it a
//! byte slice and apply the resulting settings to their own mode table. Keeping the
//! policy here makes malformed SD-card input harmless and host-testable.

/// Maximum number of recognised recording-mode directives kept from one config.
pub const MAX_MODE_OVERRIDES: usize = 10;
/// DiCam 850 exposes four relevant video frame rates: 30, 60, 120 and 240 fps.
pub const MAX_ISO_CAPS: usize = 4;
pub const MIN_BITRATE_MBIT: u32 = 10;
pub const MAX_BITRATE_MBIT: u32 = 160;
pub const MIN_ISO: u32 = 100;
pub const MAX_ISO: u32 = 6400;

/// A mutable video-mode entry. The adapter for stock firmware maps its live table
/// to this representation; the Rust replacement owns the entries directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoMode {
    pub width: u16,
    pub height: u16,
    pub fps: u16,
    pub bitrate_mbit: u32,
}

/// One accepted `mode=WIDTH,FPS,BITRATE,CROP[,MAXISO]` directive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeOverride {
    pub width: u16,
    pub fps: u16,
    /// Zero preserves the firmware's current bitrate.
    pub bitrate_mbit: u32,
    /// Zero preserves height. 100..299 means aspect ×100, >=300 means height.
    pub crop: u32,
    pub max_iso: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IsoCap {
    pub fps: u16,
    pub iso: u16,
}

/// Parsed config. Invalid lines are ignored so one typo cannot prevent recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeConfig {
    modes: [Option<ModeOverride>; MAX_MODE_OVERRIDES],
    mode_count: usize,
}

impl RuntimeConfig {
    pub const fn empty() -> Self {
        Self {
            modes: [None; MAX_MODE_OVERRIDES],
            mode_count: 0,
        }
    }

    pub fn mode_overrides(&self) -> &[Option<ModeOverride>; MAX_MODE_OVERRIDES] {
        &self.modes
    }

    /// Apply only directives that identify an actual camera mode. This prevents a
    /// typo such as `mode=9999,...,800` from setting an unrelated FPS ISO cap.
    /// Later lines win for both mode values and the shared per-FPS ISO cap.
    pub fn apply_to_modes(&self, modes: &mut [VideoMode]) -> [Option<IsoCap>; MAX_ISO_CAPS] {
        let mut caps = [None; MAX_ISO_CAPS];
        let mut i = 0;
        while i < self.mode_count {
            let Some(directive) = self.modes[i] else {
                break;
            };
            if let Some(mode) = modes
                .iter_mut()
                .find(|m| m.width == directive.width && m.fps == directive.fps)
            {
                if (MIN_BITRATE_MBIT..=MAX_BITRATE_MBIT).contains(&directive.bitrate_mbit) {
                    mode.bitrate_mbit = directive.bitrate_mbit;
                }
                if let Some(height) = crop_height(mode.width, mode.height, directive.crop) {
                    mode.height = height;
                }
                if let Some(iso) = directive.max_iso {
                    upsert_cap(
                        &mut caps,
                        IsoCap {
                            fps: directive.fps,
                            iso,
                        },
                    );
                }
            }
            i += 1;
        }
        caps
    }
}

/// Parse a file up to 8192 bytes. Lines must begin exactly with `mode=`;
/// `motion=`, leading whitespace, and text containing digits do not count.
pub fn parse_config(input: &[u8]) -> RuntimeConfig {
    const MAX_CFG_BYTES: usize = 8192;
    let mut out = RuntimeConfig::empty();
    let input = &input[..input.len().min(MAX_CFG_BYTES)];
    for raw_line in input.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if let Some(entry) = parse_line(line) {
            if out.mode_count < MAX_MODE_OVERRIDES {
                out.modes[out.mode_count] = Some(entry);
                out.mode_count += 1;
            }
        }
    }
    out
}

fn parse_line(line: &[u8]) -> Option<ModeOverride> {
    let line = line.split(|&b| b == b'#').next()?;
    let values = line.strip_prefix(b"mode=")?;
    let mut fields = [0u32; 5];
    let mut count = 0usize;
    for field in values.split(|&b| b == b',') {
        if count == fields.len() {
            return None;
        }
        fields[count] = parse_u32(trim_ascii(field))?;
        count += 1;
    }
    if (count != 4 && count != 5) || fields[0] > u16::MAX as u32 || fields[1] > u16::MAX as u32 {
        return None;
    }
    let max_iso = match count {
        4 => None,
        5 if fields[4] == 0 => None,
        5 if (MIN_ISO..=MAX_ISO).contains(&fields[4]) => Some(fields[4] as u16),
        _ => return None,
    };
    Some(ModeOverride {
        width: fields[0] as u16,
        fps: fields[1] as u16,
        bitrate_mbit: fields[2],
        crop: fields[3],
        max_iso,
    })
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while matches!(bytes.first(), Some(b' ' | b'\t')) {
        bytes = &bytes[1..];
    }
    while matches!(bytes.last(), Some(b' ' | b'\t')) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn parse_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut n = 0u32;
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add((byte - b'0') as u32)?;
    }
    Some(n)
}

fn crop_height(width: u16, current_height: u16, crop: u32) -> Option<u16> {
    if crop < 100 {
        return None;
    }
    let height = if crop < 300 {
        width as u32 * 100 / crop
    } else {
        crop
    } & !15;
    (height >= 240 && height <= current_height as u32 && height <= u16::MAX as u32)
        .then_some(height as u16)
}

fn upsert_cap(caps: &mut [Option<IsoCap>; MAX_ISO_CAPS], cap: IsoCap) {
    if let Some(existing) = caps
        .iter_mut()
        .find(|slot| slot.map(|x| x.fps) == Some(cap.fps))
    {
        *existing = Some(cap);
    } else if let Some(empty) = caps.iter_mut().find(|slot| slot.is_none()) {
        *empty = Some(cap);
    }
}

/// Recording-medium class used by the safety policy. `Unknown` deliberately gets
/// a conservative limit; callers can warn rather than silently corrupt recordings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageClass {
    Unknown,
    Class10,
    U3V30,
    V60,
    V90,
}

pub fn recommended_bitrate_limit(storage: StorageClass) -> u32 {
    match storage {
        StorageClass::Unknown | StorageClass::Class10 => 30,
        StorageClass::U3V30 => 80,
        StorageClass::V60 => 120,
        StorageClass::V90 => MAX_BITRATE_MBIT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: [VideoMode; 4] = [
        VideoMode {
            width: 3840,
            height: 2160,
            fps: 30,
            bitrate_mbit: 60,
        },
        VideoMode {
            width: 3840,
            height: 2160,
            fps: 60,
            bitrate_mbit: 75,
        },
        VideoMode {
            width: 1920,
            height: 1080,
            fps: 120,
            bitrate_mbit: 40,
        },
        VideoMode {
            width: 1280,
            height: 720,
            fps: 240,
            bitrate_mbit: 38,
        },
    ];

    #[test]
    fn strict_mode_prefix_and_comments() {
        let cfg = parse_config(
            b"motion=3840,30,90,235,800\n mode=3840,60,90,235\nmode=3840,30,90,235,800 # 1080p\n",
        );
        assert_eq!(cfg.mode_overrides()[0].unwrap().fps, 30);
        assert!(cfg.mode_overrides()[1].is_none());
    }

    #[test]
    fn rejects_overflow_and_bad_field_count() {
        let cfg = parse_config(b"mode=3840,30,999999999999999999,0\nmode=3840,30,60\n");
        assert!(cfg.mode_overrides().iter().all(Option::is_none));
    }

    #[test]
    fn only_real_modes_create_iso_caps_and_later_value_wins() {
        let cfg = parse_config(b"mode=9999,30,60,0,400\nmode=3840,30,70,235,800\nmode=3840,30,60,0,400\nmode=3840,60,90,0,1600\nmode=1920,120,40,0,800\nmode=1280,240,38,0,400\n");
        let mut modes = MODES;
        let caps = cfg.apply_to_modes(&mut modes);
        assert_eq!(
            modes[0],
            VideoMode {
                width: 3840,
                height: 1632,
                fps: 30,
                bitrate_mbit: 60
            }
        );
        assert_eq!(
            caps,
            [
                Some(IsoCap { fps: 30, iso: 400 }),
                Some(IsoCap { fps: 60, iso: 1600 }),
                Some(IsoCap { fps: 120, iso: 800 }),
                Some(IsoCap { fps: 240, iso: 400 })
            ]
        );
    }

    #[test]
    fn crop_cannot_enlarge_or_break_macroblock_alignment() {
        assert_eq!(crop_height(3840, 2160, 235), Some(1632));
        assert_eq!(crop_height(3840, 2160, 2300), None);
        assert_eq!(crop_height(1920, 1080, 185), Some(1024));
    }

    #[test]
    fn storage_policy_stays_conservative() {
        assert_eq!(recommended_bitrate_limit(StorageClass::Unknown), 30);
        assert_eq!(recommended_bitrate_limit(StorageClass::U3V30), 80);
        assert_eq!(recommended_bitrate_limit(StorageClass::V90), 160);
    }
}
