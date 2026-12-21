//! Remote session ownership for riri (remote-niri).
//!
//! A *lease* answers one question the rest of the compositor cannot: who may restore which
//! remote session. Sunshine's `global_prep_cmd` `do`/`undo` pair, the portal's
//! ScreenCast+RemoteDesktop session, and riri's own display protection all mutate the same
//! outputs, so exactly one of them may own a control/privacy lease at a time. A lease is a
//! single-threaded object driven by the calloop main thread; asynchronous work only ever carries
//! a [`Generation`] and is discarded when it is no longer current.
//!
//! Plain read-only casting (a normal screen share with no input and no private screen) never
//! creates a lease and keeps its existing behavior.

pub mod display;
pub mod display_guard;
pub mod eis;
pub mod input;
pub mod service;
pub mod synthetic;
pub mod watch;

use std::fmt;
use std::sync::Arc;

pub use display::{DisplayError, DisplayMode};

/// Monotonic lease generation.
///
/// Every asynchronous completion is tagged with the generation that started it, so a late reply
/// from a session that already ended cannot touch the current one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Generation(u64);

impl Generation {
    pub fn get(self) -> u64 {
        self.0
    }

    /// Fixed generation for tests that build a lease-shaped object by hand.
    pub fn for_tests(value: u64) -> Self {
        Self(value)
    }
}

impl fmt::Display for Generation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Who is holding the lease.
///
/// The fields identify one concrete session; comparing owners is how a caller proves it is
/// talking about its own lease and not about whatever currently occupies the slot.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RemoteOwner {
    /// A Sunshine `do` invocation, identified by the systemd invocation of its user unit.
    Sunshine { invocation: String },
    /// A portal session, identified by the caller's unique bus name and the session handle.
    Portal { sender: String, session: String },
}

impl RemoteOwner {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Sunshine { .. } => "sunshine",
            Self::Portal { .. } => "portal",
        }
    }

    /// The portal session this owner holds, if it is a portal session.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Sunshine { .. } => None,
            Self::Portal { session, .. } => Some(session),
        }
    }

    /// Stable one-line identity for logs.
    pub fn describe(&self) -> String {
        match self {
            Self::Sunshine { invocation } => format!("sunshine invocation={invocation}"),
            Self::Portal { sender, session } => format!("portal sender={sender} session={session}"),
        }
    }
}

/// Which input devices a remote session was granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeviceMask(pub u32);

impl DeviceMask {
    pub const KEYBOARD: u32 = 1;
    pub const POINTER: u32 = 2;

    pub fn keyboard(self) -> bool {
        self.0 & Self::KEYBOARD != 0
    }

    pub fn pointer(self) -> bool {
        self.0 & Self::POINTER != 0
    }

    pub fn any(self) -> bool {
        self.0 != 0
    }

    /// Rejects bits outside the two defined device types.
    pub fn validated(self) -> Result<Self, RemoteError> {
        if self.0 & !(Self::KEYBOARD | Self::POINTER) != 0 {
            return Err(RemoteError::UnknownDevices(self.0));
        }
        Ok(self)
    }
}

/// What the requester wants to happen to the physical screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privacy {
    /// Share what is already on screen. Nothing is shielded.
    Shared,
    /// Create a private virtual screen and stop scanning out every physical connector.
    Private,
}

/// Where a lease is in its display lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayPhase {
    /// Creating the virtual output and turning physical connectors off.
    Preparing,
    /// The private screen exists and the physical screens are off.
    Active,
    /// The session ended; a lock screen was requested and we are waiting for confirmation.
    LockPending,
    /// The lock screen is up; physical outputs are being brought back.
    Restoring,
    /// No lease, nothing shielded.
    Idle,
    /// Restoring is not safe to continue. Physical outputs stay off until a retry succeeds.
    Shielded,
}

