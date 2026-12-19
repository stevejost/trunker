//! With stdout piped and stderr on a terminal, `p25` sends stderr to
//! /dev/null so driver noise cannot corrupt a TUI reading its stdout.
//! A fatal error must still reach the terminal (#149).
//!
//! stderr is a pseudo-terminal in these tests, so the suppression runs as
//! it does for `p25 cc ... | p25 monitor`.
#![cfg(unix)]

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use tempfile::NamedTempFile;

/// What a run of `p25` left: its exit status and what its stderr showed on
/// the terminal.
struct Run {
    status: ExitStatus,
    terminal: String,
}

/// Run `p25 args` with stdout piped and stderr on a fresh pseudo-terminal.
fn run_with_terminal_stderr(args: &[&str]) -> Run {
    let (master, slave) = open_pty();
    // Read the terminal while p25 runs, so a full pty buffer cannot stall it.
    let reader = thread::spawn(move || read_until_hangup(File::from(master)));
    let output = Command::new(env!("CARGO_BIN_EXE_p25"))
        .args(args)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(slave))
        .output()
        .unwrap();
    // The Command, and with it the last slave descriptor, is dropped by now,
    // so the reader sees the hangup.
    Run {
        status: output.status,
        terminal: reader.join().unwrap(),
    }
}

/// A pseudo-terminal pair: (master, slave).
fn open_pty() -> (OwnedFd, OwnedFd) {
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: openpty writes two descriptors into the given ints; the
    // name, termios and winsize pointers may be null.
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(
        result,
        0,
        "openpty failed: {}",
        std::io::Error::last_os_error()
    );
    // openpty does not set close-on-exec, and the tests run in parallel
    // threads: without it, another test's child would inherit this pair and
    // hold the slave open past our child's exit. Stdio::from(slave) still
    // dup2s the slave onto the child's stderr, which clears the flag there.
    for fd in [master, slave] {
        // SAFETY: fd is an open descriptor that openpty just returned.
        let result = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(
            result,
            0,
            "fcntl(FD_CLOEXEC) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    // SAFETY: openpty succeeded, so both are open descriptors owned by us.
    unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
}

/// Everything written to the terminal until its last slave is closed
/// (Linux then reports EIO, other systems end of file).
fn read_until_hangup(mut master: File) -> String {
    let mut text = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match master.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => text.extend_from_slice(&buffer[..count]),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&text).into_owned()
}

/// A CF32 file of `samples` zero samples.
fn write_silent_cf32(samples: usize) -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(&vec![0u8; samples * 8]).unwrap();
    file
}

/// A 16-bit stereo IQ WAV whose header says 6 MS/s, holding one sample.
fn write_6_msps_wav() -> NamedTempFile {
    let mut bytes = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0".to_vec();
    bytes.extend_from_slice(&6_000_000u32.to_le_bytes());
    bytes.extend_from_slice(&24_000_000u32.to_le_bytes());
    bytes.extend_from_slice(&[4, 0, 16, 0]);
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&4u32.to_le_bytes());
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(&bytes).unwrap();
    file
}

#[test]
fn missing_input_file_error_reaches_the_terminal() {
    let run = run_with_terminal_stderr(&["cc", "--input", "/nonexistent/trunker-149.iq"]);
    assert_eq!(run.status.code(), Some(1), "{}", run.terminal);
    assert!(run.terminal.contains("Error:"), "{:?}", run.terminal);
    assert!(
        run.terminal.contains("No such file or directory"),
        "{:?}",
        run.terminal
    );
}

#[test]
fn wav_sample_rate_mismatch_error_reaches_the_terminal() {
    let wav = write_6_msps_wav();
    let path = wav.path().to_str().unwrap();
    let run = run_with_terminal_stderr(&["cc", "--input", path, "-s", "2400000"]);
    assert_eq!(run.status.code(), Some(1), "{}", run.terminal);
    assert!(
        run.terminal
            .contains("WAV header says 6000000 Hz but -s 2400000 was given"),
        "{:?}",
        run.terminal
    );
}

#[test]
fn missing_center_frequency_error_reaches_the_terminal() {
    let iq = write_silent_cf32(1);
    let path = iq.path().to_str().unwrap();
    let run = run_with_terminal_stderr(&["trunk", "--json-output", "--input", path]);
    assert_eq!(run.status.code(), Some(1), "{}", run.terminal);
    assert!(
        run.terminal.contains("--center-freq is required"),
        "{:?}",
        run.terminal
    );
}

#[test]
fn a_successful_piped_run_keeps_the_terminal_clear() {
    // 10 ms of silence at the default 2.4 MS/s: the decode starts, logs and
    // ends cleanly, and none of it may reach the terminal.
    let iq = write_silent_cf32(24_000);
    let path = iq.path().to_str().unwrap();
    let run = run_with_terminal_stderr(&["cc", "--input", path]);
    assert!(run.status.success(), "{}", run.terminal);
    assert_eq!(run.terminal, "");
}

#[test]
fn trunk_stats_mode_keeps_stderr_when_stdout_is_piped() {
    // Without --json-output the stats lines and the --quality table are on
    // stderr and stdout carries nothing for a TUI, so stderr is kept.
    let iq = write_silent_cf32(24_000);
    let path = iq.path().to_str().unwrap();
    let run = run_with_terminal_stderr(&[
        "trunk",
        "--input",
        path,
        "--center-freq",
        "852350000",
        "--quality",
    ]);
    assert!(run.status.success(), "{}", run.terminal);
    assert!(
        run.terminal.contains("starting wideband trunked decoder"),
        "{:?}",
        run.terminal
    );
    assert!(
        run.terminal.contains("quality summary:"),
        "{:?}",
        run.terminal
    );
}
