//! Watches a Sunshine session's captures and ends the lease when they all stop.
//!
//! Sunshine cannot tell riri that a client disconnected: `undo` only fires when the application
//! stops, and `resume` is not a new `do`. So the compositor watches its own cast list instead. The
//! rules are deliberately asymmetric:
//!
//! * a matching stream that stops is not a disconnect — the client may re-open it a moment later,
//!   so the last matching stream stopping starts a short grace period;
//! * if nothing matched within the startup deadline, the session never really started streaming, and
//!   the display is locked and shielded rather than guessing;
//! * a paused capture still looks like a live stream, so it must never be read as "the client is
//!   gone AND the desktop may come back".
//!
//! All timing goes through an injected clock so the tests do not sleep.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use crate::remote::{Generation, RemoteOwner};

/// One live cast as the watcher sees it: stream id, target output name, and the capturing PID when
/// the protocol reports one.
pub type CastEntry = (u64, String, Option<u32>);

/// How long the last matching stream may stay stopped before the session is considered over.
pub const DISCONNECT_GRACE: Duration = Duration::from_secs(3);

/// How long a session may run without ever producing a matching stream.
pub const FIRST_STREAM_DEADLINE: Duration = Duration::from_secs(15);

/// What the watcher decided this poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchOutcome {
    /// Nothing to do.
    Idle,
    /// A matching stream is live.
    Streaming,
    /// The grace period elapsed with no matching stream; the session should end.
    Disconnected,
    /// No matching stream ever appeared within the deadline.
    NeverStarted,
    /// The tracked process is gone.
    ProcessGone,
}

/// Per-session cast tracking.
#[derive(Debug)]
pub struct CastWatcher {
    generation: Generation,
    owner: RemoteOwner,
    /// Output name the session is supposed to be capturing.
    output: String,
    /// PID of the Sunshine main process, once known.
    pid: Option<u32>,
    /// Stream ids currently observed for this session.
    live: BTreeSet<u64>,
    /// Stream ids that were observed at least once and have since stopped.
    seen_any: bool,
    started_at: Instant,
    /// When the last matching stream stopped, if none is live right now.
    stopped_at: Option<Instant>,
}

impl CastWatcher {
    pub fn new(
        generation: Generation,
        owner: RemoteOwner,
        output: String,
        pid: Option<u32>,
        now: Instant,
    ) -> Self {
        Self {
            generation,
            owner,
            output,
            pid,
            live: BTreeSet::new(),
            seen_any: false,
            started_at: now,
            stopped_at: None,
        }
    }

    pub fn generation(&self) -> Generation {
        self.generation
    }

    pub fn output(&self) -> &str {
        &self.output
    }

    pub fn seen_any(&self) -> bool {
        self.seen_any
    }

    pub fn live_streams(&self) -> &BTreeSet<u64> {
        &self.live
    }

    /// Feeds the current cast list and decides what it means.
    ///
    /// `casts` is every live cast as `(stream_id, target_output_name, pid)`; filtering happens here
    /// so callers do not have to reimplement "which cast belongs to this session".
    pub fn observe(
        &mut self,
        casts: &[CastEntry],
        process_alive: bool,
        now: Instant,
    ) -> WatchOutcome {
        if !process_alive {
            return WatchOutcome::ProcessGone;
        }

        let matching: BTreeSet<u64> = casts
            .iter()
            .filter(|(_, output, pid)| {
                // Target must be the leased screen, and when Sunshine reported a PID the cast must
                // come from that process: a different app capturing the same screen is not ours.
                output == &self.output
                    && match (self.pid, pid) {
                        (Some(wanted), Some(actual)) => wanted == *actual,
                        // Sunshine's wlr capture does not always report a PID; when it does not,
                        // the output name is the only discriminator available.
                        (_, None) => true,
                        (None, Some(_)) => true,
                    }
            })
            .map(|(stream_id, _, _)| *stream_id)
            .collect();

        if !matching.is_empty() {
            self.seen_any = true;
            self.live = matching;
            self.stopped_at = None;
            return WatchOutcome::Streaming;
        }

        // Nothing matches now.
        if self.seen_any {
            // A previously seen stream went away: start or continue the grace period.
            let stopped_at = *self.stopped_at.get_or_insert(now);
            self.live.clear();
            if now.duration_since(stopped_at) >= DISCONNECT_GRACE {
                return WatchOutcome::Disconnected;
            }
            return WatchOutcome::Idle;
        }

        self.live.clear();
        if now.duration_since(self.started_at) >= FIRST_STREAM_DEADLINE {
            return WatchOutcome::NeverStarted;
        }
        WatchOutcome::Idle
    }

