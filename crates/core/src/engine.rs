//! Compatibility pin for Samsung's conversion engine. The worker loads
//! `ConversionWrapper.dll` only when its SHA-256 matches; Samsung updates that
//! change the library need an Any2Odyssey compatibility update.

use sha2::{Digest, Sha256};
use std::path::Path;
use thiserror::Error;

/// SHA-256 of the supported `ConversionWrapper.dll` (Odyssey 3D Hub 1.5.1).
pub const EXPECTED_ENGINE_SHA256: &str =
    "0116b33697ca0192fbe26da96cb9e2592599c0cacfbb1129ae03e445cb3a840b";
/// GPU core-count hint passed to the engine's `Start`. Tested on an RTX 4090.
pub const ENGINE_CORE_HINT: i32 = 16384;
/// How long the worker waits for the engine to report its UI minimized,
/// counted from the moment the engine's output window answers: the model is
/// loaded by then, and what is left takes about a second.
pub const ENGINE_READY_TIMEOUT_SECS: u64 = 30;
/// How long the engine may take to load its model: from its start until its
/// output window answers. About three seconds as a rule. After a graphics
/// driver update NVIDIA's kernel cache has nothing for the model and every
/// GPU kernel is compiled again: 92 s on an RTX 5090 with a Ryzen 9 9950X3D.
/// What was compiled stays in the cache when a start is cut short, so a PC
/// that needs longer than this gets there on a later attempt.
pub const ENGINE_LOAD_TIMEOUT_SECS: u64 = 300;
/// A load that takes longer than this is announced, in the status line and
/// on the Odyssey, which shows nothing but the engine's black window until
/// the model is loaded. An ordinary load took 3 to 5.5 s on the RTX 5090 it
/// was measured on; twice the longest of them, so that an ordinary start on
/// a slower card announces nothing either.
pub const ENGINE_SLOW_LOAD_SECS: u64 = 12;
// The announcement comes after every ordinary load and long before the limit.
const _: () =
    assert!(ENGINE_SLOW_LOAD_SECS > 6 && ENGINE_SLOW_LOAD_SECS * 10 < ENGINE_LOAD_TIMEOUT_SECS);
/// The status line of a load that takes longer than [`ENGINE_SLOW_LOAD_SECS`].
pub const ENGINE_LOADING_STATUS: &str =
    "Preparing the 3D engine. The first start after a graphics driver update can take a minute or two.";
/// Marker Samsung's `Conversion.log` prints once rendering is live.
pub const ENGINE_READY_MARKER: &str = "First time MinimizeUI";

/// Where a start that is not ready yet stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartWait {
    /// Within its time: keep waiting.
    Waiting,
    /// The model was not loaded within [`ENGINE_LOAD_TIMEOUT_SECS`].
    LoadTimedOut,
    /// The output answered, but the engine did not report ready within
    /// [`ENGINE_READY_TIMEOUT_SECS`] of that.
    ReadyTimedOut,
}

/// Judge a start that is not ready yet. `since_start` is the time since the
/// engine was started, `since_output_answered` the time since its output
/// window first answered, while it has.
///
/// One 30 s limit from the start was the rule before. It never ran out during
/// a load, because the worker's loop waited for the engine's thread the whole
/// time; it ran out the moment a load of more than 30 s was over, and stopped
/// an engine that had just come up.
pub fn start_wait(
    since_start: std::time::Duration,
    since_output_answered: Option<std::time::Duration>,
) -> StartWait {
    match since_output_answered {
        Some(answered) if answered.as_secs() >= ENGINE_READY_TIMEOUT_SECS => {
            StartWait::ReadyTimedOut
        }
        Some(_) => StartWait::Waiting,
        None if since_start.as_secs() >= ENGINE_LOAD_TIMEOUT_SECS => StartWait::LoadTimedOut,
        None => StartWait::Waiting,
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum EngineError {
    #[error("Samsung's conversion engine is missing.")]
    Missing,
    #[error("Samsung's conversion engine could not be read: {0}")]
    Unreadable(String),
    #[error("Samsung's engine changed. This build needs a compatibility update.")]
    HashMismatch { actual: String },
    #[error("The companion worker is not installed.")]
    WorkerMissing,
    #[error("Set Odyssey as the primary display at 3840 x 2160.")]
    WrongResolution,
    #[error("Reconnect the Odyssey USB cable; its 3D camera is unavailable.")]
    CameraUnavailable,
    #[error("Could not check the camera: {0}")]
    CameraCheckFailed(String),
    #[error("Stop the conversion running in Samsung's player, then try again.")]
    SamsungPlayerRunning,
    /// Samsung's 3D service says it cannot reach the lens board; see
    /// [`crate::lens_link`].
    #[error(
        "{}. {}",
        crate::lens_link::UNREACHED_STATUS,
        crate::lens_link::UNREACHED_ADVICE
    )]
    LensBoardUnreached,
}

