//! On-demand sliding-window `IPowerManager` partial wake-lease state machine.
//!
//! Acquires a single process-bound `PARTIAL_WAKE_LOCK` via `termux-binder`
//! (`BINDER_TYPE_BINDER` token with Stability `0x0C`) when an RPC arrives or on explicit
//! `wake-lease extend`, extends a bounded sliding deadline in memory with zero extra Binder
//! syscalls while active, auto-releases when idle expires, and relies on Android's kernel
//! `binderDied()` mechanism for leak-free cleanup if the daemon exits abnormally.

use std::time::{Duration, Instant};

/// Default sliding wake-lease TTL (15 seconds).
pub const DEFAULT_LEASE_TTL: Duration = Duration::from_secs(15);

/// Default hard ceiling on any single wake-lease extension (60 seconds).
pub const DEFAULT_MAX_LEASE_TTL: Duration = Duration::from_secs(60);

/// Default wake lock tag registered with Android `PowerManagerService`.
pub const DEFAULT_WAKE_TAG: &str = "termux-rpc:lease";

/// Backend abstraction for acquiring and releasing the process-bound wake lock.
pub trait WakeLockBackend {
    /// Human-readable backend name for status diagnostics (`"binder"` or `"noop"`).
    fn backend_name(&self) -> &'static str;

    /// Acquires the process-bound `PARTIAL_WAKE_LOCK`.
    ///
    /// # Errors
    /// Returns an error description if the underlying power service rejects or is unavailable.
    fn acquire(&mut self, tag: &str, package: &str) -> Result<(), String>;

    /// Releases the previously acquired `PARTIAL_WAKE_LOCK`.
    ///
    /// # Errors
    /// Returns an error description if release fails.
    fn release(&mut self) -> Result<(), String>;
}

/// Real Android `IPowerManager` backend backed by `termux_binder::wake_lock_{acquire,release}`.
#[derive(Debug, Default)]
pub struct BinderWakeLockBackend;

impl WakeLockBackend for BinderWakeLockBackend {
    fn backend_name(&self) -> &'static str {
        if termux_binder::is_supported() {
            "binder"
        } else {
            "unsupported"
        }
    }

    fn acquire(&mut self, tag: &str, package: &str) -> Result<(), String> {
        termux_binder::wake_lock_acquire(tag, package).map_err(|err| err.to_string())
    }

    fn release(&mut self) -> Result<(), String> {
        termux_binder::wake_lock_release().map_err(|err| err.to_string())
    }
}

/// Configuration for [`WakeLeaseManager`].
#[derive(Debug, Clone)]
pub struct LeaseConfig {
    pub tag: String,
    pub package: String,
    pub default_ttl: Duration,
    pub max_ttl: Duration,
    pub auto_acquire_on_rpc: bool,
}

impl LeaseConfig {
    #[must_use]
    pub fn new(package: impl Into<String>) -> Self {
        Self {
            tag: DEFAULT_WAKE_TAG.to_owned(),
            package: package.into(),
            default_ttl: DEFAULT_LEASE_TTL,
            max_ttl: DEFAULT_MAX_LEASE_TTL,
            auto_acquire_on_rpc: true,
        }
    }
}

/// Snapshot of wake-lease state returned by `wake-lease status` / `extend` / `release`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseStatus {
    pub held: bool,
    pub remaining_ms: u64,
    pub default_ttl_ms: u64,
    pub max_ttl_ms: u64,
    pub acquisitions: u64,
    pub extensions: u64,
    pub releases: u64,
    pub backend: &'static str,
}

impl LeaseStatus {
    #[must_use]
    pub fn to_json(&self) -> String {
        format!(
            "{{\"held\":{},\"remaining_ms\":{},\"default_ttl_ms\":{},\"max_ttl_ms\":{},\"acquisitions\":{},\"extensions\":{},\"releases\":{},\"backend\":\"{}\"}}",
            self.held,
            self.remaining_ms,
            self.default_ttl_ms,
            self.max_ttl_ms,
            self.acquisitions,
            self.extensions,
            self.releases,
            self.backend,
        )
    }
}

