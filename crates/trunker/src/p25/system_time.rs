//! Time and date from the control channel: SYNC_BCST and TIME_DATE_ANN.
//!
//! SYNC_BCST (TIA-102.AABC-E §6.2.33) carries the *system time*, whose time
//! base the standard leaves open (TAI is its example), so it is never
//! labelled UTC here; its IST flag says when even that is unreliable.
//! TIME_DATE_ANN (§6.2.27) carries UTC, with a validity bit per field, and
//! is the one to prefer for wall-clock time when a site sends it.

use std::fmt;

/// Year that the SYNC_BCST and TIME_DATE_ANN years count from.
const YEAR_BASE: u16 = 2000;

/// Microslots in one minute of SYNC_BCST time: 60 s / 7.5 ms (§6.2.33).
const MICROSLOTS_PER_MINUTE: u16 = 8_000;

/// Length of one microslot, in microseconds (§6.2.33).
const MICROSLOT_MICROSECONDS: u32 = 7_500;

/// Minutes in one SYNC_BCST local time offset step (§6.2.33).
const SYNC_OFFSET_STEP_MINUTES: i16 = 30;

/// SYNC_BCST octet 3: Un-Synced (US), TDMA traffic channels not
/// synchronised with the FDMA control channel (Figure 6.2.33-1).
const SYNC_UNSYNCED_FLAG: u8 = 0x08;
/// SYNC_BCST octet 3: Invalid System Time (IST).
const SYNC_INVALID_TIME_FLAG: u8 = 0x04;
/// SYNC_BCST octet 3: Microslot/Minute Unlock (MMU).
const SYNC_MICROSLOT_UNLOCK_FLAG: u8 = 0x02;
/// SYNC_BCST octet 3: Minute Correction (MC), most significant bit.
const SYNC_MINUTE_CORRECTION_HIGH: u8 = 0x01;
/// SYNC_BCST octet 4: Minute Correction (MC), least significant bit.
const SYNC_MINUTE_CORRECTION_LOW: u8 = 0x80;
/// SYNC_BCST octet 4: Local Time Offset valid (VL).
const SYNC_OFFSET_VALID_FLAG: u8 = 0x40;
/// SYNC_BCST octet 4: Local Time Offset sign, 1 = subtract.
const SYNC_OFFSET_SUBTRACT_FLAG: u8 = 0x20;
/// SYNC_BCST octet 4: Local Time Offset magnitude, in 30-minute steps.
const SYNC_OFFSET_STEPS_MASK: u8 = 0x1F;

/// One Minute Correction tick, in microseconds (2.5 ms, §6.2.33).
const MINUTE_CORRECTION_TICK_MICROSECONDS: u32 = 2_500;

/// TIME_DATE_ANN octet 2: Date valid (VD) (Figure 6.2.27-1).
const ANN_DATE_VALID_FLAG: u8 = 0x80;
/// TIME_DATE_ANN octet 2: Time valid (VT).
const ANN_TIME_VALID_FLAG: u8 = 0x40;
/// TIME_DATE_ANN octet 2: Local Time Offset valid (VL).
const ANN_OFFSET_VALID_FLAG: u8 = 0x20;
/// TIME_DATE_ANN octet 2: Local Time Offset sign, 1 = subtract from UTC.
const ANN_OFFSET_SUBTRACT_FLAG: u8 = 0x08;
/// TIME_DATE_ANN octets 2-3: Local Time Offset magnitude in minutes
/// (11 bits).
const ANN_OFFSET_MINUTES_MASK: u16 = 0x07FF;

/// Offset of local time from the time a message carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTimeOffset(i16);

impl LocalTimeOffset {
    /// An offset of `minutes` (local time = message time + minutes).
    pub const fn from_minutes(minutes: i16) -> Self {
        Self(minutes)
    }

    /// Minutes to add to the message's time to get local time.
    pub const fn minutes(self) -> i16 {
        self.0
    }
}

/// A SYNC_BCST date and time, to the microslot (7.5 ms), in the system's
/// own time base (not necessarily UTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemDateTime {
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    microslot: u16,
}