impl DisplayPhase {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }

    pub fn is_ended(self) -> bool {
        matches!(self, Self::Idle | Self::Shielded)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Active => "active",
            Self::LockPending => "lock-pending",
            Self::Restoring => "restoring",
            Self::Idle => "idle",
            Self::Shielded => "shielded",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RemoteError {
    /// Another lease owns remote control or display privacy.
    Busy(String),
    /// The caller's generation is no longer current.
    Stale {
        wanted: Generation,
        current: Generation,
    },
    /// The generation is current but belongs to a different owner.
    NotOwner(String),
    /// No lease exists.
    NoLease,
    /// Device bits outside keyboard/pointer.
    UnknownDevices(u32),
    /// A session asked for something already claimed by another session.
    SessionConflict(String),
    /// Display parameters were rejected; nothing was changed.
    Display(DisplayError),
    /// A virtual output with the leased name belongs to somebody else.
    OutputExists(String),
    /// The requested step is not possible in the current phase.
    WrongPhase {
        from: DisplayPhase,
        to: DisplayPhase,
    },
    /// The operation is not supported on this backend.
    Unsupported(String),
}

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy(who) => write!(f, "remote control is held by {who}"),
            Self::Stale { wanted, current } => {
                write!(f, "generation {wanted} is stale; current is {current}")
            }
            Self::NotOwner(owner) => write!(f, "lease is not owned by {owner}"),
            Self::NoLease => write!(f, "no remote lease is active"),
            Self::UnknownDevices(bits) => write!(f, "unknown remote device bits {bits:#x}"),
            Self::SessionConflict(why) => write!(f, "{why}"),
            Self::Display(err) => write!(f, "{err}"),
            Self::OutputExists(name) => {
                write!(
                    f,
                    "virtual output '{name}' exists and does not belong to this session"
                )
            }
            Self::WrongPhase { from, to } => {
                write!(f, "cannot go from {} to {}", from.as_str(), to.as_str())
            }
            Self::Unsupported(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for RemoteError {}

impl From<DisplayError> for RemoteError {
    fn from(value: DisplayError) -> Self {
        Self::Display(value)
    }
}

impl From<anyhow::Error> for RemoteError {
    fn from(value: anyhow::Error) -> Self {
        match value.downcast::<DisplayError>() {
            Ok(err) => Self::Display(err),
            Err(err) => Self::Unsupported(err.to_string()),
        }
    }
}

/// What a caller asks for when it wants to become the owner.
#[derive(Debug, Clone)]
pub struct BeginRequest {
    pub owner: RemoteOwner,
    pub privacy: Privacy,
    pub devices: DeviceMask,
    /// Required for [`Privacy::Private`], ignored otherwise.
    pub mode: Option<DisplayMode>,
    /// Explicit scale override; `None` means "estimate from the mode".
    pub scale: Option<f64>,
}

/// The grant handed back to the winning caller.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaseGrant {
    pub generation: Generation,
    /// Virtual output the lease owns, when it asked for a private screen.
    pub output: Option<String>,
    /// Stable stream mapping id paired with the EIS region.
    pub mapping_id: String,
    pub mode: Option<DisplayMode>,
    pub scale: Option<f64>,
}

/// One authorized capture region of a lease.
///
/// Geometry is the compositor's logical rectangle; `ei_offset` is the region's origin relative
/// to the EIS coordinate space (the minimum origin of all regions in the lease).
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureRegion {
    pub output: String,
    pub mapping_id: String,
    pub position: (i32, i32),
    pub size: (u32, u32),
    pub scale: f64,
    pub ei_offset: (u32, u32),
}

/// One live lease.
#[derive(Debug, Clone)]
pub struct Lease {
    pub owner: RemoteOwner,
    pub generation: Generation,
    pub privacy: Privacy,
    pub devices: DeviceMask,
    pub output: Option<String>,
    pub mapping_id: String,
    pub mode: Option<DisplayMode>,
    pub scale: Option<f64>,
    /// Exact ordered set of captures authorized for this lease.
    pub regions: Arc<[CaptureRegion]>,
}

impl Lease {
    pub fn mapping_id(&self) -> &str {
        &self.mapping_id
    }

    /// Looks up one authorized region by its mapping id, with its index in capture order.
    pub fn region(&self, mapping_id: &str) -> Option<(usize, &CaptureRegion)> {
        self.regions
            .iter()
            .enumerate()
            .find(|(_, region)| region.mapping_id == mapping_id)
    }
}

/// Owns the single control/privacy lease and its display phase.
#[derive(Debug, Default)]
pub struct RemoteManager {
    next_generation: u64,
    lease: Option<Lease>,
    phase: DisplayPhase,
    /// Why the last restore was abandoned, for `Recover()` and logs.
    shield_reason: Option<String>,
    /// Outputs the current session turned off, so a restore only re-enables those.
    saved_physical: Vec<SavedOutput>,
    enabled_for_restore: bool,
    /// What each live source currently holds, keyed by generation.
    held: std::collections::BTreeMap<Generation, input::HeldInput>,
    /// When the current lock attempt started, for the confirmation deadline.
    lock_requested_at: Option<std::time::Instant>,
    /// `Niri::lock_epoch` when the lock was requested; a larger value means it confirmed.
    lock_epoch_at_request: u64,
    /// Cast watcher for a Sunshine session, if one is running.
    pub watch: Option<watch::CastWatcher>,
}

/// A physical output as it was before the session shielded it.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedOutput {
    pub name: String,
    pub was_off: bool,
    pub x: i32,
    pub y: i32,
    pub focused: bool,
}

impl Default for DisplayPhase {
    fn default() -> Self {
        Self::Idle
    }
}

