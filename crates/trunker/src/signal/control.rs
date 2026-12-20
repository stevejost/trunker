//! Who subscribes to the signal feed (design §4): shared between the
//! connections, which subscribe, and the decode thread, which reads the
//! subscriptions when their generation changes. It also holds the shadow
//! receiver session (shadow receiver design §2.3), which one subscription
//! owns.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use trunker_wire::{
    LogEntry, ShadowSession, SignalEvent, SignalInfo, SignalRefusal, SignalWindow, SpectrumAxis,
};

use crate::dsp::channelizer::Channelizer;
use crate::p25::types::Frequency;
use crate::params::ReceiverParams;
use crate::pipeline::{DecimationError, Modulation};
use crate::sdr::passband::{Passband, UsableBand};
use crate::signal::knobs::{self, Override};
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
    /// The decode's modulation, which sets the shadow receiver's knobs.
    pub modulation: Modulation,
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

/// A shadow receiver session: the knobs one subscription set on the
/// channel it inspects. Each change makes a new one, with a new
/// generation, and the shadow restarts.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ShadowSpec {
    /// Tells sessions and their changes apart; from 1.
    pub generation: u64,
    /// The channel.
    pub frequency: Frequency,
    /// The knobs set, in registry order.
    pub overrides: Vec<Override>,
}

/// The shadow receiver session and who owns it.
#[derive(Debug, Default)]
struct ShadowSlot {
    session: Option<(u64, Arc<ShadowSpec>)>,
    generations: u64,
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
    shadow: Mutex<ShadowSlot>,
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
        if choice.inspect != self.choice.inspect {
            self.control.end_shadow(self.key, "inspection changed");
        }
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

    /// Set the shadow receiver's knob `param` to `value` on the inspected
    /// channel, opening the session if there is none. Returns the reply:
    /// `shadow`, or `refused`.
    pub fn tune(&self, param: &str, value: f64) -> SignalEvent {
        let Some(frequency) = self.choice.inspect else {
            return refused(SignalRefusal::NoInspection);
        };
        self.control
            .tune(self.key, frequency, param, value)
            .unwrap_or_else(refused)
    }

    /// End the shadow receiver session this subscription owns. Returns
    /// the reply: `shadow` with `active` false, or `refused`.
    pub fn tune_reset(&self) -> SignalEvent {
        let Some(frequency) = self.choice.inspect else {
            return refused(SignalRefusal::NoInspection);
        };
        if self.control.owner().is_some_and(|owner| owner != self.key) {
            return refused(SignalRefusal::ShadowBusy);
        }
        self.control.end_shadow(self.key, "reset");
        SignalEvent::Shadow(ShadowSession {
            frequency_hz: frequency.hz(),
            overrides: Vec::new(),
            active: false,
        })
    }
}

impl Drop for SignalSubscription {
    fn drop(&mut self) {
        self.control.end_shadow(self.key, "unsubscribed");
        self.control.remove(self.key);
    }
}

