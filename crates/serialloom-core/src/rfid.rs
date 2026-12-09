//! USB HID RFID bridge.
//!
//! A card reader that types like a keyboard is turned into one serial packet:
//! `prefix + card ASCII + suffix`. The rules match the verified Python bridge
//! (`app.py`): a gap longer than the max key interval silently clears the
//! buffer, Enter validates length and digits, and a second card inside the
//! cooldown is ignored.
//!
//! The Windows hook only enqueues key-down events. Buffering, validation and
//! the write all happen here, on the hub's reader thread, using the timestamp
//! captured with the key. That keeps the hook callback short enough that
//! Windows does not remove it, while the decisions stay the same as the
//! Python bridge (which did the filtering inside its hook callback).

// The filter runs on the Windows reader thread. Elsewhere that thread only
// reports the limitation, so these helpers are reached from tests.
#![cfg_attr(not(windows), allow(dead_code))]

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
#[cfg(any(windows, test))]
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
#[cfg(windows)]
use std::time::{SystemTime, UNIX_EPOCH};

/// How long to wait before listening again after the hook or the worker dies.
/// Same interval as the Python bridge's `RECONNECT_INTERVAL_SEC`.
pub(crate) const RECONNECT_INTERVAL: Duration = Duration::from_secs(3);

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::model::RfidSettings;

const LOG_LIMIT: usize = 100;

/// Parsed settings used while a bridge is running.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ActiveRfid {
    pub prefix: Vec<u8>,
    pub suffix: Vec<u8>,
    pub card_len: usize,
    pub only_digits: bool,
    pub max_interval: f64,
    pub cooldown: f64,
}

/// What one key does to the buffer. `Pending` covers keys that were stored,
/// ignored, or an Enter that arrived with an empty buffer (including after a
/// silent gap clear).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RfidDecision {
    Pending,
    Sent {
        card: String,
        packet: Vec<u8>,
    },
    RejectedDigits {
        card: String,
    },
    RejectedLength {
        card: String,
        length: usize,
        expected: usize,
    },
    IgnoredRepeat {
        card: String,
    },
}

/// Card buffer plus the two clocks from the Python bridge.
///
/// `last_send_secs` starts at `0.0`, the same as `_last_send_time`. Compared
/// with a Unix timestamp from the hook, the first card is never inside the
/// cooldown. `last_key_secs` starts at `0.0` as well; the gap check only runs
/// when the buffer is non-empty, so the first key is kept.
#[derive(Debug, Clone)]
pub(crate) struct RfidFilter {
    buffer: String,
    last_key_secs: f64,
    last_send_secs: f64,
}

impl RfidFilter {
    pub(crate) fn new() -> Self {
        Self {
            buffer: String::new(),
            last_key_secs: 0.0,
            last_send_secs: 0.0,
        }
    }

    /// Drops a half-read card. The cooldown clock is left alone.
    pub(crate) fn clear_buffer(&mut self) {
        self.buffer.clear();
    }

    /// One key-down, at `now_secs` (Unix seconds, the key's own time).
    pub(crate) fn on_key(&mut self, cfg: &ActiveRfid, key_name: &str, now_secs: f64) -> RfidDecision {
        if !self.buffer.is_empty() && now_secs - self.last_key_secs > cfg.max_interval {
            self.buffer.clear();
        }
        self.last_key_secs = now_secs;

        if key_name == "enter" || key_name == "return" {
            let card = std::mem::take(&mut self.buffer);
            if card.is_empty() {
                return RfidDecision::Pending;
            }
            if cfg.only_digits && !card.bytes().all(|b| b.is_ascii_digit()) {
                return RfidDecision::RejectedDigits { card };
            }
            if cfg.card_len > 0 && card.len() != cfg.card_len {
                return RfidDecision::RejectedLength {
                    length: card.len(),
                    expected: cfg.card_len,
                    card,
                };
            }
            // Strictly less than, so a gap of exactly `cooldown` still sends.
            // An ignored repeat does not move `last_send_secs`.
            if now_secs - self.last_send_secs < cfg.cooldown {
                return RfidDecision::IgnoredRepeat { card };
            }
            let packet = build_packet(&cfg.prefix, &card, &cfg.suffix);
            self.last_send_secs = now_secs;
            return RfidDecision::Sent { card, packet };
        }

        // Printable ASCII only, matching `len(name) == 1 and 32 <= ord <= 126`.
        let bytes = key_name.as_bytes();
        if bytes.len() == 1 && (32..=126).contains(&bytes[0]) {
            self.buffer.push(bytes[0] as char);
        }
        RfidDecision::Pending
    }
}

