//! Whether Samsung's 3D service has reached the Odyssey's lens board, read
//! from the service's own log (Windows).
//!
//! The engine draws 3D only on a display that Leia's "SR Service" knows as a
//! 3D display, and the service knows it through the lens board in the
//! monitor: a USB serial port it opens, signs in to and reads the display's
//! numbers from. While the service cannot do that, a start of the conversion
//! looks right for half a minute (capture, output window, overlay) and then
//! ends with "Conversion did not initialize".
//!
//! Seen on a G90XF in December 2026: two minutes after Windows started, the
//! displays slept for 17 seconds. The service lets go of the board for a
//! sleep and takes it up again afterwards. This time the board never left
//! the USB bus in between, and from then on it let its port be opened and
//! refused the port's settings (Windows error 31, "a device attached to the
//! system is not functioning"). Device Manager showed it as working. The
//! service tried again every 24 seconds and wrote "Unable to reach display"
//! each time, for half an hour, until the board's USB port was switched off
//! and on (`--reset-lens-board`); thirteen seconds later it wrote "Connected
//! to FPC on: COM3" and 3D started. Three starts of the conversion had ended
//! after 34 seconds each meanwhile.
//!
//! The log is another vendor's and its wording may change with an update of
//! the runtime. Everything here therefore answers [`Link::Unknown`] unless
//! the log says otherwise in the words it used then, and `Unknown` stops
//! nothing: a start goes ahead as it always did.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Where Leia's service writes its log. Only meaningful on Windows.
pub const SERVICE_LOG_DIR: &str = r"C:\ProgramData\Simulated Reality\Server\Log";
/// The service's logs are `SRService<date>-<time>.<pid>.txt`, one for each
/// time it was started.
const LOG_PREFIX: &str = "SRService";
const LOG_SUFFIX: &str = ".txt";
/// Written once for each attempt at the board that failed.
const UNREACHED_MARKER: &[u8] = b"Unable to reach display";
/// Written when the board's port has been opened and set up, which is the
/// step that fails, and again once the board has been signed in to and
/// read. A board that was only off the bus for a moment gets the first
/// line alone: the service takes it back without signing in again.
const REACHED_MARKERS: [&[u8]; 2] = [b"Connected to: COM", b"Connected to FPC on"];
/// Failed attempts in a row, with none that worked after them, before the
/// board counts as not reached. One alone can be the moment after the
/// displays woke; the service is at its next attempt 24 seconds later.
const FAILURES_IN_A_ROW: usize = 2;
/// How much of the end of the log is read. A failed attempt takes about
/// 13 KB of it (the service lists every USB hub each time), so this holds
/// some twenty attempts.
const LOG_END: u64 = 256 * 1024;
/// A log not written to for this long says nothing about now: a service
/// that fails writes several lines a second, one that was stopped none.
pub const FRESH: Duration = Duration::from_secs(120);

/// The status of a conversion that ended because of it, without a period.
pub const UNREACHED_STATUS: &str = "Samsung's 3D service cannot reach the Odyssey's lens board";
/// What to do about it. The button is in the controls for as long as the
/// service says so.
pub const UNREACHED_ADVICE: &str =
    "Use Reset 3D lens connection, or switch the monitor off and on, then turn 3D on again.";

/// What the service's log says about the lens board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    /// The last thing it says of the board is that it was reached.
    Reached,
    /// It has failed to reach the board at least [`FAILURES_IN_A_ROW`] times
    /// since it last reached it.
    Unreached,
    /// It says neither, or there is no log that is being written to.
    Unknown,
}

/// Judge the end of a service log.
pub fn judge(log_end: &[u8]) -> Link {
    let reached = REACHED_MARKERS
        .iter()
        .filter_map(|marker| last(log_end, marker))
        .max();
    let since = reached.map_or(log_end, |at| &log_end[at..]);
    match (count(since, UNREACHED_MARKER), reached) {
        (failures, _) if failures >= FAILURES_IN_A_ROW => Link::Unreached,
        (0, Some(_)) => Link::Reached,
        _ => Link::Unknown,
    }
}

fn last(text: &[u8], marker: &[u8]) -> Option<usize> {
    text.windows(marker.len()).rposition(|w| w == marker)
}

fn count(text: &[u8], marker: &[u8]) -> usize {
    text.windows(marker.len()).filter(|w| *w == marker).count()
}