impl SystemDateTime {
    /// A date and time from its SYNC_BCST fields, or `None` when a field
    /// is out of range (month 1-12, day 1-31, hour 0-23, minute 0-59,
    /// microslot 0-7999). The day is not checked against the month.
    pub fn new(
        year: u16,
        month: u8,
        day: u8,
        hour: u8,
        minute: u8,
        microslot: u16,
    ) -> Option<Self> {
        let valid = is_valid_date(month, day)
            && hour < 24
            && minute < 60
            && microslot < MICROSLOTS_PER_MINUTE;
        valid.then_some(Self {
            year,
            month,
            day,
            hour,
            minute,
            microslot,
        })
    }

    /// Milliseconds since the start of the minute, rounded down.
    fn millisecond_of_minute(self) -> u32 {
        self.microslot as u32 * MICROSLOT_MICROSECONDS / 1_000
    }
}

impl fmt::Display for SystemDateTime {
    /// ISO 8601 with no zone, to the millisecond:
    /// "2026-02-17T04:17:53.700". The time base is the system's own.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let millisecond = self.millisecond_of_minute();
        write!(
            f,
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}",
            self.year,
            self.month,
            self.day,
            self.hour,
            self.minute,
            millisecond / 1_000,
            millisecond % 1_000
        )
    }
}

/// Whether a month and day are in range (day not checked against month).
fn is_valid_date(month: u8, day: u8) -> bool {
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

/// The fields of a SYNC_BCST (TIA-102.AABC-E §6.2.33, Figure 6.2.33-1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncBroadcast {
    /// Octets 2-4 as transmitted (reserved, US, IST, MMU, MC, VL, LTO).
    pub flags: u32,
    /// US: the TDMA traffic channels are not synchronised with the FDMA
    /// control channel.
    pub tdma_unsynced: bool,
    /// IST: the system time may be unreliable (not set, unknown, or the
    /// site not locked to an external time source).
    pub system_time_unreliable: bool,
    /// MMU: the microslot count is not locked to the minute rollover,
    /// so it may be just a rolling count.
    pub microslot_unlocked: bool,
    /// MC: 2.5 ms ticks to add to the time for a minute boundary (0-3).
    pub minute_correction_ticks: u8,
    /// Local time offset, or `None` when VL says it is not valid.
    pub local_time_offset: Option<LocalTimeOffset>,
    /// The system date and time, or `None` when a field is out of range.
    pub system_time: Option<SystemDateTime>,
    /// Microslot within the minute (7.5 ms units), or a rolling count when
    /// `microslot_unlocked`.
    pub microslot: u16,
}

impl SyncBroadcast {
    /// Parse the arguments (octets 2-9) of a 12-octet SYNC_BCST TSBK.
    pub fn parse(data: &[u8; 12]) -> Self {
        let time = u64::from_be_bytes([0, 0, 0, data[5], data[6], data[7], data[8], data[9]]);
        let microslot = (time & 0x1FFF) as u16;
        let system_time = SystemDateTime::new(
            YEAR_BASE + ((time >> 33) & 0x7F) as u16,
            ((time >> 29) & 0x0F) as u8,
            ((time >> 24) & 0x1F) as u8,
            ((time >> 19) & 0x1F) as u8,
            ((time >> 13) & 0x3F) as u8,
            microslot,
        );
        let minute_correction_ticks = (u8::from(data[3] & SYNC_MINUTE_CORRECTION_HIGH != 0) << 1)
            | u8::from(data[4] & SYNC_MINUTE_CORRECTION_LOW != 0);
        Self {
            flags: u32::from_be_bytes([0, data[2], data[3], data[4]]),
            tdma_unsynced: data[3] & SYNC_UNSYNCED_FLAG != 0,
            system_time_unreliable: data[3] & SYNC_INVALID_TIME_FLAG != 0,
            microslot_unlocked: data[3] & SYNC_MICROSLOT_UNLOCK_FLAG != 0,
            minute_correction_ticks,
            local_time_offset: sync_local_time_offset(data[4]),
            system_time,
            microslot,
        }
    }