/// `prefix + card + suffix`. Non-ASCII card characters become `?`, as in
/// `str.encode("ascii", errors="replace")`. Keys only add ASCII, so a card
/// built by [`RfidFilter`] is copied unchanged.
pub(crate) fn build_packet(prefix: &[u8], card: &str, suffix: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + card.len() + suffix.len());
    out.extend_from_slice(prefix);
    for ch in card.chars() {
        out.push(if ch.is_ascii() { ch as u8 } else { b'?' });
    }
    out.extend_from_slice(suffix);
    out
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Checks the text the UI saved. `None` uses the defaults (`02`, `03`, length
/// 10, digits only, 0.05 s, 0.8 s).
pub(crate) fn parse_settings(settings: Option<&RfidSettings>) -> Result<ActiveRfid, String> {
    let settings = settings.cloned().unwrap_or_default();
    let prefix = parse_hex(&settings.prefix_hex)
        .map_err(|_| "prefix must be hexadecimal, for example 02".to_string())?;
    let suffix = parse_hex(&settings.suffix_hex)
        .map_err(|_| "suffix must be hexadecimal, for example 03".to_string())?;
    let card_len = parse_card_len(&settings.card_length)?;
    let max_interval = parse_unit_float(&settings.max_key_interval, false)
        .map_err(|_| "max key interval must be a number greater than 0, for example 0.05".to_string())?;
    let cooldown = parse_unit_float(&settings.cooldown, true)
        .map_err(|_| "anti-repeat cooldown must be a number, 0 or more, for example 0.8".to_string())?;
    Ok(ActiveRfid {
        prefix,
        suffix,
        card_len,
        only_digits: settings.only_digits,
        max_interval,
        cooldown,
    })
}

pub(crate) fn validate_settings(settings: Option<&RfidSettings>) -> io::Result<()> {
    parse_settings(settings)
        .map(|_| ())
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidData, message))
}

/// Hex as `bytes.fromhex` sees it after the UI strips spaces: ASCII whitespace
/// is removed, then an even number of hex digits is required. Empty is empty.
fn parse_hex(text: &str) -> Result<Vec<u8>, ()> {
    let stripped: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if stripped.is_empty() {
        return Ok(Vec::new());
    }
    if !stripped.len().is_multiple_of(2) || !stripped.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(());
    }
    (0..stripped.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&stripped[i..i + 2], 16).map_err(|_| ()))
        .collect()
}

fn parse_card_len(text: &str) -> Result<usize, String> {
    let text = text.trim();
    // Python's int() accepts "+10" and rejects decimals, signs and exponents.
    if text.is_empty() || text.starts_with('-') || text.contains(['.', 'e', 'E']) {
        return Err("card length must be a whole number, 0 or more".into());
    }
    text.parse::<u32>()
        .map(|n| n as usize)
        .map_err(|_| "card length must be a whole number, 0 or more".into())
}

fn parse_unit_float(text: &str, allow_zero: bool) -> Result<f64, ()> {
    let value: f64 = text.trim().parse().map_err(|_| ())?;
    if !value.is_finite() || value < 0.0 || (!allow_zero && value == 0.0) {
        return Err(());
    }
    Ok(value)
}

/// Sample packet for the live preview: prefix, `0123456789` repeated to the
/// card length (10 when length is 0), suffix. Lengths above 64 are not expanded.
pub fn preview_packet(settings: &RfidSettings) -> Result<Vec<u8>, String> {
    let active = parse_settings(Some(settings))?;
    let n = if active.card_len == 0 { 10 } else { active.card_len };
    if n > 64 {
        return Ok(build_packet(&active.prefix, "", &active.suffix));
    }
    let card: String = (0..n).map(|i| char::from(b'0' + (i % 10) as u8)).collect();
    Ok(build_packet(&active.prefix, &card, &active.suffix))
}

/// US-layout name for a virtual-key code, in the shape the Python `keyboard`
/// hook reports (`"0"`, `"a"`, `"enter"`, `"shift"`).
///
/// Digits, numpad digits and Enter do not depend on the layout. Other
/// characters assume a US keyboard, which is what that library produces for
/// those keys on a US layout. Numpad digits are always `"0"`–`"9"` so a reader
/// that types them is captured even when Num Lock is off.
pub fn logical_key(vk: u32, shift: bool, caps: bool) -> Option<String> {
    let ch = |b: u8| Some((b as char).to_string());
    match vk {
        0x0D => Some("enter".into()),
        0x20 => ch(b' '),
        0x08 => Some("backspace".into()),
        0x09 => Some("tab".into()),
        0x1B => Some("esc".into()),
        0x10 | 0xA0 | 0xA1 => Some("shift".into()),
        0x11 | 0xA2 | 0xA3 => Some("ctrl".into()),
        0x12 | 0xA4 | 0xA5 => Some("alt".into()),
        0x14 => Some("caps lock".into()),
        0x30..=0x39 => {
            let index = (vk - 0x30) as usize;
            let shifted = b")!@#$%^&*(";
            ch(if shift { shifted[index] } else { b'0' + index as u8 })
        }
        0x41..=0x5A => {
            let upper = shift ^ caps;
            ch(if upper { vk as u8 } else { vk as u8 + 32 })
        }
        0x60..=0x69 => ch(b'0' + (vk - 0x60) as u8),
        0x6A => ch(b'*'),
        0x6B => ch(b'+'),
        0x6D => ch(b'-'),
        0x6E => ch(b'.'),
        0x6F => ch(b'/'),
        0xBA => ch(if shift { b':' } else { b';' }),
        0xBB => ch(if shift { b'+' } else { b'=' }),
        0xBC => ch(if shift { b'<' } else { b',' }),
        0xBD => ch(if shift { b'_' } else { b'-' }),
        0xBE => ch(if shift { b'>' } else { b'.' }),
        0xBF => ch(if shift { b'?' } else { b'/' }),
        0xC0 => ch(if shift { b'~' } else { b'`' }),
        0xDB => ch(if shift { b'{' } else { b'[' }),
        0xDC => ch(if shift { b'|' } else { b'\\' }),
        0xDD => ch(if shift { b'}' } else { b']' }),
        0xDE => ch(if shift { b'"' } else { b'\'' }),
        _ => None,
    }
}