/// The service's newest log in `dir` and when it was last written to.
fn newest_log(dir: &Path) -> Option<(PathBuf, SystemTime)> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with(LOG_PREFIX) && name.ends_with(LOG_SUFFIX)
        })
        .filter_map(|entry| {
            // Asked of the file, not taken from the folder's listing, which
            // on Windows can be behind for a file that is being written.
            let path = entry.path();
            let metadata = std::fs::metadata(&path).ok()?;
            metadata
                .is_file()
                .then_some((path, metadata.modified().ok()?))
        })
        .max_by_key(|(_, modified)| *modified)
}

/// What the service's logs in `dir` say about the lens board at `now`.
pub fn read(dir: &Path, now: SystemTime) -> Link {
    let Some((path, modified)) = newest_log(dir) else {
        return Link::Unknown;
    };
    // A time in the future (the clock was set back) is taken as just now.
    if now.duration_since(modified).is_ok_and(|age| age > FRESH) {
        return Link::Unknown;
    }
    let end = (|| -> std::io::Result<Vec<u8>> {
        let mut file = File::open(&path)?;
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(LOG_END)))?;
        let mut end = Vec::new();
        file.take(LOG_END).read_to_end(&mut end)?;
        Ok(end)
    })();
    end.map_or(Link::Unknown, |end| judge(&end))
}

