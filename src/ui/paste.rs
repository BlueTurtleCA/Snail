//! Paste coalescing for terminals that replay the clipboard as key events.
//!
//! Bracketed paste (crossterm's `Event::Paste`) only works on Unix: on
//! Windows, crossterm reads console input records and the terminal injects
//! the clipboard one key at a time — newlines included, which would submit
//! the message mid-paste. This module detects the difference by arrival
//! rate: a burst of rapid keys is buffered and inserted as one block; an
//! Enter inside a burst becomes a newline instead of a submit.
//!
//! The arrival-rate signal is subtler than "pastes are instantaneous" on
//! Windows: a real-session key log shows Windows Terminal delivering a paste
//! in waves — events within a wave are 0–8 ms apart, but consecutive waves
//! are separated by 27–64 ms pauses. Human typing in the same session
//! measured 112–269 ms between keys. The threshold must therefore cover the
//! inter-wave pauses, not just the intra-wave rate, which is why it sits
//! well above the intra-wave rate.
//!
//! The gaps are measured when events are *read*, so the event loop must
//! drain the input queue without inter-key pacing (a fixed sleep per event
//! would space a burst's reads beyond [`PASTE_GAP`] and defeat detection).

use std::time::{Duration, Instant};

/// Keys arriving within this gap of the previous key are part of the same
/// paste burst. Windows Terminal delivers pastes in waves (events 0–8 ms
/// apart within a wave, 27–64 ms pauses between waves, measured from a
/// real-session key log), while human typing in the same session measured
/// 112–269 ms between keys — so 80 ms spans the inter-wave pauses with
/// headroom while staying below typical inter-key typing intervals.
pub const PASTE_GAP: Duration = Duration::from_millis(80);

/// Whether an event arriving `gap_ms` after the previous one continues the
/// burst (pure, so the gap logic is unit-testable).
pub fn is_rapid(prev_gap_ms: Option<u128>) -> bool {
    match prev_gap_ms {
        Some(gap) => gap < PASTE_GAP.as_millis(),
        None => false,
    }
}

/// Tracks a burst of rapidly-arriving characters.
#[derive(Debug, Default)]
pub struct PasteCoalescer {
    last: Option<Instant>,
    buffer: String,
}

impl PasteCoalescer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the arrival of a key event and returns whether it continues
    /// the current paste burst (i.e. arrived within [`PASTE_GAP`] of the
    /// previous event).
    pub fn tick(&mut self) -> bool {
        let rapid = is_rapid(self.since_last_ms());
        self.last = Some(Instant::now());
        rapid
    }

    /// Milliseconds since the last ticked event (`None` if never ticked).
    pub fn since_last_ms(&self) -> Option<u128> {
        self.last.map(|t| t.elapsed().as_millis())
    }

    /// Appends a character to the burst buffer.
    pub fn push_char(&mut self, c: char) {
        self.buffer.push(c);
    }

    /// Whether the burst buffer holds anything.
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// The buffered characters (for rendering/tests).
    pub fn buffer(&self) -> &str {
        &self.buffer
    }

    /// Takes (and clears) the buffered characters.
    pub fn take(&mut self) -> String {
        std::mem::take(&mut self.buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_event_is_never_rapid() {
        assert!(!is_rapid(None));
    }

    #[test]
    fn gaps_within_the_limit_are_rapid() {
        let limit = PASTE_GAP.as_millis();
        assert!(is_rapid(Some(0)));
        assert!(is_rapid(Some(limit - 1)));
    }

    #[test]
    fn gaps_at_or_beyond_the_limit_are_not_rapid() {
        let limit = PASTE_GAP.as_millis();
        assert!(!is_rapid(Some(limit)));
        assert!(!is_rapid(Some(5000)));
    }

    #[test]
    fn buffer_takes_and_clears() {
        let mut coalescer = PasteCoalescer::new();
        assert!(coalescer.is_empty());
        coalescer.push_char('h');
        coalescer.push_char('i');
        assert_eq!(coalescer.buffer(), "hi");
        assert_eq!(coalescer.take(), "hi");
        assert!(coalescer.is_empty());
        assert_eq!(coalescer.take(), "");
    }
}