    /// The Minute Correction in microseconds.
    pub fn minute_correction_microseconds(&self) -> u32 {
        u32::from(self.minute_correction_ticks) * MINUTE_CORRECTION_TICK_MICROSECONDS
    }
}

/// The SYNC_BCST local time offset in octet 4, or `None` when VL = 0.
fn sync_local_time_offset(octet: u8) -> Option<LocalTimeOffset> {
    if octet & SYNC_OFFSET_VALID_FLAG == 0 {
        return None;
    }
    let minutes = i16::from(octet & SYNC_OFFSET_STEPS_MASK) * SYNC_OFFSET_STEP_MINUTES;
    let subtract = octet & SYNC_OFFSET_SUBTRACT_FLAG != 0;
    Some(LocalTimeOffset::from_minutes(if subtract {
        -minutes
    } else {
        minutes
    }))
}

/// A UTC calendar date from a TIME_DATE_ANN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalendarDate {
    year: u16,
    month: u8,
    day: u8,
}

impl CalendarDate {
    /// A date, or `None` when the month or day is out of range. The day is
    /// not checked against the month.
    pub fn new(year: u16, month: u8, day: u8) -> Option<Self> {
        is_valid_date(month, day).then_some(Self { year, month, day })
    }
}

impl fmt::Display for CalendarDate {
    /// ISO 8601: "2026-02-17".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// A UTC time of day from a TIME_DATE_ANN, to the second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeOfDay {
    hour: u8,
    minute: u8,
    second: u8,
}

impl TimeOfDay {
    /// A time of day, or `None` when a field is out of range (hour 0-23,
    /// minute and second 0-59).
    pub fn new(hour: u8, minute: u8, second: u8) -> Option<Self> {
        (hour < 24 && minute < 60 && second < 60).then_some(Self {
            hour,
            minute,
            second,
        })
    }
}

impl fmt::Display for TimeOfDay {
    /// ISO 8601: "04:17:53".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}:{:02}", self.hour, self.minute, self.second)
    }
}

/// The fields of a TIME_DATE_ANN (TIA-102.AABC-E §6.2.27,
/// Figure 6.2.27-1). Each part is `None` when its valid flag is clear or
/// a field is out of range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeDateAnnouncement {
    /// The UTC date (VD).
    pub date: Option<CalendarDate>,
    /// The UTC time of day (VT).
    pub time: Option<TimeOfDay>,
    /// Local time offset from UTC (VL).
    pub local_time_offset: Option<LocalTimeOffset>,
}