/// [`read`] for the installed service, now.
pub fn read_installed() -> Link {
    read(Path::new(SERVICE_LOG_DIR), SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Lines of the service's log as it wrote them (runtime 1.36.4), with the
    // list of USB hubs between them left out.
    const CONNECTED: &str = "I20261230 05:08:07.122352 17916 logging.cpp:159] Connected to: COM3\n\
        I20261230 05:08:07.405045 17916 logging.cpp:159] Device authentication is successful and license is valid\n\
        I20261230 05:08:08.998150 17916 logging.cpp:159] Connected to FPC on: COM3\n";
    const FAILED: &str = "I20261230 05:09:09.868243 17916 logging.cpp:159] Initialize new device on: COM3\n\
        W20261230 05:09:10.320271 17916 logging.cpp:163] In SerialFPC::connectToFPC: sp_open failed with error code: -2\n\
        E20261230 05:09:13.351174 17916 logging.cpp:167] Unable to reach display; runtime_error: Couldn't connect to the serial device to construct instance of SerialFPC with serial port name: COM3\n\
        E20261230 05:09:13.351174 17916 logging.cpp:167] Creation of FPCController on COM3 failed exception: Couldn't connect to the serial device to construct instance of SerialFPC with serial port name: COM3\n\
        I20261230 05:09:13.351174 17916 logging.cpp:159] Initialization failed for: COM3\n";
    const OTHER: &str = "I20261230 05:08:02.418838 17916 logging.cpp:159] RECEIVED MESSAGE DefaultReceiver SR_createMessage\n\
        I20261230 05:08:51.093072  9688 logging.cpp:159] Device is suspending on Monitor Power Event\n";

    fn log(parts: &[&str]) -> Vec<u8> {
        parts.concat().into_bytes()
    }

    #[test]
    fn the_board_is_unreached_after_two_failures_with_no_success_after_them() {
        assert_eq!(
            judge(&log(&[CONNECTED, OTHER, FAILED, FAILED])),
            Link::Unreached
        );
        assert_eq!(
            judge(&log(&[FAILED, OTHER, FAILED, FAILED])),
            Link::Unreached
        );
        // What the log held on the day: a success, then failures for half an hour.
        let mut day = vec![CONNECTED, OTHER];
        day.extend([FAILED; 79]);
        assert_eq!(judge(&log(&day)), Link::Unreached);
    }

    #[test]
    fn one_failure_alone_says_nothing_yet() {
        assert_eq!(judge(&log(&[CONNECTED, OTHER, FAILED])), Link::Unknown);
        assert_eq!(judge(&log(&[OTHER, FAILED, OTHER])), Link::Unknown);
    }

    #[test]
    fn a_success_after_the_failures_is_what_counts() {
        assert_eq!(
            judge(&log(&[FAILED, FAILED, FAILED, CONNECTED])),
            Link::Reached
        );
        assert_eq!(judge(&log(&[CONNECTED, OTHER])), Link::Reached);
        // Reached, lost once, not yet twice.
        assert_eq!(
            judge(&log(&[FAILED, FAILED, CONNECTED, OTHER, FAILED])),
            Link::Unknown
        );
    }

    #[test]
    fn a_board_taken_back_without_signing_in_again_is_reached() {
        // What the service wrote when the port of a board it had was
        // switched off and on: the port failed once as the board left, and
        // one line said it was back.
        const LEFT: &str = "W20261230 06:13:12.639147 28608 serialfpc.cpp:152] In SerialFPC::connectToFPC: sp_create_port_handle failed for port: COM3\n";
        const BACK: &str =
            "I20261230 06:13:13.654635 28608 serialfpc.cpp:225] Connected to: COM3\n";
        assert_eq!(judge(&log(&[CONNECTED, OTHER, LEFT, BACK])), Link::Reached);
        assert_eq!(judge(&log(&[FAILED, FAILED, BACK])), Link::Reached);
        assert_eq!(judge(&log(&[BACK, FAILED, FAILED])), Link::Unreached);
        // The port opened and the board then turned the service down twice.
        assert_eq!(
            judge(&log(&[FAILED, BACK, FAILED, FAILED])),
            Link::Unreached
        );
    }

    #[test]
    fn a_log_that_names_neither_says_nothing() {
        assert_eq!(judge(b""), Link::Unknown);
        assert_eq!(judge(OTHER.as_bytes()), Link::Unknown);
        // Shorter than a marker, and a marker cut off at the start of what
        // was read.
        assert_eq!(judge(b"Unable"), Link::Unknown);
        assert_eq!(judge(&log(&["to reach display\n", FAILED])), Link::Unknown);
    }

    fn write(dir: &Path, name: &str, content: &[u8], modified: SystemTime) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(modified).unwrap();
        path
    }

    #[test]
    fn the_newest_log_is_read_and_only_while_it_is_being_written() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let ago = |secs: u64| now - Duration::from_secs(secs);
        assert_eq!(read(dir.path(), now), Link::Unknown, "no log at all");
        assert_eq!(
            read(&dir.path().join("missing"), now),
            Link::Unknown,
            "no folder"
        );

        // Yesterday's log ended in failures; today's says the board is there.
        write(
            dir.path(),
            "SRService20261229-051813.9680.txt",
            &log(&[FAILED, FAILED]),
            ago(86_400),
        );
        let today = write(
            dir.path(),
            "SRService20261230-050734.9684.txt",
            &log(&[CONNECTED]),
            ago(1),
        );
        assert_eq!(read(dir.path(), now), Link::Reached);

        // Today's log goes on with two failures.
        write(
            dir.path(),
            "SRService20261230-050734.9684.txt",
            &log(&[CONNECTED, FAILED, FAILED]),
            ago(1),
        );
        assert_eq!(read(dir.path(), now), Link::Unreached);
        // The same log two minutes after its last line: the service is not
        // running, and the conversion fails for another reason.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&today)
            .unwrap();
        file.set_modified(ago(FRESH.as_secs() + 1)).unwrap();
        drop(file);
        assert_eq!(read(dir.path(), now), Link::Unknown);
        // A clock set back since the last line does not make the log old.
        assert_eq!(read(dir.path(), ago(3_600)), Link::Unreached);
    }

    #[test]
    fn other_files_in_the_folder_are_not_the_services_log() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        for name in [
            "EyeTracker20261230-050733.9696.txt",
            "SRService20261230-050734.9684.txt.bak",
            "notes.txt",
        ] {
            write(dir.path(), name, &log(&[FAILED, FAILED]), now);
        }
        std::fs::create_dir(dir.path().join("SRService-folder.txt")).unwrap();
        assert_eq!(read(dir.path(), now), Link::Unknown);
    }

    #[test]
    fn only_the_end_of_a_long_log_is_judged() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        // Failures from hours ago, then more of other lines than is read.
        let mut content = log(&[FAILED, FAILED, FAILED]);
        while (content.len() as u64) < LOG_END + 4 * 1024 {
            content.extend_from_slice(OTHER.as_bytes());
        }
        let grown = content.len();
        write(
            dir.path(),
            "SRService20261230-050734.9684.txt",
            &content,
            now,
        );
        assert_eq!(read(dir.path(), now), Link::Unknown);
        content.extend_from_slice(&log(&[FAILED, FAILED]));
        assert!(content.len() - grown < LOG_END as usize);
        write(
            dir.path(),
            "SRService20261230-050734.9684.txt",
            &content,
            now,
        );
        assert_eq!(read(dir.path(), now), Link::Unreached);
    }

    #[test]
    fn the_advice_names_the_button_and_the_status_ends_without_a_period() {
        assert!(UNREACHED_ADVICE.contains("Reset 3D lens connection"));
        assert!(!UNREACHED_STATUS.ends_with('.'));
    }
}
