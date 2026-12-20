//! Who subscribes to the signal feed (design §4): shared between the
//! connections, which subscribe, and the decode thread, which reads the
//! subscriptions when their generation changes.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use trunker_wire::{LogEntry, SignalEvent, SignalInfo, SignalRefusal, SignalWindow, SpectrumAxis};

use crate::dsp::channelizer::Channelizer;
use crate::p25::types::Frequency;
use crate::params::ReceiverParams;
use crate::pipeline::DecimationError;
use crate::sdr::passband::{Passband, UsableBand};
use crate::signal::probe::ChannelScope;
use crate::signal::spectrum::SpectrumLayout;

/// Most connections the feed serves at once, and so most channels
/// inspected at once.
pub const MAX_SUBSCRIBERS: usize = 4;

/// Receiver log entries kept for a new subscriber's backlog.
const LOG_CAPACITY: usize = 256;

/// What the signal feed is set up for.
#[derive(Debug, Clone)]
pub struct SignalSetup {
    /// The radio's driver and model, or `"file"`; never a path or serial.
    pub device: String,
    /// Wideband sample rate, hertz.
    pub sample_rate: u32,
    /// The radio's centre frequency.
    pub center: Frequency,
    /// The source's analog passband.
    pub passband: Passband,
}

/// One subscriber's choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Choice {
    pub window: SignalWindow,
    pub inspect: Option<Frequency>,
}

#[derive(Debug, Default)]
struct Subscribers {
    next_key: u64,
    choices: BTreeMap<u64, Choice>,
}

/// The signal feed's shared state: built only with the hidden flag.
#[derive(Debug)]
pub struct SignalControl {
    setup: SignalSetup,
    band: UsableBand,
    layout: SpectrumLayout,
    /// Bumped on every change of the subscribers.
    generation: AtomicU64,
    subscribers: Mutex<Subscribers>,
    /// Each voice frequency's scope, made when its first thread starts.
    scopes: Mutex<BTreeMap<Frequency, Arc<ChannelScope>>>,
    log: Mutex<VecDeque<LogEntry>>,
}

/// A connection's subscription; dropping it unsubscribes.
#[derive(Debug)]
pub struct SignalSubscription {
    control: Arc<SignalControl>,
    key: u64,
    choice: Choice,
}

impl SignalSubscription {
    /// Change the subscription to `window`, inspecting `inspect_hz` if
    /// given and in band, in place: it keeps its place under the cap and
    /// the feed its records. Returns the reply: `info` (after a `refused`
    /// if the inspection was), with no log backlog, which the subscriber
    /// already has.
    pub fn change(&mut self, window: SignalWindow, inspect_hz: Option<u64>) -> Vec<SignalEvent> {
        let mut replies = Vec::new();
        let choice = self.control.choice(window, inspect_hz, &mut replies);
        if let Some(held) = lock(&self.control.subscribers).choices.get_mut(&self.key) {
            *held = choice;
        }
        self.control.generation.fetch_add(1, Ordering::Relaxed);
        self.choice = choice;
        replies.push(SignalEvent::Info(self.control.info(choice)));
        replies
    }

    /// The window of the subscriber's table and frame counts.
    pub fn window(&self) -> SignalWindow {
        self.choice.window
    }

    /// The channel the subscriber inspects, in hertz.
    pub fn inspect_hz(&self) -> Option<u64> {
        self.choice.inspect.map(Frequency::hz)
    }
}

impl Drop for SignalSubscription {
    fn drop(&mut self) {
        self.control.remove(self.key);
    }
}