fn unix_ms(secs: f64) -> u64 {
    if !secs.is_finite() || secs <= 0.0 {
        0
    } else {
        (secs * 1000.0) as u64
    }
}

#[cfg(windows)]
fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// One monitor line. `timeMs` is Unix milliseconds of the key (or of the
/// notice). The UI formats the clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RfidLogLine {
    Sent {
        time_ms: u64,
        card: String,
        hex: String,
    },
    Rejected {
        time_ms: u64,
        card: String,
        reason: String,
        length: u32,
        expected: u32,
    },
    Ignored {
        time_ms: u64,
        card: String,
    },
    /// `message` is `"listening"`, `"queue"`, or `"reconnecting"`.
    /// `detail` is the error text for `"reconnecting"`.
    Info {
        time_ms: u64,
        message: String,
        #[serde(default)]
        detail: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RfidActivity {
    pub listening: bool,
    /// `"stopped"`, `"listening"`, or `"reconnecting"`.
    #[serde(default = "phase_stopped")]
    pub phase: String,
    pub forwarded: u64,
    pub lines: Vec<RfidLogLine>,
}

fn phase_stopped() -> String {
    "stopped".into()
}

#[derive(Debug, Default)]
struct ActivityInner {
    listening: bool,
    phase: String,
    forwarded: u64,
    lines: Vec<RfidLogLine>,
}

impl ActivityInner {
    fn snapshot(&self) -> RfidActivity {
        RfidActivity {
            listening: self.listening,
            phase: if self.phase.is_empty() {
                phase_stopped()
            } else {
                self.phase.clone()
            },
            forwarded: self.forwarded,
            lines: self.lines.clone(),
        }
    }

    fn push(&mut self, line: RfidLogLine) {
        self.lines.push(line);
        if self.lines.len() > LOG_LIMIT {
            let extra = self.lines.len() - LOG_LIMIT;
            self.lines.drain(0..extra);
        }
    }

    fn record(&mut self, decision: &RfidDecision, now_secs: f64) {
        let time_ms = unix_ms(now_secs);
        match decision {
            RfidDecision::Pending => {}
            RfidDecision::Sent { card, packet } => {
                self.forwarded += 1;
                self.push(RfidLogLine::Sent {
                    time_ms,
                    card: card.clone(),
                    hex: to_hex(packet),
                });
            }
            RfidDecision::RejectedDigits { card } => self.push(RfidLogLine::Rejected {
                time_ms,
                card: card.clone(),
                reason: "digits".into(),
                length: card.len() as u32,
                expected: 0,
            }),
            RfidDecision::RejectedLength {
                card,
                length,
                expected,
            } => self.push(RfidLogLine::Rejected {
                time_ms,
                card: card.clone(),
                reason: "length".into(),
                length: *length as u32,
                expected: *expected as u32,
            }),
            RfidDecision::IgnoredRepeat { card } => {
                self.push(RfidLogLine::Ignored {
                    time_ms,
                    card: card.clone(),
                });
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct LiveRfid {
    pub settings: RfidSettings,
    pub version: u64,
}

/// Settings and the session log for one RFID endpoint. The reader thread and
/// the UI share it.
pub(crate) struct RfidShared {
    pub live: Mutex<LiveRfid>,
    activity: Mutex<ActivityInner>,
    pub dropped: Arc<AtomicU64>,
}

impl RfidShared {
    pub(crate) fn new(settings: RfidSettings) -> Self {
        Self {
            live: Mutex::new(LiveRfid { settings, version: 0 }),
            activity: Mutex::new(ActivityInner::default()),
            dropped: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn activity(&self) -> RfidActivity {
        self.activity.lock().snapshot()
    }

    pub(crate) fn clear_log(&self) {
        self.activity.lock().lines.clear();
    }
}

/// Why one listen attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListenEnd {
    /// The user stopped the source. Do not try again.
    Stopped,
    /// The hook or the worker died while the source should keep running.
    Failed { message: String },
}

/// Calls `attempt` until it stops cleanly or `stopped` becomes true.
/// A failure (including a panic) is reported and, unless the source was
/// stopped during the wait, tried again after `interval`.
pub(crate) fn supervise(
    stopped: &impl Fn() -> bool,
    interval: Duration,
    mut wait: impl FnMut(Duration) -> bool,
    mut on_failure: impl FnMut(&str),
    mut attempt: impl FnMut() -> ListenEnd,
) {
    loop {
        if stopped() {
            return;
        }
        let end = match catch_unwind(AssertUnwindSafe(&mut attempt)) {
            Ok(end) => end,
            Err(payload) => ListenEnd::Failed {
                message: panic_message(&payload),
            },
        };
        match end {
            ListenEnd::Stopped => return,
            ListenEnd::Failed { message } => {
                if stopped() {
                    return;
                }
                on_failure(&message);
                // `wait` returns false when the source is stopped mid-wait.
                if !wait(interval) {
                    return;
                }
            }
        }
    }
}

fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        format!("listener panicked: {text}")
    } else if let Some(text) = payload.downcast_ref::<String>() {
        format!("listener panicked: {text}")
    } else {
        "listener panicked".into()
    }
}

/// Sleeps `total`, in short steps. Returns false if `stopped` becomes true.
fn wait_unless_stopped(total: Duration, stopped: &impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + total;
    while !stopped() {
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
    false
}

/// Listens (on Windows) and feeds accepted packets to `emit`, which routes
/// them to the connected virtual port. A dead hook or worker is logged and
/// tried again every [`RECONNECT_INTERVAL`] until `stopped` is true.
pub(crate) fn run(
    shared: &Arc<RfidShared>,
    stopped: impl Fn() -> bool,
    emit: impl FnMut(&[u8]),
    set_connected: impl FnMut(bool),
) -> io::Result<()> {
    run_inner(shared, &stopped, emit, set_connected)
}

#[cfg(not(windows))]
fn run_inner(
    _shared: &Arc<RfidShared>,
    _stopped: &impl Fn() -> bool,
    _emit: impl FnMut(&[u8]),
    _set_connected: impl FnMut(bool),
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "RFID HID bridge listens for a keyboard only on Windows",
    ))
}

#[cfg(windows)]
fn run_inner(
    shared: &Arc<RfidShared>,
    stopped: &impl Fn() -> bool,
    mut emit: impl FnMut(&[u8]),
    set_connected: impl FnMut(bool),
) -> io::Result<()> {
    // One thread owns both closures, and they run one at a time.
    let setter = std::cell::RefCell::new(set_connected);
    supervise(
        stopped,
        RECONNECT_INTERVAL,
        |interval| wait_unless_stopped(interval, stopped),
        |message| {
            setter.borrow_mut()(false);
            note_retry(shared, message);
        },
        || listen_session(shared, stopped, &mut emit, &mut |up| setter.borrow_mut()(up)),
    );
    setter.borrow_mut()(false);
    let mut activity = shared.activity.lock();
    activity.listening = false;
    activity.phase = phase_stopped();
    Ok(())
}

#[cfg(windows)]
fn note_retry(shared: &RfidShared, message: &str) {
    let mut activity = shared.activity.lock();
    activity.listening = false;
    activity.phase = "reconnecting".into();
    activity.push(RfidLogLine::Info {
        time_ms: unix_ms(now_unix_secs()),
        message: "reconnecting".into(),
        detail: message.to_string(),
    });
}

/// One attempt: install the hook and read until it dies or the user stops.
#[cfg(windows)]
fn listen_session(
    shared: &RfidShared,
    stopped: &impl Fn() -> bool,
    emit: &mut impl FnMut(&[u8]),
    set_connected: &mut impl FnMut(bool),
) -> ListenEnd {
    let mut active = match parse_settings(Some(&shared.live.lock().settings)) {
        Ok(active) => active,
        Err(message) => return ListenEnd::Failed { message },
    };
    let mut version = shared.live.lock().version;
    let mut filter = RfidFilter::new();
    let session = match crate::rfid_hook::listen(Arc::clone(&shared.dropped)) {
        Ok(session) => session,
        Err(error) => {
            return ListenEnd::Failed {
                message: error.to_string(),
            };
        }
    };
    set_connected(true);
    {
        let mut activity = shared.activity.lock();
        activity.listening = true;
        activity.phase = "listening".into();
        activity.push(RfidLogLine::Info {
            time_ms: unix_ms(now_unix_secs()),
            message: "listening".into(),
            detail: String::new(),
        });
    }
    let mut seen_dropped = 0_u64;

    while !stopped() {
        {
            let live = shared.live.lock();
            if live.version != version {
                version = live.version;
                if let Ok(next) = parse_settings(Some(&live.settings)) {
                    active = next;
                    // A half-read card must not be judged under the new rules.
                    filter.clear_buffer();
                }
            }
        }
        let dropped = shared.dropped.load(Ordering::Relaxed);
        if dropped != seen_dropped {
            seen_dropped = dropped;
            shared.activity.lock().push(RfidLogLine::Info {
                time_ms: unix_ms(now_unix_secs()),
                message: "queue".into(),
                detail: String::new(),
            });
        }
        let key = match session.recv_timeout(Duration::from_millis(50)) {
            Ok(key) => key,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                if stopped() {
                    return ListenEnd::Stopped;
                }
                let detail = session.failure();
                let message = if detail.is_empty() {
                    "keyboard hook thread ended".into()
                } else {
                    detail
                };
                return ListenEnd::Failed { message };
            }
        };
        let Some(name) = logical_key(key.vk, key.shift, key.caps) else {
            continue;
        };
        let decision = filter.on_key(&active, &name, key.unix_secs);
        if let RfidDecision::Sent { packet, .. } = &decision {
            emit(packet);
        }
        shared.activity.lock().record(&decision, key.unix_secs);
    }
    ListenEnd::Stopped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ActiveRfid {
        parse_settings(Some(&RfidSettings::default())).unwrap()
    }

    fn custom(
        prefix: &str,
        suffix: &str,
        len: &str,
        digits: bool,
        interval: &str,
        cooldown: &str,
    ) -> ActiveRfid {
        parse_settings(Some(&RfidSettings {
            prefix_hex: prefix.into(),
            suffix_hex: suffix.into(),
            card_length: len.into(),
            only_digits: digits,
            max_key_interval: interval.into(),
            cooldown: cooldown.into(),
        }))
        .unwrap()
    }

    /// Types `card` then Enter. `step` is the gap between keys, in seconds.
    /// The Enter is what the caller asserts on; the digits only fill the buffer.
    fn swipe(filter: &mut RfidFilter, cfg: &ActiveRfid, card: &str, t0: f64, step: f64) -> RfidDecision {
        for (i, ch) in card.chars().enumerate() {
            filter.on_key(cfg, &ch.to_string(), t0 + i as f64 * step);
        }
        filter.on_key(cfg, "enter", t0 + card.len() as f64 * step)
    }

    const T0: f64 = 1_700_000_000.0;

    #[test]
    fn default_packet_is_stx_card_etx() {
        let packet = preview_packet(&RfidSettings::default()).unwrap();
        assert_eq!(to_hex(&packet), "02 30 31 32 33 34 35 36 37 38 39 03");
        assert_eq!(packet, b"\x020123456789\x03");
    }

    #[test]
    fn hex_ignores_whitespace_and_accepts_empty() {
        let active = custom("  0 2  ", "03\n", "4", true, "0.05", "0.8");
        assert_eq!(active.prefix, vec![0x02]);
        assert_eq!(active.suffix, vec![0x03]);
        assert_eq!(
            build_packet(&active.prefix, "1234", &active.suffix),
            b"\x021234\x03"
        );
        let bare = custom("", "", "0", false, "0.05", "0");
        assert_eq!(build_packet(&bare.prefix, "AB", &bare.suffix), b"AB");
    }

    #[test]
    fn invalid_settings_are_rejected() {
        assert!(
            parse_settings(Some(&RfidSettings {
                prefix_hex: "0".into(),
                ..RfidSettings::default()
            }))
            .is_err()
        );
        assert!(
            parse_settings(Some(&RfidSettings {
                prefix_hex: "zz".into(),
                ..RfidSettings::default()
            }))
            .is_err()
        );
        assert!(
            parse_settings(Some(&RfidSettings {
                suffix_hex: "0g".into(),
                ..RfidSettings::default()
            }))
            .is_err()
        );
        assert!(
            parse_settings(Some(&RfidSettings {
                card_length: "-1".into(),
                ..RfidSettings::default()
            }))
            .is_err()
        );
        assert!(
            parse_settings(Some(&RfidSettings {
                card_length: "10.0".into(),
                ..RfidSettings::default()
            }))
            .is_err()
        );
        assert!(
            parse_settings(Some(&RfidSettings {
                max_key_interval: "0".into(),
                ..RfidSettings::default()
            }))
            .is_err()
        );
        assert!(
            parse_settings(Some(&RfidSettings {
                cooldown: "-0.1".into(),
                ..RfidSettings::default()
            }))
            .is_err()
        );
        assert!(
            parse_settings(Some(&RfidSettings {
                cooldown: "0".into(),
                ..RfidSettings::default()
            }))
            .is_ok()
        );
        assert!(parse_settings(None).is_ok());
    }

    #[test]
    fn fast_digits_are_forwarded_once() {
        let mut filter = RfidFilter::new();
        let active = cfg();
        let decision = swipe(&mut filter, &active, "0123456789", T0, 0.01);
        match decision {
            RfidDecision::Sent { card, packet } => {
                assert_eq!(card, "0123456789");
                assert_eq!(packet, b"\x020123456789\x03");
            }
            other => panic!("expected send, got {other:?}"),
        }
    }

    #[test]
    fn gap_above_interval_clears_silently_and_exact_interval_does_not() {
        let active = cfg();
        let mut filter = RfidFilter::new();
        // 0.05 is not greater than 0.05, so both digits stay.
        filter.on_key(&active, "1", T0);
        filter.on_key(&active, "2", T0 + 0.05);
        // The next digit is late: the buffer drops "12" with no decision, then keeps "3".
        assert_eq!(
            filter.on_key(&active, "3", T0 + 0.05 + 0.051),
            RfidDecision::Pending
        );
        // Enter is also late, so "3" is cleared and the Enter sees an empty buffer.
        assert_eq!(
            filter.on_key(&active, "enter", T0 + 0.05 + 0.051 + 0.2),
            RfidDecision::Pending
        );

        // A human typing slower than the interval never builds a card.
        let mut human = RfidFilter::new();
        for (i, ch) in "hello".chars().enumerate() {
            assert_eq!(
                human.on_key(&active, &ch.to_string(), T0 + i as f64 * 0.2),
                RfidDecision::Pending
            );
        }
        assert_eq!(
            human.on_key(&active, "enter", T0 + 5.0 * 0.2),
            RfidDecision::Pending
        );
    }

    #[test]
    fn length_and_digits_are_checked_in_python_order() {
        let active = cfg();
        let mut filter = RfidFilter::new();
        // Non-digits are rejected before the length check.
        match swipe(&mut filter, &active, "abcdefghij", T0, 0.01) {
            RfidDecision::RejectedDigits { card } => assert_eq!(card, "abcdefghij"),
            other => panic!("expected digits reject, got {other:?}"),
        }
        match swipe(&mut filter, &active, "12345", T0 + 10.0, 0.01) {
            RfidDecision::RejectedLength {
                card,
                length,
                expected,
            } => {
                assert_eq!(card, "12345");
                assert_eq!(length, 5);
                assert_eq!(expected, 10);
            }
            other => panic!("expected length reject, got {other:?}"),
        }
        // Wrong length of non-digits is still a digits reject.
        match swipe(&mut filter, &active, "abc", T0 + 20.0, 0.01) {
            RfidDecision::RejectedDigits { card } => assert_eq!(card, "abc"),
            other => panic!("expected digits reject, got {other:?}"),
        }
    }

    #[test]
    fn unlimited_length_and_non_digits_can_send() {
        let active = custom("02", "03", "0", false, "0.05", "0.8");
        let mut filter = RfidFilter::new();
        match swipe(&mut filter, &active, "AB-12", T0, 0.01) {
            RfidDecision::Sent { card, packet } => {
                assert_eq!(card, "AB-12");
                assert_eq!(packet, b"\x02AB-12\x03");
            }
            other => panic!("expected send, got {other:?}"),
        }
    }

    #[test]
    fn cooldown_ignores_any_card_until_the_window_ends() {
        // Integer timestamps stay exact in f64. A swipe with step 0 still
        // stays inside the key-gap window, because the gap is zero.
        let active = cfg();
        let mut filter = RfidFilter::new();
        assert!(matches!(
            swipe(&mut filter, &active, "0123456789", 10.0, 0.0),
            RfidDecision::Sent { .. }
        ));
        // A different card inside 0.8 s is still a repeat.
        match swipe(&mut filter, &active, "9876543210", 10.5, 0.0) {
            RfidDecision::IgnoredRepeat { card } => assert_eq!(card, "9876543210"),
            other => panic!("expected ignore, got {other:?}"),
        }
        // The ignored swipe does not move the cooldown. 11.0 is one second
        // after the accepted Enter, which is not `< 0.8`.
        match swipe(&mut filter, &active, "0123456789", 11.0, 0.0) {
            RfidDecision::Sent { card, .. } => assert_eq!(card, "0123456789"),
            other => panic!("expected send after the cooldown, got {other:?}"),
        }

        // Cooldown of exactly 1 s: a gap of exactly 1.0 is outside the window (`<`).
        let exact = custom("02", "03", "2", true, "0.05", "1");
        let mut filter = RfidFilter::new();
        assert!(matches!(
            swipe(&mut filter, &exact, "12", 20.0, 0.0),
            RfidDecision::Sent { .. }
        ));
        assert!(matches!(
            swipe(&mut filter, &exact, "34", 21.0, 0.0),
            RfidDecision::Sent { .. }
        ));
        assert!(matches!(
            swipe(&mut filter, &exact, "56", 21.5, 0.0),
            RfidDecision::IgnoredRepeat { .. }
        ));
    }

    #[test]
    fn clear_buffer_drops_a_partial_card_and_keeps_the_cooldown() {
        let active = cfg();
        let mut filter = RfidFilter::new();
        assert!(matches!(
            swipe(&mut filter, &active, "0123456789", 10.0, 0.0),
            RfidDecision::Sent { .. }
        ));
        filter.on_key(&active, "1", 10.2);
        filter.on_key(&active, "2", 10.21);
        filter.clear_buffer();
        // The partial card is gone, so Enter is silent. The cooldown still holds.
        assert_eq!(filter.on_key(&active, "enter", 10.22), RfidDecision::Pending);
        match swipe(&mut filter, &active, "0123456789", 10.4, 0.0) {
            RfidDecision::IgnoredRepeat { .. } => {}
            other => panic!("cooldown should still apply, got {other:?}"),
        }
    }

    #[test]
    fn zero_cooldown_never_suppresses() {
        let active = custom("02", "03", "2", true, "0.05", "0");
        let mut filter = RfidFilter::new();
        assert!(matches!(
            swipe(&mut filter, &active, "12", T0, 0.01),
            RfidDecision::Sent { .. }
        ));
        assert!(matches!(
            swipe(&mut filter, &active, "34", T0 + 0.03, 0.001),
            RfidDecision::Sent { .. }
        ));
    }

    #[test]
    fn return_and_modifiers_match_the_hook_names() {
        let active = custom("02", "03", "2", true, "0.05", "0");
        let mut filter = RfidFilter::new();
        filter.on_key(&active, "1", T0);
        // A modifier updates the clock but is not part of the card.
        assert_eq!(filter.on_key(&active, "shift", T0 + 0.01), RfidDecision::Pending);
        filter.on_key(&active, "2", T0 + 0.02);
        match filter.on_key(&active, "return", T0 + 0.03) {
            RfidDecision::Sent { card, .. } => assert_eq!(card, "12"),
            other => panic!("expected send, got {other:?}"),
        }
    }

    #[test]
    fn non_ascii_card_bytes_are_replaced() {
        assert_eq!(build_packet(b"\x02", "AéB", b"\x03"), b"\x02A?B\x03");
    }

    #[test]
    fn logical_keys_cover_digits_letters_and_enter() {
        assert_eq!(logical_key(0x30, false, false).as_deref(), Some("0"));
        assert_eq!(logical_key(0x31, true, false).as_deref(), Some("!"));
        assert_eq!(logical_key(0x41, false, false).as_deref(), Some("a"));
        assert_eq!(logical_key(0x41, true, false).as_deref(), Some("A"));
        assert_eq!(logical_key(0x41, false, true).as_deref(), Some("A"));
        assert_eq!(logical_key(0x41, true, true).as_deref(), Some("a"));
        assert_eq!(logical_key(0x0D, false, false).as_deref(), Some("enter"));
        assert_eq!(logical_key(0x60, false, false).as_deref(), Some("0"));
        assert_eq!(logical_key(0x69, false, false).as_deref(), Some("9"));
        assert_eq!(logical_key(0x20, false, false).as_deref(), Some(" "));
        assert_eq!(logical_key(0x10, false, false).as_deref(), Some("shift"));
        assert_eq!(logical_key(0xFF, false, false), None);
    }

    #[test]
    fn log_keeps_the_latest_hundred_and_counts_sends() {
        let shared = RfidShared::new(RfidSettings::default());
        let active = cfg();
        let mut filter = RfidFilter::new();
        for i in 0..120 {
            let card = format!("{i:010}");
            let t = T0 + i as f64 * 2.0;
            let decision = swipe(&mut filter, &active, &card, t, 0.001);
            shared.activity.lock().record(&decision, t + 0.01);
        }
        let activity = shared.activity();
        assert_eq!(activity.forwarded, 120);
        assert_eq!(activity.lines.len(), 100);
        match activity.lines.first() {
            Some(RfidLogLine::Sent { card, .. }) => assert_eq!(card, "0000000020"),
            other => panic!("expected the 21st send to be the oldest kept line, got {other:?}"),
        }
        shared.clear_log();
        let cleared = shared.activity();
        assert!(cleared.lines.is_empty());
        assert_eq!(cleared.forwarded, 120);
        assert_eq!(shared.dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn multi_byte_prefix_is_kept() {
        let active = custom("02 03", "0d0a", "1", true, "0.05", "0");
        let mut filter = RfidFilter::new();
        match swipe(&mut filter, &active, "7", T0, 0.01) {
            RfidDecision::Sent { packet, .. } => assert_eq!(packet, b"\x02\x037\r\n"),
            other => panic!("expected send, got {other:?}"),
        }
    }

    #[test]
    fn saved_settings_round_trip_through_the_engine() {
        use std::sync::Arc;

        use crate::driver::demo::DemoDriver;
        use crate::engine::Engine;
        use crate::model::{
            CreateHubRequest, EndpointRequest, EndpointSpec, HubKind, ReplayFormat, ReplaySettings,
        };

        let engine = Engine::new(Arc::new(DemoDriver::new()), None);
        let request = CreateHubRequest {
            name: "eAttendance".into(),
            kind: HubKind::Split,
            master: EndpointRequest::Replay {
                settings: ReplaySettings {
                    path: String::new(),
                    format: ReplayFormat::RfidHid,
                    gps: None,
                    rfid: Some(Box::new(RfidSettings::default())),
                    repeat: true,
                    timestamped: false,
                    bytes_per_second: 480,
                    cycle_ms: 1000,
                    lines_per_cycle: 1,
                },
            },
            members: vec![EndpointRequest::NewVirtual { name: "COM4".into() }],
            autostart: true,
            start: false,
        };
        let view = engine.create_hub(request).unwrap();
        let id = view.spec.id.clone();
        match &view.spec.master.spec {
            EndpointSpec::Replay { settings } => {
                assert!(settings.format.is_rfid());
                assert_eq!(settings.rfid.as_ref().unwrap().cooldown, "0.8");
            }
            other => panic!("expected the RFID source, got {other:?}"),
        }
        assert!(view.spec.autostart);
        let bad = RfidSettings {
            prefix_hex: "0".into(),
            ..RfidSettings::default()
        };
        assert!(engine.update_rfid(&id, 0, bad).is_err());
        let next = RfidSettings {
            card_length: "8".into(),
            only_digits: false,
            ..RfidSettings::default()
        };
        let view = engine.update_rfid(&id, 0, next).unwrap();
        match &view.spec.master.spec {
            EndpointSpec::Replay { settings } => {
                let rfid = settings.rfid.as_ref().unwrap();
                assert_eq!(rfid.card_length, "8");
                assert!(!rfid.only_digits);
            }
            other => panic!("expected the RFID source, got {other:?}"),
        }
    }

    #[test]
    fn a_failed_listen_retries_after_three_seconds_until_it_stops() {
        assert_eq!(RECONNECT_INTERVAL, Duration::from_secs(3));
        let mut attempts = 0;
        let mut waits = Vec::new();
        let mut failures = Vec::new();
        supervise(
            &|| false,
            RECONNECT_INTERVAL,
            |interval| {
                waits.push(interval);
                true
            },
            |message| failures.push(message.to_string()),
            || {
                attempts += 1;
                if attempts < 3 {
                    ListenEnd::Failed {
                        message: format!("hook died {attempts}"),
                    }
                } else {
                    ListenEnd::Stopped
                }
            },
        );
        assert_eq!(attempts, 3);
        assert_eq!(waits, vec![RECONNECT_INTERVAL, RECONNECT_INTERVAL]);
        assert_eq!(failures, vec!["hook died 1".to_string(), "hook died 2".into()]);
    }

    #[test]
    fn stopping_does_not_retry_and_a_panic_does() {
        let mut attempts = 0;
        supervise(
            &|| false,
            RECONNECT_INTERVAL,
            |_| true,
            |_| {},
            || {
                attempts += 1;
                if attempts == 1 {
                    panic!("hook thread exploded");
                }
                ListenEnd::Stopped
            },
        );
        assert_eq!(attempts, 2);

        let mut ran = false;
        supervise(
            &|| true,
            RECONNECT_INTERVAL,
            |_| panic!("should not wait"),
            |_| panic!("should not log a failure"),
            || {
                ran = true;
                ListenEnd::Stopped
            },
        );
        assert!(!ran);

        let mut attempts = 0;
        let mut waited = false;
        supervise(
            &|| false,
            RECONNECT_INTERVAL,
            |_| {
                waited = true;
                false
            },
            |message| assert_eq!(message, "channel disconnected"),
            || {
                attempts += 1;
                ListenEnd::Failed {
                    message: "channel disconnected".into(),
                }
            },
        );
        assert_eq!(attempts, 1);
        assert!(waited);
    }

    #[cfg(not(windows))]
    #[test]
    fn running_on_this_platform_reports_that_the_hook_needs_windows() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use crate::driver::demo::DemoDriver;
        use crate::engine::Engine;
        use crate::model::{CreateHubRequest, EndpointRequest, HubKind, ReplayFormat, ReplaySettings};

        let engine = Engine::new(Arc::new(DemoDriver::new()), None);
        let view = engine
            .create_hub(CreateHubRequest {
                name: "eAttendance".into(),
                kind: HubKind::Split,
                master: EndpointRequest::Replay {
                    settings: ReplaySettings {
                        path: String::new(),
                        format: ReplayFormat::RfidHid,
                        gps: None,
                        rfid: Some(Box::new(RfidSettings::default())),
                        repeat: true,
                        timestamped: false,
                        bytes_per_second: 480,
                        cycle_ms: 1000,
                        lines_per_cycle: 1,
                    },
                },
                members: vec![EndpointRequest::NewVirtual { name: "COM4".into() }],
                autostart: false,
                start: true,
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let error = engine.hubs()[0].status.endpoints[0].last_error.clone();
            if error.as_deref().is_some_and(|text| text.contains("Windows")) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "reader did not report the platform limit: {error:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = view;
    }
}