pub fn sha256_hex(path: &Path) -> std::io::Result<String> {
    sha256_reader(std::fs::File::open(path)?)
}

/// Hash an open input so callers can inspect metadata on the same file.
pub fn sha256_reader(mut input: impl std::io::Read) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut input, &mut hasher)?;
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Check that the engine library exists and is the supported build.
pub fn verify_engine_file(dll: &Path) -> Result<(), EngineError> {
    if !dll.is_file() {
        return Err(EngineError::Missing);
    }
    let actual = sha256_hex(dll).map_err(|e| EngineError::Unreadable(e.to_string()))?;
    if actual != EXPECTED_ENGINE_SHA256 {
        return Err(EngineError::HashMismatch { actual });
    }
    Ok(())
}

/// Required primary display size.
pub const REQUIRED_WIDTH: i32 = 3840;
pub const REQUIRED_HEIGHT: i32 = 2160;

pub fn check_resolution(width: i32, height: i32) -> Result<(), EngineError> {
    if width == REQUIRED_WIDTH && height == REQUIRED_HEIGHT {
        Ok(())
    } else {
        Err(EngineError::WrongResolution)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_pin_is_lowercase_sha256() {
        assert_eq!(EXPECTED_ENGINE_SHA256.len(), 64);
        assert!(EXPECTED_ENGINE_SHA256
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn verify_reports_missing_and_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let dll = dir.path().join("ConversionWrapper.dll");
        assert_eq!(verify_engine_file(&dll), Err(EngineError::Missing));
        std::fs::write(&dll, b"not samsung").unwrap();
        match verify_engine_file(&dll) {
            Err(EngineError::HashMismatch { actual }) => {
                assert_eq!(actual, sha256_hex(&dll).unwrap());
                assert_eq!(actual.len(), 64);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn sha256_of_known_input() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("abc");
        std::fs::write(&f, b"abc").unwrap();
        assert_eq!(
            sha256_hex(&f).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn a_long_load_is_waited_for_and_the_ready_limit_counts_from_the_first_answer() {
        use std::time::Duration;
        let secs = Duration::from_secs;
        // The load measured after a driver update: 92 s, far past the 30 s
        // that used to be the only limit.
        assert_eq!(start_wait(secs(92), None), StartWait::Waiting);
        // The output answers at that point; the engine has its 30 s from
        // there, not from the start.
        assert_eq!(start_wait(secs(93), Some(secs(1))), StartWait::Waiting);
        assert_eq!(
            start_wait(secs(92 + ENGINE_READY_TIMEOUT_SECS), Some(secs(29))),
            StartWait::Waiting
        );
        assert_eq!(
            start_wait(secs(40), Some(secs(ENGINE_READY_TIMEOUT_SECS))),
            StartWait::ReadyTimedOut
        );
        // An engine that never gets its model loaded is given up on.
        assert_eq!(
            start_wait(secs(ENGINE_LOAD_TIMEOUT_SECS - 1), None),
            StartWait::Waiting
        );
        assert_eq!(
            start_wait(secs(ENGINE_LOAD_TIMEOUT_SECS), None),
            StartWait::LoadTimedOut
        );
    }

    #[test]
    fn resolution_check() {
        assert_eq!(check_resolution(3840, 2160), Ok(()));
        assert_eq!(
            check_resolution(2560, 1440),
            Err(EngineError::WrongResolution)
        );
        assert_eq!(
            EngineError::WrongResolution.to_string(),
            "Set Odyssey as the primary display at 3840 x 2160."
        );
    }

    #[test]
    fn one_right_dimension_is_not_the_right_resolution() {
        // Ultrawide and portrait displays share one number with the panel.
        for (width, height) in [(3840, 1080), (3840, 1600), (5120, 2160), (2160, 3840)] {
            assert_eq!(
                check_resolution(width, height),
                Err(EngineError::WrongResolution),
                "{width} x {height}"
            );
        }
    }
}