/// What a subscribe came to: the subscription unless it was refused, and
/// the events to reply with.
#[derive(Debug)]
pub struct Subscribed {
    /// The subscription; `None` if refused.
    pub subscription: Option<SignalSubscription>,
    /// The reply: `refused`, or `info` (after a `refused` for the
    /// inspection, if that was refused) and the log's backlog. Feed
    /// messages queued before the reply may still reach the client after
    /// it: clients ignore the feed until `info`, and keep tables of their
    /// window and inspects of their frequency.
    pub replies: Vec<SignalEvent>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every holder leaves the data whole between statements.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SignalControl {
    /// The feed's state for `setup`. Fails when the sample rate is not a
    /// multiple of the 24 kHz IF.
    pub fn new(setup: SignalSetup) -> Result<Self, DecimationError> {
        let block_len =
            Channelizer::block_len(setup.sample_rate, &ReceiverParams::production().decimation)?;
        let band = UsableBand::new(setup.sample_rate, setup.passband);
        let layout = SpectrumLayout::new(f64::from(setup.sample_rate), block_len, &band);
        Ok(Self {
            setup,
            band,
            layout,
            generation: AtomicU64::new(0),
            subscribers: Mutex::new(Subscribers::default()),
            scopes: Mutex::new(BTreeMap::new()),
            log: Mutex::new(VecDeque::new()),
        })
    }

    /// Subscribe a connection for `window`, inspecting `inspect_hz` if
    /// given and allowed.
    pub fn subscribe(
        self: &Arc<Self>,
        window: SignalWindow,
        inspect_hz: Option<u64>,
    ) -> Subscribed {
        let mut subscribers = lock(&self.subscribers);
        if subscribers.choices.len() >= MAX_SUBSCRIBERS {
            return Subscribed {
                subscription: None,
                replies: vec![SignalEvent::Refused {
                    reason: SignalRefusal::Busy,
                }],
            };
        }
        let mut replies = Vec::new();
        let choice = self.choice(window, inspect_hz, &mut replies);
        let key = subscribers.next_key;
        subscribers.next_key += 1;
        subscribers.choices.insert(key, choice);
        drop(subscribers);
        self.generation.fetch_add(1, Ordering::Relaxed);
        replies.push(SignalEvent::Info(self.info(choice)));
        replies.push(SignalEvent::Log {
            entries: lock(&self.log).iter().cloned().collect(),
        });
        Subscribed {
            subscription: Some(SignalSubscription {
                control: Arc::clone(self),
                key,
                choice,
            }),
            replies,
        }
    }

    /// The choice of `window` and `inspect_hz`, the inspection dropped
    /// (and its refusal added to `replies`) if out of band.
    fn choice(
        &self,
        window: SignalWindow,
        inspect_hz: Option<u64>,
        replies: &mut Vec<SignalEvent>,
    ) -> Choice {
        let inspect = inspect_hz.map(Frequency::from_hz);
        if inspect.is_some_and(|frequency| !self.in_band(frequency)) {
            replies.push(SignalEvent::Refused {
                reason: SignalRefusal::OutOfBand,
            });
            return Choice {
                window,
                inspect: None,
            };
        }
        Choice { window, inspect }
    }

    fn info(&self, choice: Choice) -> SignalInfo {
        SignalInfo {
            window: choice.window,
            device: self.setup.device.clone(),
            sample_rate_hz: self.setup.sample_rate,
            center_hz: self.setup.center.hz(),
            spectrum: self.axis(),
            inspect_hz: choice.inspect.map(Frequency::hz),
        }
    }

    /// Whether the channel at `frequency` lies in the usable band.
    pub(crate) fn in_band(&self, frequency: Frequency) -> bool {
        let offset = frequency.hz() as f64 - self.setup.center.hz() as f64;
        self.band.contains(offset)
    }

    /// The spectrum rows' axis.
    pub fn axis(&self) -> SpectrumAxis {
        self.layout.axis(self.setup.center)
    }

    fn remove(&self, key: u64) {
        lock(&self.subscribers).choices.remove(&key);
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Subscribers now.
    pub fn subscriber_count(&self) -> usize {
        lock(&self.subscribers).choices.len()
    }

    /// Bumped on every change of the subscribers.
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Every subscriber's choice.
    pub(crate) fn choices(&self) -> Vec<Choice> {
        lock(&self.subscribers).choices.values().copied().collect()
    }

    /// The spectrum layout.
    pub(crate) fn layout(&self) -> &SpectrumLayout {
        &self.layout
    }

    /// The setup.
    pub(crate) fn setup(&self) -> &SignalSetup {
        &self.setup
    }

    /// The scope of the voice channel at `frequency`, made on first use.
    pub(crate) fn scope(&self, frequency: Frequency) -> Arc<ChannelScope> {
        Arc::clone(lock(&self.scopes).entry(frequency).or_default())
    }

    /// Switch inspection on for the voice channels at `inspected` and
    /// off for every other. An inspected channel with no thread yet gets
    /// its scope now, so the thread that starts later inherits the flag;
    /// the scope of a channel neither inspected nor held by a thread is
    /// forgotten.
    pub(crate) fn inspect_only(&self, inspected: &[Frequency]) {
        let mut scopes = lock(&self.scopes);
        for frequency in inspected {
            scopes.entry(*frequency).or_default();
        }
        scopes.retain(|frequency, scope| {
            let on = inspected.contains(frequency);
            scope.set_inspected(on);
            on || Arc::strong_count(scope) > 1
        });
    }

    /// Keep `entries` for the backlog of later subscribers.
    pub(crate) fn record(&self, entries: &[LogEntry]) {
        let mut log = lock(&self.log);
        log.extend(entries.iter().cloned());
        let excess = log.len().saturating_sub(LOG_CAPACITY);
        log.drain(..excess);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trunker_wire::LogKind;

    const CENTER: u64 = 851_000_000;

    fn control() -> Arc<SignalControl> {
        Arc::new(
            SignalControl::new(SignalSetup {
                device: "file".into(),
                sample_rate: 96_000,
                center: Frequency::from_hz(CENTER),
                passband: Passband::Flat,
            })
            .unwrap(),
        )
    }

    fn reasons(replies: &[SignalEvent]) -> Vec<SignalRefusal> {
        replies
            .iter()
            .filter_map(|event| match event {
                SignalEvent::Refused { reason } => Some(*reason),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn subscribers_are_capped_and_dropping_unsubscribes() {
        let control = control();
        let mut held: Vec<SignalSubscription> = (0..MAX_SUBSCRIBERS)
            .map(|_| {
                control
                    .subscribe(SignalWindow::ThirtySeconds, None)
                    .subscription
                    .unwrap()
            })
            .collect();
        let refused = control.subscribe(SignalWindow::OneHour, None);
        assert!(refused.subscription.is_none());
        assert_eq!(reasons(&refused.replies), [SignalRefusal::Busy]);
        let generation = control.generation();
        held.pop();
        assert_eq!(control.subscriber_count(), MAX_SUBSCRIBERS - 1);
        assert!(control.generation() > generation);
        assert!(
            control
                .subscribe(SignalWindow::OneHour, None)
                .subscription
                .is_some()
        );
    }

    #[test]
    fn inspection_is_refused_out_of_band() {
        let control = control();
        let far = control.subscribe(SignalWindow::FiveMinutes, Some(CENTER + 60_000));
        assert_eq!(reasons(&far.replies), [SignalRefusal::OutOfBand]);
        let subscription = far.subscription.unwrap();
        assert_eq!(subscription.inspect_hz(), None, "the band feed goes on");
    }

    #[test]
    fn a_change_is_made_in_place_without_the_backlog() {
        let control = control();
        control.record(&[crate::signal::log::entry(LogKind::Started, 0)]);
        let mut held: Vec<SignalSubscription> = (0..MAX_SUBSCRIBERS)
            .map(|_| {
                control
                    .subscribe(SignalWindow::ThirtySeconds, None)
                    .subscription
                    .unwrap()
            })
            .collect();
        let generation = control.generation();
        let inspected = CENTER + 12_500;
        let replies = held[0].change(SignalWindow::OneHour, Some(inspected));
        let [SignalEvent::Info(info)] = &replies[..] else {
            panic!("{replies:?}");
        };
        assert_eq!(info.window, SignalWindow::OneHour);
        assert_eq!(info.inspect_hz, Some(inspected));
        assert_eq!(control.subscriber_count(), MAX_SUBSCRIBERS, "same place");
        assert!(control.generation() > generation);
        let choice = Choice {
            window: SignalWindow::OneHour,
            inspect: Some(Frequency::from_hz(inspected)),
        };
        assert!(control.choices().contains(&choice));
        assert_eq!(held[0].window(), SignalWindow::OneHour);

        let replies = held[1].change(SignalWindow::FiveMinutes, Some(CENTER + 60_000));
        assert_eq!(reasons(&replies), [SignalRefusal::OutOfBand]);
        assert_eq!(held[1].inspect_hz(), None);
    }

    #[test]
    fn a_channel_inspected_before_its_thread_starts_inherits_the_flag() {
        let control = control();
        let busy = Frequency::from_hz(CENTER + 6_250);
        let waiting = Frequency::from_hz(CENTER + 12_500);
        let busy_scope = control.scope(busy);
        control.inspect_only(&[waiting]);
        assert!(!busy_scope.is_inspected());
        assert!(
            control.scope(waiting).is_inspected(),
            "made with the flag on"
        );
        control.inspect_only(&[]);
        let scopes = lock(&control.scopes);
        assert!(!scopes.contains_key(&waiting), "no thread: forgotten");
        assert!(scopes.contains_key(&busy), "held by its thread");
    }

    #[test]
    fn a_subscriber_gets_info_then_the_log_backlog() {
        let control = control();
        control.record(&[crate::signal::log::entry(LogKind::Started, 0)]);
        let subscribed = control.subscribe(SignalWindow::OneHour, Some(CENTER + 12_500));
        let [SignalEvent::Info(info), SignalEvent::Log { entries }] = &subscribed.replies[..]
        else {
            panic!("{:?}", subscribed.replies);
        };
        assert_eq!(info.inspect_hz, Some(CENTER + 12_500));
        assert_eq!(info.device, "file");
        assert_eq!(info.spectrum.column_hz, 187.5);
        assert_eq!(entries.len(), 1);
    }
}