/// Parsed command payload for `OpCode::WakeLease`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseCommand {
    Extend(Option<Duration>),
    Status,
    Release,
}

impl LeaseCommand {
    /// Parses a UTF-8 `wake-lease` command (`""`, `"extend"`, `"extend 5000"`, `"5000"`, `"status"`, `"release"`).
    ///
    /// # Errors
    /// Returns an error string if the syntax or millisecond TTL is invalid.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Self::Extend(None));
        }
        let mut parts = trimmed.split_whitespace();
        let first = parts.next().unwrap_or("");
        match first {
            "status" => {
                if parts.next().is_some() {
                    return Err("wake-lease status takes no arguments".to_owned());
                }
                Ok(Self::Status)
            }
            "release" => {
                if parts.next().is_some() {
                    return Err("wake-lease release takes no arguments".to_owned());
                }
                Ok(Self::Release)
            }
            "extend" => match parts.next() {
                None => Ok(Self::Extend(None)),
                Some(ms_str) => {
                    if parts.next().is_some() {
                        return Err("wake-lease extend accepts at most one ttl_ms".to_owned());
                    }
                    let ms = parse_positive_ms(ms_str)?;
                    Ok(Self::Extend(Some(Duration::from_millis(ms))))
                }
            },
            maybe_ms => {
                if parts.next().is_some() {
                    return Err(format!("unknown wake-lease subcommand: {trimmed:?}"));
                }
                let ms = parse_positive_ms(maybe_ms)?;
                Ok(Self::Extend(Some(Duration::from_millis(ms))))
            }
        }
    }
}

fn parse_positive_ms(raw: &str) -> Result<u64, String> {
    let ms = raw
        .parse::<u64>()
        .map_err(|_| format!("invalid wake-lease ttl_ms {raw:?}"))?;
    if ms == 0 {
        return Err("wake-lease ttl_ms must be > 0".to_owned());
    }
    Ok(ms)
}

/// Sliding-window wake-lease controller.
#[derive(Debug)]
pub struct WakeLeaseManager<B: WakeLockBackend> {
    backend: B,
    config: LeaseConfig,
    expires_at: Option<Instant>,
    acquisitions: u64,
    extensions: u64,
    releases: u64,
}

impl<B: WakeLockBackend> WakeLeaseManager<B> {
    #[must_use]
    pub fn new(backend: B, mut config: LeaseConfig) -> Self {
        if config.max_ttl.is_zero() {
            config.max_ttl = Duration::from_millis(1);
        }
        if config.default_ttl.is_zero() {
            config.default_ttl = Duration::from_millis(1);
        }
        if config.default_ttl > config.max_ttl {
            config.default_ttl = config.max_ttl;
        }
        Self {
            backend,
            config,
            expires_at: None,
            acquisitions: 0,
            extensions: 0,
            releases: 0,
        }
    }

    #[must_use]
    pub fn is_held(&self) -> bool {
        self.expires_at.is_some()
    }

    /// Touches the sliding wake lease on incoming RPC activity when `auto_acquire_on_rpc` is enabled.
    ///
    /// Best-effort: if the host has no `/dev/binder`, callers can ignore the error while still
    /// serving RPCs.
    ///
    /// # Errors
    /// Returns a backend error if acquisition fails.
    pub fn touch_on_rpc(&mut self, now: Instant) -> Result<(), String> {
        if !self.config.auto_acquire_on_rpc {
            return Ok(());
        }
        let _ = self.extend(now, None)?;
        Ok(())
    }

    /// Acquires (if not already held) and extends the sliding wake-lease deadline (clamped to `max_ttl`).
    ///
    /// # Errors
    /// Returns an error if the underlying `IPowerManager::acquireWakeLock` call fails.
    pub fn extend(
        &mut self,
        now: Instant,
        requested_ttl: Option<Duration>,
    ) -> Result<LeaseStatus, String> {
        let ttl = requested_ttl
            .unwrap_or(self.config.default_ttl)
            .clamp(Duration::from_millis(1), self.config.max_ttl);
        let new_deadline = now + ttl;

        if let Some(current) = self.expires_at {
            // Sliding window: never shorten an already-longer active deadline unless explicitly bounded.
            self.expires_at = Some(current.max(new_deadline).min(now + self.config.max_ttl));
            self.extensions = self.extensions.saturating_add(1);
        } else {
            self.backend
                .acquire(&self.config.tag, &self.config.package)?;
            self.expires_at = Some(new_deadline);
            self.acquisitions = self.acquisitions.saturating_add(1);
        }
        Ok(self.status(now))
    }