impl RemoteManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn phase(&self) -> DisplayPhase {
        self.phase
    }

    pub fn lease(&self) -> Option<&Lease> {
        self.lease.as_ref()
    }

    pub fn shield_reason(&self) -> Option<&str> {
        self.shield_reason.as_deref()
    }

    pub fn saved_physical(&self) -> &[SavedOutput] {
        &self.saved_physical
    }

    pub fn set_saved_physical(&mut self, outputs: Vec<SavedOutput>) {
        self.saved_physical = outputs;
    }

    pub fn take_saved_physical(&mut self) -> Vec<SavedOutput> {
        std::mem::take(&mut self.saved_physical)
    }

    /// True when a caller with this generation and owner still owns the lease.
    pub fn is_current(&self, owner: &RemoteOwner, generation: Generation) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|lease| lease.generation == generation && &lease.owner == owner)
    }

    /// Checks a generation without an owner, for callbacks that only carry the tag.
    pub fn is_current_generation(&self, generation: Generation) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|lease| lease.generation == generation)
    }

    /// Starts a lease, or explains why the requester cannot have one.
    ///
    /// A shared (non-private) session with no devices does not need a lease; callers that only
    /// mirror the screen keep using the plain capture path. Shared sessions that *do* want input
    /// still take the lease, because input is the thing that must be exclusive.
    pub fn begin(&mut self, request: BeginRequest) -> Result<LeaseGrant, RemoteError> {
        let devices = request.devices.validated()?;

        let needs_lease = request.privacy == Privacy::Private || devices.any();
        if !needs_lease {
            return Err(RemoteError::Unsupported(
                "a shared capture with no input devices needs no remote lease".to_owned(),
            ));
        }

        if let Some(lease) = &self.lease {
            return Err(RemoteError::Busy(lease.owner.describe()));
        }

        if self.phase == DisplayPhase::Shielded {
            // The previous session never restored the screens. Refuse to hand out a new lease on
            // top of a half-restored display: the caller must wait for `Recover()`.
            return Err(RemoteError::Busy(format!(
                "display is shielded: {}",
                self.shield_reason.as_deref().unwrap_or("restore failed")
            )));
        }
        if self.phase != DisplayPhase::Idle {
            return Err(RemoteError::WrongPhase {
                from: self.phase,
                to: DisplayPhase::Preparing,
            });
        }

        let (mode, scale) = match request.privacy {
            Privacy::Private => {
                let mode = request.mode.ok_or_else(|| {
                    RemoteError::Display(DisplayError::IncompleteSize {
                        width: None,
                        height: None,
                    })
                })?;
                let scale = display::resolve_scale(mode.width, mode.height, request.scale)?;
                (Some(mode), Some(scale))
            }
            Privacy::Shared => (None, None),
        };

        self.next_generation += 1;
        let generation = Generation(self.next_generation);
        let output = match request.privacy {
            Privacy::Private => Some(output_name(&request.owner, generation)),
            Privacy::Shared => None,
        };

        let lease = Lease {
            owner: request.owner,
            generation,
            privacy: request.privacy,
            devices,
            output: output.clone(),
            mapping_id: format!("riri-{generation}"),
            mode,
            scale,
            regions: Arc::from([]),
        };

        self.lease = Some(lease.clone());
        self.shield_reason = None;
        self.enabled_for_restore = false;
        if request.privacy == Privacy::Private {
            self.phase = DisplayPhase::Preparing;
        } else {
            // Pure input never touches the physical screens, so it is usable immediately.
            self.phase = DisplayPhase::Active;
        }

        Ok(LeaseGrant {
            generation,
            output,
            mapping_id: lease.mapping_id,
            mode,
            scale,
        })
    }

    /// Records the complete set of authorized capture regions, once per generation.
    pub fn set_capture_regions(
        &mut self,
        generation: Generation,
        mut regions: Vec<CaptureRegion>,
    ) -> Result<(), RemoteError> {
        let lease = self
            .lease
            .as_mut()
            .filter(|lease| lease.generation == generation)
            .ok_or(RemoteError::NoLease)?;
        if regions.is_empty() {
            return Err(RemoteError::Unsupported(
                "a remote session needs at least one capture region".to_owned(),
            ));
        }
        if !lease.regions.is_empty() {
            return Err(RemoteError::Unsupported(
                "capture regions were already recorded for this lease".to_owned(),
            ));
        }
        if lease.privacy == Privacy::Private {
            if regions.len() != 1 {
                return Err(RemoteError::Unsupported(
                    "a private session has exactly one leased screen".to_owned(),
                ));
            }
            if regions[0].output != lease.output.as_deref().unwrap_or_default() {
                return Err(RemoteError::Unsupported(
                    "a private session can only capture its own virtual output".to_owned(),
                ));
            }
        }
        let min_x = regions.iter().map(|r| r.position.0).min().unwrap_or(0);
        let min_y = regions.iter().map(|r| r.position.1).min().unwrap_or(0);
        for region in &mut regions {
            let dx = i64::from(region.position.0) - i64::from(min_x);
            let dy = i64::from(region.position.1) - i64::from(min_y);
            let dx = u32::try_from(dx)
                .map_err(|_| RemoteError::Unsupported("region offset overflow".to_owned()))?;
            let dy = u32::try_from(dy)
                .map_err(|_| RemoteError::Unsupported("region offset overflow".to_owned()))?;
            region.ei_offset = (dx, dy);
        }
        lease.regions = Arc::from(regions);
        Ok(())
    }

    /// Adjusts the private screen of a live lease.
    ///
    /// Returns the new mode and scale; the caller commits them in one configuration change and
    /// keeps the previous values if that fails.
    pub fn update_display(
        &self,
        owner: &RemoteOwner,
        generation: Generation,
        mode: DisplayMode,
        scale: Option<f64>,
    ) -> Result<(DisplayMode, f64), RemoteError> {
        let lease = self.lease_for(owner, generation)?;
        if lease.privacy != Privacy::Private {
            return Err(RemoteError::Unsupported(
                "this session has no private screen to resize".to_owned(),
            ));
        }
        let scale = display::resolve_scale(mode.width, mode.height, scale)?;
        Ok((mode, scale))
    }

    /// Records a successfully committed display change.
    pub fn commit_display(
        &mut self,
        owner: &RemoteOwner,
        generation: Generation,
        mode: DisplayMode,
        scale: f64,
    ) -> Result<(), RemoteError> {
        let lease = self.lease.as_mut().ok_or(RemoteError::NoLease)?;
        if lease.generation != generation {
            return Err(RemoteError::Stale {
                wanted: generation,
                current: lease.generation,
            });
        }
        if &lease.owner != owner {
            return Err(RemoteError::NotOwner(owner.describe()));
        }
        lease.mode = Some(mode);
        lease.scale = Some(scale);
        Ok(())
    }

    fn lease_for(
        &self,
        owner: &RemoteOwner,
        generation: Generation,
    ) -> Result<&Lease, RemoteError> {
        let lease = self.lease.as_ref().ok_or(RemoteError::NoLease)?;
        if lease.generation != generation {
            return Err(RemoteError::Stale {
                wanted: generation,
                current: lease.generation,
            });
        }
        if &lease.owner != owner {
            return Err(RemoteError::NotOwner(owner.describe()));
        }
        Ok(lease)
    }

    /// Marks the private screen ready: the virtual output exists and the physical screens are off.
    pub fn mark_active(&mut self, generation: Generation) -> Result<(), RemoteError> {
        if !self.is_current_generation(generation) {
            return Err(self.stale_or_no_lease(generation));
        }
        self.transition(DisplayPhase::Active)
    }

    /// Moves to "the session is over, we asked for a lock".
    ///
    /// Idempotent: ending an already-ended lease is a no-op, which is what the several shutdown
    /// paths (client close, request cancel, compositor close, name owner change) need.
    pub fn begin_locking(
        &mut self,
        owner: &RemoteOwner,
        generation: Generation,
    ) -> Result<EndOutcome, RemoteError> {
        let Some(lease) = self.lease.as_ref() else {
            return Ok(EndOutcome::AlreadyEnded);
        };
        if lease.generation != generation {
            // A late callback from an older session: nothing to do, and certainly nothing to undo
            // on the current one.
            return Ok(EndOutcome::Stale);
        }
        if &lease.owner != owner {
            return Err(RemoteError::NotOwner(owner.describe()));
        }

        // A shared session never shields the physical screens, so ending it needs no lock: finish
        // the lease directly and let the caller revoke input.
        if lease.privacy == Privacy::Shared {
            return self.finish(generation);
        }

        match self.phase {
            DisplayPhase::Active => {
                self.transition(DisplayPhase::LockPending)?;
                Ok(EndOutcome::NeedsLock)
            }
            DisplayPhase::Preparing => {
                // Never got as far as shielding; the caller cleans up its own partial state.
                self.transition(DisplayPhase::LockPending)?;
                Ok(EndOutcome::NeedsLock)
            }
            DisplayPhase::LockPending | DisplayPhase::Restoring => Ok(EndOutcome::AlreadyEnded),
            DisplayPhase::Shielded => Ok(EndOutcome::Shielded),
            DisplayPhase::Idle => Ok(EndOutcome::AlreadyEnded),
        }
    }

    /// The lock screen was confirmed: the physical screens may come back.
    pub fn mark_restoring(&mut self, generation: Generation) -> Result<(), RemoteError> {
        if let Some(lease) = &self.lease {
            if lease.generation != generation {
                return Err(RemoteError::Stale {
                    wanted: generation,
                    current: lease.generation,
                });
            }
        }
        match self.phase {
            DisplayPhase::LockPending => self.transition(DisplayPhase::Restoring),
            // A lock that arrives after we already gave up only affects its own session, and that
            // session is gone; leave the shield in place.
            DisplayPhase::Shielded | DisplayPhase::Restoring => Ok(()),
            other => Err(RemoteError::WrongPhase {
                from: other,
                to: DisplayPhase::Restoring,
            }),
        }
    }

    /// Finishes a lease: the display is restored and the virtual output removed.
    ///
    /// Safe to call twice; the second call reports that there was nothing to do.
    pub fn finish(&mut self, generation: Generation) -> Result<EndOutcome, RemoteError> {
        match &self.lease {
            None => Ok(EndOutcome::AlreadyEnded),
            Some(lease) if lease.generation != generation => Ok(EndOutcome::Stale),
            Some(_) => {
                self.lease = None;
                self.phase = DisplayPhase::Idle;
                self.shield_reason = None;
                self.enabled_for_restore = false;
                self.lock_requested_at = None;
                self.held.remove(&generation);
                Ok(EndOutcome::Finished)
            }
        }
    }

    /// Finishes a recovery after [`take_for_recovery`] already removed the lease.
    ///
    /// `take_for_recovery` deliberately keeps the phase until the caller has restored the outputs;
    /// once that succeeded the state must return to `Idle`, otherwise every later session is
    /// refused as still shielded even though nothing is leased anymore.
    pub fn finish_recovery(&mut self, generation: Generation) {
        self.lease = None;
        self.phase = DisplayPhase::Idle;
        self.shield_reason = None;
        self.enabled_for_restore = false;
        self.lock_requested_at = None;
        self.held.remove(&generation);
    }

    /// Marks the display unsafe to restore. Physical outputs stay off until a retry succeeds or
    /// the user recovers locally.
    pub fn shield(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        warn!("remote session shielded: {reason}");
        self.shield_reason = Some(reason);
        self.phase = DisplayPhase::Shielded;
    }

    /// Whether `Recover()` may run: only while a session is unresolved.
    pub fn can_recover(&self) -> bool {
        matches!(
            self.phase,
            DisplayPhase::Shielded | DisplayPhase::LockPending | DisplayPhase::Restoring
        )
    }

    /// Drops the lease after a recovery attempt. The caller restores the screens itself.
    pub fn take_for_recovery(&mut self) -> Option<Lease> {
        if !self.can_recover() {
            return None;
        }
        let lease = self.lease.take();
        self.enabled_for_restore = true;
        lease
    }

    /// Held-input tracker for a generation, created on first use.
    pub fn held_mut(&mut self, generation: Generation) -> Option<&mut input::HeldInput> {
        if !self.is_current_generation(generation) {
            return None;
        }
        Some(self.held.entry(generation).or_default())
    }

    /// Removes a generation's tracker and returns everything it still holds.
    pub fn take_held(&mut self, generation: Generation) -> Vec<input::PressedInput> {
        self.held
            .remove(&generation)
            .map(|mut held| held.drain_releases())
            .unwrap_or_default()
    }

    pub fn note_restore_enabled(&mut self) {
        self.enabled_for_restore = true;
    }

    /// Records that a lock screen was requested and notes the current lock epoch.
    ///
    /// Pass `Niri::lock_epoch`: a later epoch means the lock really rendered, which is the only
    /// success signal this codebase trusts.
    pub fn begin_lock_attempt(&mut self, reason: &str, lock_epoch: u64) {
        self.lock_requested_at = Some(std::time::Instant::now());
        self.lock_epoch_at_request = lock_epoch;
        self.shield_reason = Some(format!("waiting for lock: {reason}"));
    }

    /// True when the lock has confirmed since the request.
    pub fn lock_is_confirmed(&self, current_epoch: u64) -> bool {
        current_epoch > self.lock_epoch_at_request
    }

    /// Epoch observed when the current lock attempt started.
    pub fn lock_epoch_marker(&self) -> u64 {
        self.lock_epoch_at_request
    }

    /// True once the lock has taken longer than `deadline` to confirm.
    pub fn lock_deadline_passed(
        &self,
        now: std::time::Instant,
        deadline: std::time::Duration,
    ) -> bool {
        self.lock_requested_at
            .is_some_and(|started| now.duration_since(started) >= deadline)
    }

    /// Clears the lock attempt bookkeeping when a session finishes.
    pub fn clear_lock_attempt(&mut self) {
        self.lock_requested_at = None;
    }

    pub fn restore_enabled(&self) -> bool {
        self.enabled_for_restore
    }

    fn transition(&mut self, to: DisplayPhase) -> Result<(), RemoteError> {
        let from = self.phase;
        let allowed = matches!(
            (from, to),
            (DisplayPhase::Idle, DisplayPhase::Preparing)
                | (DisplayPhase::Idle, DisplayPhase::Active)
                | (DisplayPhase::Preparing, DisplayPhase::Active)
                | (DisplayPhase::Preparing, DisplayPhase::LockPending)
                | (DisplayPhase::Active, DisplayPhase::LockPending)
                | (DisplayPhase::LockPending, DisplayPhase::Restoring)
                | (DisplayPhase::Restoring, DisplayPhase::Idle)
                | (DisplayPhase::LockPending, DisplayPhase::Idle)
                | (DisplayPhase::Preparing, DisplayPhase::Idle)
        );
        if !allowed {
            return Err(RemoteError::WrongPhase { from, to });
        }
        self.phase = to;
        Ok(())
    }

    fn stale_or_no_lease(&self, generation: Generation) -> RemoteError {
        match &self.lease {
            Some(lease) => RemoteError::Stale {
                wanted: generation,
                current: lease.generation,
            },
            None => RemoteError::NoLease,
        }
    }
}