impl TimeDateAnnouncement {
    /// Parse the arguments (octets 2-9) of a 12-octet TIME_DATE_ANN TSBK.
    pub fn parse(data: &[u8; 12]) -> Self {
        let flags = data[2];
        let date_bits = u32::from_be_bytes([0, data[4], data[5], data[6]]);
        let time_bits = u32::from_be_bytes([0, data[7], data[8], data[9]]);
        let date = CalendarDate::new(
            YEAR_BASE + ((date_bits >> 2) & 0x1FFF) as u16,
            ((date_bits >> 20) & 0x0F) as u8,
            ((date_bits >> 15) & 0x1F) as u8,
        );
        let time = TimeOfDay::new(
            ((time_bits >> 19) & 0x1F) as u8,
            ((time_bits >> 13) & 0x3F) as u8,
            ((time_bits >> 7) & 0x3F) as u8,
        );
        let offset_minutes = u16::from_be_bytes([data[2], data[3]]) & ANN_OFFSET_MINUTES_MASK;
        // An 11-bit magnitude always fits in an i16.
        let offset_minutes = offset_minutes as i16;
        let offset = if flags & ANN_OFFSET_SUBTRACT_FLAG != 0 {
            -offset_minutes
        } else {
            offset_minutes
        };
        Self {
            date: date.filter(|_| flags & ANN_DATE_VALID_FLAG != 0),
            time: time.filter(|_| flags & ANN_TIME_VALID_FLAG != 0),
            local_time_offset: (flags & ANN_OFFSET_VALID_FLAG != 0)
                .then_some(LocalTimeOffset::from_minutes(offset)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A TSBK buffer with the given arguments (octets 2-9).
    fn tsbk(arguments: [u8; 8]) -> [u8; 12] {
        let mut data = [0u8; 12];
        data[2..10].copy_from_slice(&arguments);
        data
    }

    /// The SYNC_BCST arguments of the last one on the SRRCS wideband
    /// recording.
    const SRRCS_SYNC: [u8; 8] = [0x00, 0x04, 0x2A, 0x34, 0x51, 0x22, 0x3B, 0xF8];

    #[test]
    fn srrcs_sync_broadcast_sets_ist_only() {
        let sync = SyncBroadcast::parse(&tsbk(SRRCS_SYNC));
        assert_eq!(sync.flags, 0x00042A);
        assert!(sync.system_time_unreliable, "octet 3 bit 2 is IST");
        assert!(!sync.tdma_unsynced);
        assert!(!sync.microslot_unlocked);
        assert_eq!(sync.minute_correction_ticks, 0);
        // VL = 0, so the offset bits (0b101010) are ignored.
        assert_eq!(sync.local_time_offset, None);
        assert_eq!(sync.microslot, 7160);
        let time = sync.system_time.expect("valid system time");
        assert_eq!(time.to_string(), "2026-02-17T04:17:53.700");
    }

    #[test]
    fn sync_broadcast_flag_bits() {
        // (octet 3, octet 4, US, IST, MMU, MC ticks)
        let table = [
            (0x08, 0x00, true, false, false, 0),
            (0x04, 0x00, false, true, false, 0),
            (0x02, 0x00, false, false, true, 0),
            (0x01, 0x00, false, false, false, 2),
            (0x00, 0x80, false, false, false, 1),
            (0x0F, 0x80, true, true, true, 3),
        ];
        for (octet_3, octet_4, unsynced, unreliable, unlocked, ticks) in table {
            let mut arguments = SRRCS_SYNC;
            arguments[1] = octet_3;
            arguments[2] = octet_4;
            let sync = SyncBroadcast::parse(&tsbk(arguments));
            let case = format!("{octet_3:#04X} {octet_4:#04X}");
            assert_eq!(sync.tdma_unsynced, unsynced, "{case}");
            assert_eq!(sync.system_time_unreliable, unreliable, "{case}");
            assert_eq!(sync.microslot_unlocked, unlocked, "{case}");
            assert_eq!(sync.minute_correction_ticks, ticks, "{case}");
        }
    }

    #[test]
    fn sync_broadcast_ist_and_mmu_together() {
        let mut arguments = SRRCS_SYNC;
        arguments[1] = 0x06;
        let sync = SyncBroadcast::parse(&tsbk(arguments));
        assert!(sync.system_time_unreliable);
        assert!(sync.microslot_unlocked);
        assert_eq!(sync.minute_correction_microseconds(), 0);
    }

    #[test]
    fn sync_broadcast_minute_correction_in_microseconds() {
        let mut arguments = SRRCS_SYNC;
        arguments[1] = 0x01;
        arguments[2] = 0x80;
        assert_eq!(
            SyncBroadcast::parse(&tsbk(arguments)).minute_correction_microseconds(),
            7_500
        );
    }

    #[test]
    fn sync_broadcast_local_time_offset_steps_of_30_minutes() {
        // (octet 4, offset minutes)
        let table = [
            (0x40 | 0x10, Some(480)),
            (0x40 | 0x20 | 0x10, Some(-480)),
            (0x40 | 0x01, Some(30)),
            (0x40, Some(0)),
            (0x3F, None),
        ];
        for (octet_4, minutes) in table {
            let mut arguments = SRRCS_SYNC;
            arguments[2] = octet_4;
            let sync = SyncBroadcast::parse(&tsbk(arguments));
            assert_eq!(
                sync.local_time_offset.map(LocalTimeOffset::minutes),
                minutes,
                "{octet_4:#04X}"
            );
        }
    }

    #[test]
    fn sync_broadcast_first_wideband_time() {
        let arguments = [0x00, 0x04, 0x2A, 0x34, 0x51, 0x21, 0xB8, 0x24];
        let time = SyncBroadcast::parse(&tsbk(arguments)).system_time.unwrap();
        assert_eq!(time.to_string(), "2026-02-17T04:13:46.350");
    }

    #[test]
    fn sync_broadcast_out_of_range_time_is_none() {
        // Month 0 and day 0: an unset clock.
        let arguments = [0x00, 0x00, 0x00, 0x34, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(SyncBroadcast::parse(&tsbk(arguments)).system_time, None);
    }

    #[test]
    fn system_date_time_range_checks() {
        assert!(SystemDateTime::new(2026, 12, 31, 23, 59, 7_999).is_some());
        assert_eq!(SystemDateTime::new(2026, 13, 1, 0, 0, 0), None);
        assert_eq!(SystemDateTime::new(2026, 1, 32, 0, 0, 0), None);
        assert_eq!(SystemDateTime::new(2026, 1, 1, 24, 0, 0), None);
        assert_eq!(SystemDateTime::new(2026, 1, 1, 0, 60, 0), None);
        assert_eq!(SystemDateTime::new(2026, 1, 1, 0, 0, 8_000), None);
    }

    #[test]
    fn system_date_time_rounds_half_milliseconds_down() {
        // Microslot 1 is 7.5 ms.
        let time = SystemDateTime::new(2026, 2, 15, 10, 7, 1).unwrap();
        assert_eq!(time.to_string(), "2026-02-15T10:07:00.007");
    }

    /// TIME_DATE_ANN arguments for 2026-02-17 04:17:53 UTC, local offset
    /// -480 minutes, with the given valid flags (octet 2, bits 7-5).
    ///
    /// Octets 4-6: month 2, day 17, year 26 → 0010 1000 | 1 0000000 |
    /// 011010 00. Octets 7-9: hour 4, minute 17, second 53 →
    /// 00100 010 | 001 11010 | 1 0000000.
    fn announcement(valid_flags: u8) -> [u8; 8] {
        let offset = 0x08 | 0x01; // subtract, 480 = 0x1E0 minutes
        [
            valid_flags | offset,
            0xE0,
            0x28,
            0x80,
            0x68,
            0x22,
            0x3A,
            0x80,
        ]
    }

    #[test]
    fn time_date_announcement_all_valid() {
        let announcement = TimeDateAnnouncement::parse(&tsbk(announcement(0xE0)));
        assert_eq!(announcement.date.unwrap().to_string(), "2026-02-17");
        assert_eq!(announcement.time.unwrap().to_string(), "04:17:53");
        assert_eq!(
            announcement.local_time_offset,
            Some(LocalTimeOffset::from_minutes(-480))
        );
    }

    #[test]
    fn time_date_announcement_honours_each_valid_flag() {
        // (VD/VT/VL bits, date, time, offset present)
        let table = [
            (0x80, true, false, false),
            (0x40, false, true, false),
            (0x20, false, false, true),
            (0x00, false, false, false),
        ];
        for (flags, date, time, offset) in table {
            let announcement = TimeDateAnnouncement::parse(&tsbk(announcement(flags)));
            assert_eq!(announcement.date.is_some(), date, "{flags:#04X}");
            assert_eq!(announcement.time.is_some(), time, "{flags:#04X}");
            assert_eq!(
                announcement.local_time_offset.is_some(),
                offset,
                "{flags:#04X}"
            );
        }
    }

    #[test]
    fn time_date_announcement_out_of_range_fields_are_none() {
        // Month 13 and hour 24, both flagged valid.
        let mut arguments = announcement(0xE0);
        arguments[2] = 0xD8;
        arguments[5] = 0xC2;
        let announcement = TimeDateAnnouncement::parse(&tsbk(arguments));
        assert_eq!(announcement.date, None);
        assert_eq!(announcement.time, None);
    }

    #[test]
    fn time_date_announcement_positive_offset() {
        let mut arguments = announcement(0x20);
        arguments[0] = 0x20 | 0x07; // add, 0x7FF minutes
        arguments[1] = 0xFF;
        let announcement = TimeDateAnnouncement::parse(&tsbk(arguments));
        assert_eq!(
            announcement.local_time_offset.map(LocalTimeOffset::minutes),
            Some(2_047)
        );
    }
}