fn refused(reason: SignalRefusal) -> SignalEvent {
    SignalEvent::Refused { reason }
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
            shadow: Mutex::new(ShadowSlot::default()),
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
            knobs: Some(knobs::knob_set(self.setup.modulation)),
        }
    }

    /// The subscription that owns the shadow receiver session, if any.
    fn owner(&self) -> Option<u64> {
        lock(&self.shadow).session.as_ref().map(|(owner, _)| *owner)
    }

    /// Set `param` to `value` in the session of subscriber `key` on
    /// `frequency`; the reply, or why not.
    fn tune(
        &self,
        key: u64,
        frequency: Frequency,
        param: &str,
        value: f64,
    ) -> Result<SignalEvent, SignalRefusal> {
        let mut slot = lock(&self.shadow);
        let held = match &slot.session {
            Some((owner, _)) if *owner != key => return Err(SignalRefusal::ShadowBusy),
            Some((_, spec)) => spec.overrides.clone(),
            None => Vec::new(),
        };
        let overrides = knobs::tune(self.setup.modulation, &held, param, value)?;
        let old = held
            .iter()
            .find(|set| set.key == param)
            .map_or_else(|| "live".to_owned(), |set| set.value.to_string());
        if slot.session.is_none() {
            tracing::info!(target: "trunker::signal", frequency_hz = frequency.hz(),
                "shadow session started");
        }
        tracing::info!(target: "trunker::signal", param, old, new = value,
            frequency_hz = frequency.hz(), "shadow knob changed");
        slot.generations += 1;
        let spec = ShadowSpec {
            generation: slot.generations,
            frequency,
            overrides,
        };
        let reply = SignalEvent::Shadow(ShadowSession {
            frequency_hz: frequency.hz(),
            overrides: spec.overrides.iter().map(Override::wire).collect(),
            active: true,
        });
        slot.session = Some((key, Arc::new(spec)));
        drop(slot);
        self.generation.fetch_add(1, Ordering::Relaxed);
        Ok(reply)
    }

    /// End the session if subscriber `key` owns it, for `reason`.
    fn end_shadow(&self, key: u64, reason: &str) {
        let mut slot = lock(&self.shadow);
        let Some((_, spec)) = slot.session.take_if(|(owner, _)| *owner == key) else {
            return;
        };
        drop(slot);
        tracing::info!(target: "trunker::signal", frequency_hz = spec.frequency.hz(), reason,
            "shadow session ended");
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// The shadow receiver session, if any.
    pub(crate) fn shadow_spec(&self) -> Option<Arc<ShadowSpec>> {
        lock(&self.shadow)
            .session
            .as_ref()
            .map(|(_, spec)| Arc::clone(spec))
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
    /// off for every other, and give `shadow`'s channel its session. An
    /// inspected channel with no thread yet gets its scope now, so the
    /// thread that starts later inherits both; the scope of a channel
    /// neither inspected nor held by a thread is forgotten.
    pub(crate) fn inspect_only(&self, inspected: &[Frequency], shadow: Option<&Arc<ShadowSpec>>) {
        let mut scopes = lock(&self.scopes);
        for frequency in inspected {
            scopes.entry(*frequency).or_default();
        }
        scopes.retain(|frequency, scope| {
            let on = inspected.contains(frequency);
            scope.set_inspected(on);
            let spec = shadow.filter(|spec| on && spec.frequency == *frequency);
            scope.set_shadow_spec(spec.cloned());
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
                modulation: Modulation::Cqpsk,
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
        control.inspect_only(&[waiting], None);
        assert!(!busy_scope.is_inspected());
        assert!(
            control.scope(waiting).is_inspected(),
            "made with the flag on"
        );
        control.inspect_only(&[], None);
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
    // --- The shadow receiver session (shadow receiver design §2.3) ---

    const INSPECTED: u64 = CENTER + 12_500;

    fn inspecting(control: &Arc<SignalControl>, inspect_hz: Option<u64>) -> SignalSubscription {
        control
            .subscribe(SignalWindow::ThirtySeconds, inspect_hz)
            .subscription
            .unwrap()
    }

    /// The overrides of a `shadow` reply, or its refusal.
    fn outcome(reply: SignalEvent) -> Result<(Vec<(String, f64)>, bool), SignalRefusal> {
        match reply {
            SignalEvent::Shadow(session) => {
                assert_eq!(session.frequency_hz, INSPECTED);
                let overrides = session
                    .overrides
                    .into_iter()
                    .map(|set| (set.param, set.value))
                    .collect();
                Ok((overrides, session.active))
            }
            SignalEvent::Refused { reason } => Err(reason),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn info_offers_the_knobs_of_the_modulation() {
        let control = control();
        let subscription = control.subscribe(SignalWindow::ThirtySeconds, None);
        let SignalEvent::Info(info) = &subscription.replies[0] else {
            panic!("{:?}", subscription.replies);
        };
        assert_eq!(
            info.knobs,
            Some(knobs::knob_set(Modulation::Cqpsk)),
            "every subscriber learns the knobs"
        );
    }

    #[test]
    fn a_tune_opens_the_session_and_each_tune_starts_it_again() {
        let control = control();
        let owner = inspecting(&control, Some(INSPECTED));
        assert_eq!(control.shadow_spec(), None);
        let generation = control.generation();
        let reply = owner.tune("costas.alpha", 0.02);
        assert_eq!(
            outcome(reply),
            Ok((vec![("costas.alpha".into(), 0.02)], true))
        );
        assert!(control.generation() > generation, "the feed rereads it");
        let first = control.shadow_spec().unwrap();
        assert_eq!(first.frequency, Frequency::from_hz(INSPECTED));
        owner.tune("agc.alpha", 0.002);
        let second = control.shadow_spec().unwrap();
        assert!(second.generation > first.generation, "a new epoch");
        assert_eq!(second.overrides.len(), 2);
        assert_eq!(
            outcome(owner.tune("agc.alpha", 0.5)),
            Err(SignalRefusal::OutOfRange)
        );
        assert_eq!(
            control.shadow_spec(),
            Some(second),
            "a refusal changes nothing"
        );
    }

    #[test]
    fn tunes_are_refused_without_an_inspection_or_by_another_subscriber() {
        let control = control();
        let band = inspecting(&control, None);
        assert_eq!(
            outcome(band.tune("costas.alpha", 0.02)),
            Err(SignalRefusal::NoInspection)
        );
        assert_eq!(outcome(band.tune_reset()), Err(SignalRefusal::NoInspection));
        let owner = inspecting(&control, Some(INSPECTED));
        let other = inspecting(&control, Some(INSPECTED));
        assert!(outcome(owner.tune("costas.alpha", 0.02)).is_ok());
        assert_eq!(
            outcome(other.tune("costas.alpha", 0.03)),
            Err(SignalRefusal::ShadowBusy)
        );
        assert_eq!(outcome(other.tune_reset()), Err(SignalRefusal::ShadowBusy));
        assert_eq!(outcome(owner.tune_reset()), Ok((Vec::new(), false)));
        assert_eq!(control.shadow_spec(), None);
        assert!(
            outcome(other.tune("costas.alpha", 0.03)).is_ok(),
            "free after the owner's reset"
        );
    }

    /// The session lasts while its owner inspects its channel: a change
    /// of window keeps it, a change of channel, an unsubscribe or a
    /// disconnect ends it, whoever else inspects the channel.
    #[test]
    fn the_session_ends_with_its_owners_inspection() {
        let control = control();
        let _viewer = inspecting(&control, Some(INSPECTED));
        let mut owner = inspecting(&control, Some(INSPECTED));
        owner.tune("costas.alpha", 0.02);
        owner.change(SignalWindow::OneHour, Some(INSPECTED));
        assert!(control.shadow_spec().is_some(), "a window change keeps it");
        owner.change(SignalWindow::OneHour, Some(INSPECTED + 6_250));
        assert_eq!(control.shadow_spec(), None, "another channel ends it");

        let owner = inspecting(&control, Some(INSPECTED));
        owner.tune("costas.alpha", 0.02);
        let generation = control.generation();
        drop(owner);
        assert_eq!(control.shadow_spec(), None, "gone with its owner");
        assert!(control.generation() > generation);
    }

    /// The session's channel's scope gets the session; others none.
    #[test]
    fn the_inspected_scope_carries_the_session() {
        let control = control();
        let owner = inspecting(&control, Some(INSPECTED));
        owner.tune("costas.alpha", 0.02);
        let spec = control.shadow_spec();
        let other = Frequency::from_hz(INSPECTED + 6_250);
        let inspected = Frequency::from_hz(INSPECTED);
        control.inspect_only(&[inspected, other], spec.as_ref());
        assert_eq!(control.scope(inspected).shadow_spec(), spec);
        assert_eq!(control.scope(other).shadow_spec(), None);
        control.inspect_only(&[inspected, other], None);
        assert_eq!(control.scope(inspected).shadow_spec(), None);
    }

    /// A writer into a shared buffer, for capturing the log.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Every accepted tune logs one line with the knob, its old value and
    /// its new; the session's start and end log too; a refusal logs no
    /// change. Nothing names a unit.
    #[test]
    fn each_change_is_logged_once() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            // Another test's thread may have cached these call sites as
            // never enabled before this subscriber existed.
            tracing::callsite::rebuild_interest_cache();
            let control = control();
            let owner = inspecting(&control, Some(INSPECTED));
            owner.tune("costas.alpha", 0.02);
            owner.tune("costas.alpha", 0.004);
            owner.tune("costas.alpha", 9.0);
            owner.tune_reset();
        });
        let text = String::from_utf8(lock(&captured.0).clone()).unwrap();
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
}