    /// Explicitly releases the wake lock if currently held.
    ///
    /// # Errors
    /// Returns an error if the underlying `IPowerManager::releaseWakeLock` call fails.
    pub fn release(&mut self, now: Instant) -> Result<LeaseStatus, String> {
        if self.expires_at.take().is_some() {
            let res = self.backend.release();
            self.releases = self.releases.saturating_add(1);
            res?;
        }
        Ok(self.status(now))
    }

    /// Releases the wake lock if the sliding deadline has expired at `now`.
    ///
    /// Returns `Ok(true)` if an active lease expired and was released, `Ok(false)` otherwise.
    ///
    /// # Errors
    /// Returns an error if releasing the expired lock failed.
    pub fn expire_if_due(&mut self, now: Instant) -> Result<bool, String> {
        if let Some(deadline) = self.expires_at
            && now >= deadline
        {
            self.expires_at = None;
            let res = self.backend.release();
            self.releases = self.releases.saturating_add(1);
            res?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Returns the remaining duration until the active lease expires, or `None` if idle.
    #[must_use]
    pub fn next_timeout(&self, now: Instant) -> Option<Duration> {
        self.expires_at.map(|dl| dl.saturating_duration_since(now))
    }

    /// Returns a read-only snapshot of the current wake-lease state.
    #[must_use]
    pub fn status(&self, now: Instant) -> LeaseStatus {
        let remaining_ms = self.expires_at.map_or(0, |dl| {
            u64::try_from(dl.saturating_duration_since(now).as_millis()).unwrap_or(u64::MAX)
        });
        LeaseStatus {
            held: self.expires_at.is_some(),
            remaining_ms,
            default_ttl_ms: u64::try_from(self.config.default_ttl.as_millis()).unwrap_or(u64::MAX),
            max_ttl_ms: u64::try_from(self.config.max_ttl.as_millis()).unwrap_or(u64::MAX),
            acquisitions: self.acquisitions,
            extensions: self.extensions,
            releases: self.releases,
            backend: self.backend.backend_name(),
        }
    }

    /// Executes a parsed [`LeaseCommand`] and returns the updated [`LeaseStatus`].
    ///
    /// # Errors
    /// Returns an error if the underlying backend operation fails.
    pub fn handle_command(
        &mut self,
        now: Instant,
        cmd: LeaseCommand,
    ) -> Result<LeaseStatus, String> {
        let _ = self.expire_if_due(now);
        match cmd {
            LeaseCommand::Extend(ttl) => self.extend(now, ttl),
            LeaseCommand::Status => Ok(self.status(now)),
            LeaseCommand::Release => self.release(now),
        }
    }
}

impl<B: WakeLockBackend> Drop for WakeLeaseManager<B> {
    fn drop(&mut self) {
        if self.expires_at.take().is_some() {
            let _ = self.backend.release();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LeaseCommand, LeaseConfig, WakeLeaseManager, WakeLockBackend};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct MockState {
        held: bool,
        acquires: u32,
        releases: u32,
        fail_acquire: bool,
    }

    struct MockBackend {
        state: Rc<RefCell<MockState>>,
    }

    impl WakeLockBackend for MockBackend {
        fn backend_name(&self) -> &'static str {
            "mock"
        }

        fn acquire(&mut self, _tag: &str, _package: &str) -> Result<(), String> {
            let mut st = self.state.borrow_mut();
            if st.fail_acquire {
                return Err("denied".to_owned());
            }
            assert!(!st.held, "double acquire without release");
            st.held = true;
            st.acquires += 1;
            Ok(())
        }

        fn release(&mut self) -> Result<(), String> {
            let mut st = self.state.borrow_mut();
            assert!(st.held, "release without active acquire");
            st.held = false;
            st.releases += 1;
            Ok(())
        }
    }

    #[test]
    fn sliding_window_acquires_once_extends_in_memory_and_auto_expires() {
        let state = Rc::new(RefCell::new(MockState::default()));
        let mut cfg = LeaseConfig::new("com.termux");
        cfg.default_ttl = Duration::from_secs(10);
        cfg.max_ttl = Duration::from_secs(30);

        let mut mgr = WakeLeaseManager::new(
            MockBackend {
                state: Rc::clone(&state),
            },
            cfg,
        );
        let t0 = Instant::now();
        assert!(!mgr.is_held());
        assert_eq!(mgr.next_timeout(t0), None);

        // First touch acquires once.
        mgr.touch_on_rpc(t0).expect("touch 1");
        assert!(mgr.is_held());
        assert_eq!(state.borrow().acquires, 1);
        assert_eq!(mgr.next_timeout(t0), Some(Duration::from_secs(10)));

        // Second touch at t0 + 6s slides deadline to t0 + 16s with ZERO extra acquire syscalls.
        let t1 = t0 + Duration::from_secs(6);
        mgr.touch_on_rpc(t1).expect("touch 2");
        assert_eq!(state.borrow().acquires, 1);
        assert_eq!(mgr.status(t1).extensions, 1);
        assert_eq!(mgr.next_timeout(t1), Some(Duration::from_secs(10)));

        // Not expired at t0 + 15s.
        let t2 = t0 + Duration::from_secs(15);
        assert!(!mgr.expire_if_due(t2).expect("check"));
        assert!(mgr.is_held());

        // Expired at t0 + 16s -> auto-releases!
        let t3 = t0 + Duration::from_secs(16);
        assert!(mgr.expire_if_due(t3).expect("expire"));
        assert!(!mgr.is_held());
        assert_eq!(state.borrow().releases, 1);
        assert!(!state.borrow().held);
    }

    #[test]
    fn clamps_requested_ttl_and_releases_on_drop() {
        let state = Rc::new(RefCell::new(MockState::default()));
        let mut cfg = LeaseConfig::new("com.termux");
        cfg.default_ttl = Duration::from_secs(5);
        cfg.max_ttl = Duration::from_secs(20);

        let t0 = Instant::now();
        {
            let mut mgr = WakeLeaseManager::new(
                MockBackend {
                    state: Rc::clone(&state),
                },
                cfg,
            );
            let st = mgr
                .extend(t0, Some(Duration::from_secs(999)))
                .expect("clamped extend");
            assert!(st.held);
            assert_eq!(st.remaining_ms, 20_000);
            assert_eq!(state.borrow().acquires, 1);
        }
        // Drop released active wake lock cleanly.
        assert!(!state.borrow().held);
        assert_eq!(state.borrow().releases, 1);
    }

    #[test]
    fn parses_lease_commands_strictly() {
        assert_eq!(LeaseCommand::parse("").unwrap(), LeaseCommand::Extend(None));
        assert_eq!(
            LeaseCommand::parse("extend").unwrap(),
            LeaseCommand::Extend(None)
        );
        assert_eq!(
            LeaseCommand::parse("extend 5000").unwrap(),
            LeaseCommand::Extend(Some(Duration::from_millis(5000)))
        );
        assert_eq!(
            LeaseCommand::parse("2500").unwrap(),
            LeaseCommand::Extend(Some(Duration::from_millis(2500)))
        );
        assert_eq!(LeaseCommand::parse("status").unwrap(), LeaseCommand::Status);
        assert_eq!(
            LeaseCommand::parse("release").unwrap(),
            LeaseCommand::Release
        );
        assert!(LeaseCommand::parse("extend 0").is_err());
        assert!(LeaseCommand::parse("extend abc").is_err());
        assert!(LeaseCommand::parse("status extra").is_err());
        assert!(LeaseCommand::parse("bogus").is_err());
    }
}