    /// Records the Sunshine main PID once it is known.
    pub fn set_pid(&mut self, pid: u32) {
        self.pid = Some(pid);
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// True when this watcher is for the given owner and generation.
    pub fn matches(&self, owner: &RemoteOwner, generation: Generation) -> bool {
        self.generation == generation && &self.owner == owner
    }
}

/// What to do about stale Sunshine captures whose session has been revoked.
///
/// After a session ends, Sunshine may still hold a wlr-screencopy; until a new `do` arrives, only
/// frames without desktop content are allowed, so a client that reconnects on its own does not see
/// the desktop the user thought was hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleCapturePolicy {
    /// No lease and no live session: a black frame is the only thing this capture may receive.
    BlackFrameOnly,
    /// A live session owns this output; deliver normally.
    Allowed,
}

impl StaleCapturePolicy {
    /// Decides the policy for a capture on `output` from a process with `pid`.
    pub fn for_capture(
        leased: Option<(&RemoteOwner, Generation)>,
        stale_pid: Option<u32>,
        stale_since_do: bool,
    ) -> Self {
        if leased.is_some() {
            return Self::Allowed;
        }
        if stale_pid.is_some() && stale_since_do {
            // A previously identified Sunshine process asking for frames without a live lease gets
            // black frames only.
            return Self::BlackFrameOnly;
        }
        // No identified stale Sunshine process: leave ordinary capture alone.
        Self::Allowed
    }