/// How an end/finish call resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndOutcome {
    /// The caller must request a lock screen before restoring.
    NeedsLock,
    /// Already ended; nothing to do.
    AlreadyEnded,
    /// The generation is not the current one; ignore it.
    Stale,
    /// The display is shielded; keep it that way.
    Shielded,
    /// Fully finished.
    Finished,
}

/// Virtual output name for a lease.
///
/// Sunshine keeps its historical fixed name so existing configs (`output_name = sunshine`) keep
/// working; the portal uses a per-generation name so a late event from an old session cannot hit
/// a new one's output.
pub fn output_name(owner: &RemoteOwner, generation: Generation) -> String {
    match owner {
        RemoteOwner::Sunshine { .. } => "sunshine".to_owned(),
        RemoteOwner::Portal { .. } => format!("riri-remote-{generation}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sunshine(invocation: &str) -> RemoteOwner {
        RemoteOwner::Sunshine {
            invocation: invocation.to_owned(),
        }
    }

    fn portal(session: &str) -> RemoteOwner {
        RemoteOwner::Portal {
            sender: ":1.42".to_owned(),
            session: session.to_owned(),
        }
    }

    fn private_request(owner: RemoteOwner) -> BeginRequest {
        BeginRequest {
            owner,
            privacy: Privacy::Private,
            devices: DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER),
            mode: Some(DisplayMode {
                width: 2560,
                height: 1440,
                refresh_hz: 60.0,
            }),
            scale: None,
        }
    }

    #[test]
    fn first_session_wins_and_second_is_busy() {
        let mut manager = RemoteManager::new();
        let grant = manager.begin(private_request(sunshine("a"))).unwrap();
        assert_eq!(grant.output.as_deref(), Some("sunshine"));
        assert_eq!(grant.scale, Some(1.25));
        assert_eq!(grant.mapping_id, "riri-1");
        assert_eq!(manager.phase(), DisplayPhase::Preparing);

        let err = manager.begin(private_request(portal("s1"))).unwrap_err();
        assert!(matches!(err, RemoteError::Busy(_)), "{err:?}");
    }

    #[test]
    fn portal_output_is_per_generation_sunshine_is_fixed() {
        assert_eq!(output_name(&sunshine("a"), Generation(7)), "sunshine");
        assert_eq!(output_name(&portal("s"), Generation(7)), "riri-remote-7");
    }

    fn region(output: &str, mapping_id: &str, position: (i32, i32)) -> CaptureRegion {
        CaptureRegion {
            output: output.to_owned(),
            mapping_id: mapping_id.to_owned(),
            position,
            size: (1920, 1080),
            scale: 1.0,
            ei_offset: (0, 0),
        }
    }

    #[test]
    fn shared_session_records_all_captured_regions_with_eis_offsets() {
        let mut manager = RemoteManager::new();
        let owner = portal("s1");
        let grant = manager
            .begin(BeginRequest {
                owner,
                privacy: Privacy::Shared,
                devices: DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER),
                mode: None,
                scale: Some(1.0),
            })
            .unwrap();
        assert!(manager.lease().unwrap().regions.is_empty());
        manager
            .set_capture_regions(
                grant.generation,
                vec![
                    region("A", "riri-1-1", (-1920, 0)),
                    region("B", "riri-1-2", (0, 120)),
                ],
            )
            .unwrap();
        let lease = manager.lease().unwrap();
        assert_eq!(lease.regions.len(), 2);
        assert_eq!(lease.regions[0].ei_offset, (0, 0));
        assert_eq!(lease.regions[1].ei_offset, (1920, 120));
        assert_eq!(lease.region("riri-1-2").unwrap().0, 1);
        assert!(lease.region("missing").is_none());

        // A stale generation and a second write are rejected.
        assert!(manager
            .set_capture_regions(Generation(999), vec![region("C", "x", (0, 0))])
            .is_err());
        assert!(manager
            .set_capture_regions(grant.generation, vec![region("C", "x", (0, 0))])
            .is_err());
        assert!(manager
            .set_capture_regions(grant.generation, Vec::new())
            .is_err());
    }

    #[test]
    fn private_session_only_accepts_its_own_single_virtual_output() {
        let mut manager = RemoteManager::new();
        let owner = portal("s1");
        let grant = manager.begin(private_request(owner)).unwrap();
        let output = grant.output.clone().unwrap();

        // Wrong output is rejected.
        assert!(manager
            .set_capture_regions(
                grant.generation,
                vec![region("DP-1", &grant.mapping_id, (0, 0))]
            )
            .is_err());
        // Two regions are rejected.
        assert!(manager
            .set_capture_regions(
                grant.generation,
                vec![
                    region(&output, &grant.mapping_id, (0, 0)),
                    region("DP-1", "riri-1-1", (1920, 0)),
                ]
            )
            .is_err());
        manager
            .set_capture_regions(
                grant.generation,
                vec![region(&output, &grant.mapping_id, (0, 0))],
            )
            .unwrap();
        assert_eq!(manager.lease().unwrap().regions.len(), 1);
    }

    #[test]
    fn pure_input_skips_the_physical_screen_and_is_immediately_active() {
        let mut manager = RemoteManager::new();
        let grant = manager
            .begin(BeginRequest {
                owner: portal("s1"),
                privacy: Privacy::Shared,
                devices: DeviceMask(DeviceMask::POINTER),
                mode: None,
                scale: None,
            })
            .unwrap();
        assert_eq!(grant.output, None);
        assert_eq!(manager.phase(), DisplayPhase::Active);
    }

    #[test]
    fn ending_a_shared_lease_finishes_without_requesting_a_lock() {
        let mut manager = RemoteManager::new();
        let owner = portal("s1");
        let grant = manager
            .begin(BeginRequest {
                owner: owner.clone(),
                privacy: Privacy::Shared,
                devices: DeviceMask(DeviceMask::KEYBOARD | DeviceMask::POINTER),
                mode: None,
                scale: None,
            })
            .unwrap();
        assert_eq!(
            manager.begin_locking(&owner, grant.generation).unwrap(),
            EndOutcome::Finished
        );
        assert_eq!(manager.phase(), DisplayPhase::Idle);
        assert!(manager.lease().is_none());
    }

    #[test]
    fn shared_capture_without_devices_needs_no_lease() {
        let mut manager = RemoteManager::new();
        let err = manager
            .begin(BeginRequest {
                owner: portal("s1"),
                privacy: Privacy::Shared,
                devices: DeviceMask(0),
                mode: None,
                scale: None,
            })
            .unwrap_err();
        assert!(matches!(err, RemoteError::Unsupported(_)));
        assert!(manager.lease().is_none());
    }

    #[test]
    fn unknown_device_bits_are_rejected() {
        let mut manager = RemoteManager::new();
        let err = manager
            .begin(BeginRequest {
                owner: portal("s1"),
                privacy: Privacy::Shared,
                devices: DeviceMask(0b1000),
                mode: None,
                scale: None,
            })
            .unwrap_err();
        assert!(matches!(err, RemoteError::UnknownDevices(8)));
    }

    #[test]
    fn private_session_requires_a_valid_mode() {
        let mut manager = RemoteManager::new();
        let err = manager
            .begin(BeginRequest {
                owner: portal("s1"),
                privacy: Privacy::Private,
                devices: DeviceMask(DeviceMask::POINTER),
                mode: None,
                scale: None,
            })
            .unwrap_err();
        assert!(matches!(err, RemoteError::Display(_)), "{err:?}");

        // An explicit bad scale is reported, not silently replaced by the estimate.
        let err = manager
            .begin(BeginRequest {
                owner: portal("s1"),
                privacy: Privacy::Private,
                devices: DeviceMask(DeviceMask::POINTER),
                mode: Some(DisplayMode {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60.0,
                }),
                scale: Some(9.0),
            })
            .unwrap_err();
        assert!(matches!(err, RemoteError::Display(_)), "{err:?}");
        assert!(manager.lease().is_none(), "a rejected begin must not lease");
    }

    #[test]
    fn lifecycle_walks_preparing_active_lock_restoring_idle() {
        let mut manager = RemoteManager::new();
        let owner = portal("s1");
        let grant = manager.begin(private_request(owner.clone())).unwrap();

        manager.mark_active(grant.generation).unwrap();
        assert_eq!(manager.phase(), DisplayPhase::Active);

        assert_eq!(
            manager.begin_locking(&owner, grant.generation).unwrap(),
            EndOutcome::NeedsLock
        );
        assert_eq!(manager.phase(), DisplayPhase::LockPending);

        manager.mark_restoring(grant.generation).unwrap();
        assert_eq!(manager.phase(), DisplayPhase::Restoring);

        assert_eq!(
            manager.finish(grant.generation).unwrap(),
            EndOutcome::Finished
        );
        assert_eq!(manager.phase(), DisplayPhase::Idle);
        assert!(manager.lease().is_none());
    }

    #[test]
    fn repeated_end_is_a_no_op() {
        let mut manager = RemoteManager::new();
        let owner = portal("s1");
        let grant = manager.begin(private_request(owner.clone())).unwrap();
        manager.mark_active(grant.generation).unwrap();

        assert_eq!(
            manager.begin_locking(&owner, grant.generation).unwrap(),
            EndOutcome::NeedsLock
        );
        // The second shutdown path sees an already-ended session.
        assert_eq!(
            manager.begin_locking(&owner, grant.generation).unwrap(),
            EndOutcome::AlreadyEnded
        );
        manager.finish(grant.generation).unwrap();
        // And finishing twice is fine.
        assert_eq!(
            manager.finish(grant.generation).unwrap(),
            EndOutcome::AlreadyEnded
        );
    }

    #[test]
    fn late_callback_from_an_old_session_cannot_touch_the_new_one() {
        let mut manager = RemoteManager::new();
        let owner_a = portal("a");
        let grant_a = manager.begin(private_request(owner_a.clone())).unwrap();
        manager.mark_active(grant_a.generation).unwrap();
        manager.begin_locking(&owner_a, grant_a.generation).unwrap();
        manager.finish(grant_a.generation).unwrap();

        let owner_b = portal("b");
        let grant_b = manager.begin(private_request(owner_b.clone())).unwrap();
        manager.mark_active(grant_b.generation).unwrap();

        // A's callbacks now arrive late.
        assert_eq!(
            manager.begin_locking(&owner_a, grant_a.generation).unwrap(),
            EndOutcome::Stale
        );
        assert_eq!(manager.phase(), DisplayPhase::Active);
        assert!(manager.is_current(&owner_b, grant_b.generation));
        assert!(!manager.is_current(&owner_a, grant_a.generation));

        // A late restore confirmation for A must not unlock B.
        assert!(manager.mark_restoring(grant_a.generation).is_err());
        assert_eq!(manager.phase(), DisplayPhase::Active);
    }

    #[test]
    fn a_different_owner_cannot_end_the_current_lease() {
        let mut manager = RemoteManager::new();
        let owner = portal("a");
        let grant = manager.begin(private_request(owner)).unwrap();
        manager.mark_active(grant.generation).unwrap();

        let err = manager
            .begin_locking(&sunshine("intruder"), grant.generation)
            .unwrap_err();
        assert!(matches!(err, RemoteError::NotOwner(_)));
        assert_eq!(manager.phase(), DisplayPhase::Active);
    }

    #[test]
    fn shielded_display_refuses_new_leases_until_recovery() {
        let mut manager = RemoteManager::new();
        let owner = portal("a");
        let grant = manager.begin(private_request(owner.clone())).unwrap();
        manager.mark_active(grant.generation).unwrap();
        manager.begin_locking(&owner, grant.generation).unwrap();
        manager.shield("lock screen did not confirm");

        assert_eq!(manager.phase(), DisplayPhase::Shielded);
        assert!(manager.can_recover());
        assert_eq!(manager.shield_reason(), Some("lock screen did not confirm"));

        let err = manager.begin(private_request(portal("b"))).unwrap_err();
        assert!(matches!(err, RemoteError::Busy(_)), "{err:?}");
    }

    #[test]
    fn recovery_takes_the_lease_and_reports_enable() {
        let mut manager = RemoteManager::new();
        let owner = portal("a");
        let grant = manager.begin(private_request(owner.clone())).unwrap();
        manager.mark_active(grant.generation).unwrap();
        manager.begin_locking(&owner, grant.generation).unwrap();
        manager.shield("boom");

        let taken = manager.take_for_recovery().expect("shielded lease");
        assert_eq!(taken.generation, grant.generation);
        assert!(manager.restore_enabled());
        // Only once.
        assert!(manager.take_for_recovery().is_none());
    }

    #[test]
    fn recovery_returns_the_manager_to_idle_so_a_new_session_can_begin() {
        let mut manager = RemoteManager::new();
        let owner = portal("a");
        let grant = manager.begin(private_request(owner.clone())).unwrap();
        manager.mark_active(grant.generation).unwrap();
        manager.begin_locking(&owner, grant.generation).unwrap();
        manager.shield("lock screen did not confirm");

        let lease = manager.take_for_recovery().expect("shielded lease");
        manager.finish_recovery(lease.generation);
        assert_eq!(manager.phase(), DisplayPhase::Idle);
        assert!(!manager.can_recover());
        assert!(manager.lease().is_none());

        let next = manager.begin(private_request(portal("b"))).unwrap();
        assert_eq!(manager.phase(), DisplayPhase::Preparing);
        assert!(manager.is_current_generation(next.generation));
    }

    #[test]
    fn recovery_is_refused_while_a_session_is_healthy() {
        let mut manager = RemoteManager::new();
        let owner = portal("a");
        let grant = manager.begin(private_request(owner)).unwrap();
        manager.mark_active(grant.generation).unwrap();
        assert!(!manager.can_recover());
        assert!(manager.take_for_recovery().is_none());
    }

    #[test]
    fn display_updates_change_only_the_leased_private_screen() {
        let mut manager = RemoteManager::new();
        let owner = portal("a");
        let grant = manager.begin(private_request(owner.clone())).unwrap();

        let mode = DisplayMode {
            width: 3200,
            height: 1800,
            refresh_hz: 60.0,
        };
        let (resolved_mode, scale) = manager
            .update_display(&owner, grant.generation, mode, Some(1.5))
            .unwrap();
        assert_eq!(resolved_mode, mode);
        assert_eq!(scale, 1.5);

        manager
            .commit_display(&owner, grant.generation, mode, scale)
            .unwrap();
        assert_eq!(manager.lease().unwrap().mode, Some(mode));

        // A stale generation cannot commit.
        assert!(manager
            .commit_display(&owner, Generation(999), mode, scale)
            .is_err());
    }

    #[test]
    fn pure_input_has_no_screen_to_resize() {
        let mut manager = RemoteManager::new();
        let owner = portal("a");
        let grant = manager
            .begin(BeginRequest {
                owner: owner.clone(),
                privacy: Privacy::Shared,
                devices: DeviceMask(DeviceMask::KEYBOARD),
                mode: None,
                scale: None,
            })
            .unwrap();
        let err = manager
            .update_display(
                &owner,
                grant.generation,
                DisplayMode {
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60.0,
                },
                None,
            )
            .unwrap_err();
        assert!(matches!(err, RemoteError::Unsupported(_)));
    }

    #[test]
    fn phase_strings_are_stable() {
        // Used in logs, D-Bus `Notify` fields and the staging docs.
        assert_eq!(DisplayPhase::Preparing.as_str(), "preparing");
        assert_eq!(DisplayPhase::Active.as_str(), "active");
        assert_eq!(DisplayPhase::LockPending.as_str(), "lock-pending");
        assert_eq!(DisplayPhase::Restoring.as_str(), "restoring");
        assert_eq!(DisplayPhase::Idle.as_str(), "idle");
        assert_eq!(DisplayPhase::Shielded.as_str(), "shielded");
    }

    #[test]
    fn generations_increase_and_never_repeat() {
        let mut manager = RemoteManager::new();
        let mut seen = Vec::new();
        for i in 0..5 {
            let owner = portal(&format!("s{i}"));
            let grant = manager.begin(private_request(owner.clone())).unwrap();
            seen.push(grant.generation);
            manager.mark_active(grant.generation).unwrap();
            manager.begin_locking(&owner, grant.generation).unwrap();
            manager.finish(grant.generation).unwrap();
        }
        assert_eq!(seen.len(), 5);
        for pair in seen.windows(2) {
            assert!(pair[1] > pair[0]);
        }
    }
}
