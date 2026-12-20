//! The shadow receiver's log (shadow receiver design §2.3): every
//! accepted tune logs one line with the knob, its old value and its new;
//! the session's start and end log too; a refusal logs no change.
//!
//! This is the only test in its binary because it installs the global
//! subscriber: tests in a shared binary register the same call sites
//! from other threads, which races a scoped subscriber.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use trunker::p25::types::Frequency;
use trunker::pipeline::Modulation;
use trunker::sdr::passband::Passband;
use trunker::signal::{SignalControl, SignalSetup};
use trunker_wire::SignalWindow;

const CENTER: u64 = 851_000_000;
const INSPECTED: u64 = CENTER + 12_500;

/// A writer into a shared buffer, for capturing the log.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn bytes(&self) -> MutexGuard<'_, Vec<u8>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.bytes().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn each_change_is_logged_once() {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let control = Arc::new(
        SignalControl::new(SignalSetup {
            system: "srrcs".into(),
            device: "file".into(),
            sample_rate: 96_000,
            center: Frequency::from_hz(CENTER),
            passband: Passband::Flat,
            modulation: Modulation::Cqpsk,
        })
        .unwrap(),
    );
    let owner = control
        .subscribe(SignalWindow::ThirtySeconds, Some(INSPECTED))
        .subscription
        .unwrap();
    owner.tune("costas.alpha", 0.02);
    owner.tune("costas.alpha", 0.004);
    owner.tune("costas.alpha", 9.0);
    owner.tune_reset();

    let text = String::from_utf8(captured.bytes().clone()).unwrap();
    let changes: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("shadow knob changed"))
        .collect();
    assert_eq!(changes.len(), 2, "{text}");
    assert!(changes[0].contains("param=\"costas.alpha\""), "{text}");
    assert!(changes[0].contains("old=\"live\" new=0.02"), "{text}");
    assert!(changes[1].contains("old=\"0.02\" new=0.004"), "{text}");
    assert!(changes.iter().all(|line| line.contains("trunker::signal")));
    assert!(changes[0].contains(&format!("frequency_hz={INSPECTED}")));
    assert_eq!(text.matches("shadow session started").count(), 1, "{text}");
    assert!(
        text.contains("shadow session ended") && text.contains("reason=\"reset\""),
        "{text}"
    );
}