    pub fn black_frame_only(self) -> bool {
        matches!(self, Self::BlackFrameOnly)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> RemoteOwner {
        RemoteOwner::Sunshine {
            invocation: "inv".to_owned(),
        }
    }

    fn watcher(now: Instant) -> CastWatcher {
        CastWatcher::new(
            Generation::for_tests(1),
            owner(),
            "sunshine".to_owned(),
            Some(1234),
            now,
        )
    }

    fn casts(entries: &[(u64, &str, Option<u32>)]) -> Vec<(u64, String, Option<u32>)> {
        entries
            .iter()
            .map(|(id, output, pid)| (*id, (*output).to_owned(), *pid))
            .collect()
    }

    #[test]
    fn a_matching_stream_counts_as_streaming() {
        let now = Instant::now();
        let mut watcher = watcher(now);
        let outcome = watcher.observe(&casts(&[(7, "sunshine", Some(1234))]), true, now);
        assert_eq!(outcome, WatchOutcome::Streaming);
        assert!(watcher.seen_any());
        assert_eq!(watcher.live_streams().len(), 1);
    }

    #[test]
    fn another_process_on_the_same_output_is_ignored() {
        let now = Instant::now();
        let mut watcher = watcher(now);
        // Same output, different PID: not our session.
        let outcome = watcher.observe(&casts(&[(7, "sunshine", Some(9999))]), true, now);
        assert_eq!(outcome, WatchOutcome::Idle);
        assert!(!watcher.seen_any());
    }

    #[test]
    fn another_output_from_our_process_is_ignored() {
        let now = Instant::now();
        let mut watcher = watcher(now);
        let outcome = watcher.observe(&casts(&[(7, "DP-1", Some(1234))]), true, now);
        assert_eq!(outcome, WatchOutcome::Idle);
        assert!(!watcher.seen_any());
    }

    #[test]
    fn stopping_one_of_two_streams_keeps_the_session_alive() {
        let now = Instant::now();
        let mut watcher = watcher(now);

        watcher.observe(
            &casts(&[(7, "sunshine", Some(1234)), (8, "sunshine", Some(1234))]),
            true,
            now,
        );
        assert_eq!(watcher.live_streams().len(), 2);

        // One stops; the other remains, so this is not a disconnect.
        let later = now + Duration::from_secs(10);
        let outcome = watcher.observe(&casts(&[(8, "sunshine", Some(1234))]), true, later);
        assert_eq!(outcome, WatchOutcome::Streaming);
        assert_eq!(watcher.live_streams().len(), 1);
    }

    #[test]
    fn all_streams_stopping_ends_the_session_after_the_grace_period() {
        let now = Instant::now();
        let mut watcher = watcher(now);
        watcher.observe(&casts(&[(7, "sunshine", Some(1234))]), true, now);

        // The stream stops: not a disconnect yet.
        let stopped = now + Duration::from_secs(5);
        assert_eq!(
            watcher.observe(&[], true, stopped),
            WatchOutcome::Idle,
            "a just-stopped stream must not end the session"
        );

        // Just before the grace period expires it is still not a disconnect.
        let almost = stopped + DISCONNECT_GRACE - Duration::from_millis(1);
        assert_eq!(watcher.observe(&[], true, almost), WatchOutcome::Idle);

        // At the deadline it is.
        let expired = stopped + DISCONNECT_GRACE;
        assert_eq!(
            watcher.observe(&[], true, expired),
            WatchOutcome::Disconnected
        );
    }

    #[test]
    fn a_stream_that_comes_back_cancels_the_disconnect() {
        let now = Instant::now();
        let mut watcher = watcher(now);
        watcher.observe(&casts(&[(7, "sunshine", Some(1234))]), true, now);

        let stopped = now + Duration::from_secs(1);
        assert_eq!(watcher.observe(&[], true, stopped), WatchOutcome::Idle);

        // Back within the grace period.
        let returned = stopped + Duration::from_secs(1);
        assert_eq!(
            watcher.observe(&casts(&[(9, "sunshine", Some(1234))]), true, returned),
            WatchOutcome::Streaming
        );

        // And the grace period has been reset, so a later stop starts over.
        let stopped_again = returned + Duration::from_secs(1);
        assert_eq!(
            watcher.observe(&[], true, stopped_again),
            WatchOutcome::Idle
        );
    }

    #[test]
    fn never_seeing_a_stream_ends_the_session_at_the_deadline() {
        let now = Instant::now();
        let mut watcher = watcher(now);

        // Nothing yet, but still inside the deadline.
        let early = now + FIRST_STREAM_DEADLINE - Duration::from_millis(1);
        assert_eq!(watcher.observe(&[], true, early), WatchOutcome::Idle);

        let late = now + FIRST_STREAM_DEADLINE;
        assert_eq!(
            watcher.observe(&[], true, late),
            WatchOutcome::NeverStarted
        );
    }

    #[test]
    fn a_dead_process_ends_the_session_immediately() {
        let now = Instant::now();
        let mut watcher = watcher(now);
        watcher.observe(&casts(&[(7, "sunshine", Some(1234))]), true, now);

        // No grace period: a dead main process is unambiguous.
        assert_eq!(
            watcher.observe(&casts(&[(7, "sunshine", Some(1234))]), false, now),
            WatchOutcome::ProcessGone
        );
    }

    #[test]
    fn a_unknown_pid_still_matches_on_the_output() {
        let now = Instant::now();
        let mut watcher = CastWatcher::new(
            Generation::for_tests(2),
            owner(),
            "sunshine".to_owned(),
            None,
            now,
        );
        // Sunshine's wlr path does not always report a PID.
        let outcome = watcher.observe(&casts(&[(7, "sunshine", None)]), true, now);
        assert_eq!(outcome, WatchOutcome::Streaming);
    }

    #[test]
    fn a_paused_capture_looks_live_and_never_triggers_a_restore() {
        // A paused capture still appears in the cast list, so the watcher reports streaming. This is
        // the case the plan calls out: we must not treat a stalled client as a disconnect and
        // bring the physical screens back.
        let now = Instant::now();
        let mut watcher = watcher(now);
        watcher.observe(&casts(&[(7, "sunshine", Some(1234))]), true, now);

        let much_later = now + Duration::from_secs(600);
        assert_eq!(
            watcher.observe(&casts(&[(7, "sunshine", Some(1234))]), true, much_later),
            WatchOutcome::Streaming
        );
    }

    #[test]
    fn owner_and_generation_identify_the_watcher() {
        let now = Instant::now();
        let watcher = watcher(now);
        assert!(watcher.matches(&owner(), Generation::for_tests(1)));
        assert!(!watcher.matches(&owner(), Generation::for_tests(2)));
        assert!(!watcher.matches(
            &RemoteOwner::Sunshine {
                invocation: "other".to_owned()
            },
            Generation::for_tests(1)
        ));
    }

    #[test]
    fn stale_sunshine_capture_without_a_lease_gets_black_frames_only() {
        assert!(StaleCapturePolicy::for_capture(None, Some(1234), true).black_frame_only());
        // With a live lease, the capture is legitimate.
        assert!(!StaleCapturePolicy::for_capture(
            Some((&owner(), Generation::for_tests(1))),
            Some(1234),
            true
        )
        .black_frame_only());
        // An unidentified process is left alone: we only restrict a process we know is Sunshine's
        // and only after it lost its lease.
        assert!(!StaleCapturePolicy::for_capture(None, None, true).black_frame_only());
    }
}
