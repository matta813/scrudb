//! Deterministic Simulation Testing (DST) harness for `scrudb`.
//!
//! Provides a seedable PRNG ([`SimRng`]), a virtual clock ([`SimClock`]),
//! configurable fault injection ([`FaultSchedule`]), and a simulation runner
//! ([`SimWorld`]) that reproduces identical event and failure traces from the
//! same seed.

use std::fmt;

use crate::error::{DbError, Result};

/// Environment variable read by [`SimRng::from_env`] and [`SimWorld::from_env`].
pub const SEED_ENV_VAR: &str = "SCRUDB_SEED";

/// Default deterministic seed used when [`SEED_ENV_VAR`] is not set.
pub const DEFAULT_SEED: u64 = 0x5C80_DB01_2026_0001;

/// Xorshift64* multiplier constant.
const XORSHIFT64_STAR_MULT: u64 = 0x2545_F491_4F6C_DD1D;

/// Deterministic pseudo-random number generator based on `xorshift64*`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SimRng {
    seed: u64,
    state: u64,
}

impl SimRng {
    /// Creates a new [`SimRng`] from an explicit seed.
    ///
    /// A seed of `0` is internally mapped to a non-zero constant because
    /// `xorshift64*` has an absorbing state at `0`.
    pub const fn from_seed(seed: u64) -> Self {
        let state = if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        };
        Self { seed, state }
    }

    /// Creates a [`SimRng`] from the `SCRUDB_SEED` environment variable,
    /// falling back to [`DEFAULT_SEED`] if unset.
    ///
    /// Supports both decimal (`42`) and hexadecimal (`0x2a` / `0X2A`) values.
    pub fn from_env() -> Result<Self> {
        match std::env::var(SEED_ENV_VAR) {
            Ok(raw) => Ok(Self::from_seed(parse_seed(&raw)?)),
            Err(std::env::VarError::NotPresent) => Ok(Self::from_seed(DEFAULT_SEED)),
            Err(err) => Err(DbError::config_error(format!(
                "failed to read {SEED_ENV_VAR}: {err}"
            ))),
        }
    }

    /// Returns the original seed used to initialize this generator.
    pub const fn seed(&self) -> u64 {
        self.seed
    }

    /// Returns the next pseudo-random `u64`.
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(XORSHIFT64_STAR_MULT)
    }

    /// Returns a pseudo-random `usize` in `0..upper` (panics if `upper == 0`).
    pub fn next_usize(&mut self, upper: usize) -> usize {
        assert!(upper > 0, "upper bound must be greater than zero");
        (self.next_u64() as usize) % upper
    }

    /// Returns a pseudo-random `f64` uniformly distributed in `[0.0, 1.0)`.
    pub fn next_f64(&mut self) -> f64 {
        // Use the upper 53 bits for full IEEE-754 mantissa precision.
        const SCALE: f64 = 1.0 / ((1u64 << 53) as f64);
        ((self.next_u64() >> 11) as f64) * SCALE
    }

    /// Returns `true` with probability `probability` (clamped to `[0.0, 1.0]`).
    pub fn chance(&mut self, probability: f64) -> bool {
        if probability <= 0.0 {
            return false;
        }
        if probability >= 1.0 {
            return true;
        }
        self.next_f64() < probability
    }
}

fn parse_seed(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).map_err(|err| {
            DbError::config_error(format!("invalid hex {SEED_ENV_VAR} '{raw}': {err}"))
        })
    } else {
        trimmed
            .parse::<u64>()
            .map_err(|err| DbError::config_error(format!("invalid {SEED_ENV_VAR} '{raw}': {err}")))
    }
}

/// Deterministic virtual clock measured in microseconds since simulation start.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SimClock {
    now_us: u64,
}

impl SimClock {
    /// Creates a new virtual clock starting at `0`.
    pub const fn new() -> Self {
        Self { now_us: 0 }
    }

    /// Creates a new virtual clock starting at `start_us` microseconds.
    pub const fn starting_at_us(start_us: u64) -> Self {
        Self { now_us: start_us }
    }

    /// Returns the current virtual timestamp in microseconds.
    pub const fn now_us(&self) -> u64 {
        self.now_us
    }

    /// Returns the current virtual timestamp in whole milliseconds.
    pub const fn now_ms(&self) -> u64 {
        self.now_us / 1_000
    }

    /// Advances the clock by `delta_us` microseconds (saturating on overflow).
    pub fn advance_us(&mut self, delta_us: u64) {
        self.now_us = self.now_us.saturating_add(delta_us);
    }

    /// Advances the clock by `delta_ms` milliseconds (saturating on overflow).
    pub fn advance_ms(&mut self, delta_ms: u64) {
        self.advance_us(delta_ms.saturating_mul(1_000));
    }

    /// Resets the clock back to `0`.
    pub fn reset(&mut self) {
        self.now_us = 0;
    }
}

/// Category of fault that can be injected during deterministic simulation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum FaultKind {
    /// Transient storage read/write I/O error.
    IoError,
    /// Dropped network frame or connection reset.
    NetworkDrop,
    /// Reordered or delayed network packet.
    NetworkReorder,
    /// Delayed or stalled `fsync` completion.
    FsyncDelay,
    /// Bit-flip or checksum corruption on persisted bytes.
    Corruption,
}

impl FaultKind {
    /// Returns the stable lowercase label for this fault kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IoError => "io_error",
            Self::NetworkDrop => "network_drop",
            Self::NetworkReorder => "network_reorder",
            Self::FsyncDelay => "fsync_delay",
            Self::Corruption => "corruption",
        }
    }
}

impl fmt::Display for FaultKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Configurable fault injection schedule for IO and network simulation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FaultSchedule {
    /// Probability in `[0.0, 1.0]` of injecting [`FaultKind::IoError`].
    pub io_error_rate: f64,
    /// Probability in `[0.0, 1.0]` of injecting [`FaultKind::NetworkDrop`].
    pub network_drop_rate: f64,
    /// Probability in `[0.0, 1.0]` of injecting [`FaultKind::NetworkReorder`].
    pub network_reorder_rate: f64,
    /// Probability in `[0.0, 1.0]` of injecting [`FaultKind::FsyncDelay`].
    pub fsync_delay_rate: f64,
    /// Probability in `[0.0, 1.0]` of injecting [`FaultKind::Corruption`].
    pub corruption_rate: f64,
    /// Optional cap on total injected faults during a simulation run.
    pub max_injected_faults: Option<u64>,
    /// Number of faults injected so far by this schedule.
    injected_count: u64,
}

impl Default for FaultSchedule {
    fn default() -> Self {
        Self::none()
    }
}

impl FaultSchedule {
    /// Creates a fault schedule with all fault rates set to `0.0`.
    pub const fn none() -> Self {
        Self {
            io_error_rate: 0.0,
            network_drop_rate: 0.0,
            network_reorder_rate: 0.0,
            fsync_delay_rate: 0.0,
            corruption_rate: 0.0,
            max_injected_faults: None,
            injected_count: 0,
        }
    }

    /// Creates a mild chaos preset suitable for routine CI runs.
    pub const fn mild() -> Self {
        Self {
            io_error_rate: 0.02,
            network_drop_rate: 0.03,
            network_reorder_rate: 0.05,
            fsync_delay_rate: 0.05,
            corruption_rate: 0.005,
            max_injected_faults: Some(32),
            injected_count: 0,
        }
    }

    /// Sets the probability of [`FaultKind::IoError`].
    pub const fn with_io_error_rate(mut self, rate: f64) -> Self {
        self.io_error_rate = rate;
        self
    }

    /// Sets the probability of [`FaultKind::NetworkDrop`].
    pub const fn with_network_drop_rate(mut self, rate: f64) -> Self {
        self.network_drop_rate = rate;
        self
    }

    /// Sets the probability of [`FaultKind::NetworkReorder`].
    pub const fn with_network_reorder_rate(mut self, rate: f64) -> Self {
        self.network_reorder_rate = rate;
        self
    }

    /// Sets the probability of [`FaultKind::FsyncDelay`].
    pub const fn with_fsync_delay_rate(mut self, rate: f64) -> Self {
        self.fsync_delay_rate = rate;
        self
    }

    /// Sets the probability of [`FaultKind::Corruption`].
    pub const fn with_corruption_rate(mut self, rate: f64) -> Self {
        self.corruption_rate = rate;
        self
    }

    /// Limits the maximum number of faults injected by this schedule.
    pub const fn with_max_injected_faults(mut self, max: u64) -> Self {
        self.max_injected_faults = Some(max);
        self
    }

    /// Validates that every configured rate lies in `[0.0, 1.0]`.
    pub fn validate(&self) -> Result<()> {
        for (name, rate) in [
            ("io_error_rate", self.io_error_rate),
            ("network_drop_rate", self.network_drop_rate),
            ("network_reorder_rate", self.network_reorder_rate),
            ("fsync_delay_rate", self.fsync_delay_rate),
            ("corruption_rate", self.corruption_rate),
        ] {
            if !rate.is_finite() || !(0.0..=1.0).contains(&rate) {
                return Err(DbError::config_error(format!(
                    "fault rate '{name}' must be within 0.0..=1.0, got {rate}"
                )));
            }
        }
        Ok(())
    }

    /// Returns the configured probability for `kind`.
    pub const fn rate_for(&self, kind: FaultKind) -> f64 {
        match kind {
            FaultKind::IoError => self.io_error_rate,
            FaultKind::NetworkDrop => self.network_drop_rate,
            FaultKind::NetworkReorder => self.network_reorder_rate,
            FaultKind::FsyncDelay => self.fsync_delay_rate,
            FaultKind::Corruption => self.corruption_rate,
        }
    }

    /// Returns how many faults have been injected by this schedule so far.
    pub const fn injected_count(&self) -> u64 {
        self.injected_count
    }

    /// Resets the injected fault counter back to zero.
    pub fn reset_count(&mut self) {
        self.injected_count = 0;
    }

    /// Determines whether a fault of `kind` should be injected at this point.
    pub fn should_inject(&mut self, rng: &mut SimRng, kind: FaultKind) -> bool {
        if let Some(limit) = self.max_injected_faults
            && self.injected_count >= limit
        {
            return false;
        }
        if rng.chance(self.rate_for(kind)) {
            self.injected_count += 1;
            true
        } else {
            false
        }
    }
}

/// A single recorded event in a [`SimWorld`] execution trace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SimEvent {
    /// Monotonic simulation step counter.
    pub step: u64,
    /// Virtual timestamp in microseconds.
    pub timestamp_us: u64,
    /// Logical component emitting the event (e.g. `wal`, `pgwire`, `storage`).
    pub component: String,
    /// Human-readable event description.
    pub detail: String,
    /// Injected fault, if this event represents a fault injection.
    pub fault: Option<FaultKind>,
}

impl fmt::Display for SimEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.fault {
            Some(fault) => write!(
                f,
                "step={} t={}us component={} fault={} detail={}",
                self.step, self.timestamp_us, self.component, fault, self.detail
            ),
            None => write!(
                f,
                "step={} t={}us component={} detail={}",
                self.step, self.timestamp_us, self.component, self.detail
            ),
        }
    }
}

/// Outcome summary of a [`SimWorld`] simulation run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SimOutcome {
    /// Seed used to run the simulation.
    pub seed: u64,
    /// Total number of steps executed.
    pub steps: u64,
    /// Final virtual clock timestamp in microseconds.
    pub elapsed_us: u64,
    /// Total number of faults injected.
    pub injected_faults: u64,
    /// First failure encountered, if the simulation failed.
    pub failure: Option<String>,
}

/// Deterministic simulation world combining PRNG, virtual clock, fault
/// injection, and reproducible event tracing.
#[derive(Clone, Debug)]
pub struct SimWorld {
    /// Seeded pseudo-random generator driving all simulation decisions.
    pub rng: SimRng,
    /// Virtual clock advanced by the simulation.
    pub clock: SimClock,
    /// Active fault injection schedule.
    pub faults: FaultSchedule,
    step: u64,
    trace: Vec<SimEvent>,
    failure: Option<String>,
}

impl SimWorld {
    /// Creates a new simulation world from an explicit seed and fault schedule.
    pub fn new(seed: u64, faults: FaultSchedule) -> Result<Self> {
        faults.validate()?;
        Ok(Self {
            rng: SimRng::from_seed(seed),
            clock: SimClock::new(),
            faults,
            step: 0,
            trace: Vec::new(),
            failure: None,
        })
    }

    /// Creates a simulation world seeded from [`SEED_ENV_VAR`] (`SCRUDB_SEED`).
    pub fn from_env(faults: FaultSchedule) -> Result<Self> {
        faults.validate()?;
        Ok(Self {
            rng: SimRng::from_env()?,
            clock: SimClock::new(),
            faults,
            step: 0,
            trace: Vec::new(),
            failure: None,
        })
    }

    /// Returns the seed used to initialize this simulation world.
    pub const fn seed(&self) -> u64 {
        self.rng.seed()
    }

    /// Returns the number of steps recorded so far.
    pub const fn current_step(&self) -> u64 {
        self.step
    }

    /// Returns the recorded trace events.
    pub fn trace(&self) -> &[SimEvent] {
        &self.trace
    }

    /// Returns the first failure recorded, if any.
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// Records a normal event in the trace at the current step and timestamp.
    pub fn record_event(&mut self, component: &str, detail: impl Into<String>) {
        self.trace.push(SimEvent {
            step: self.step,
            timestamp_us: self.clock.now_us(),
            component: component.to_string(),
            detail: detail.into(),
            fault: None,
        });
    }

    /// Queries the fault schedule and records a fault event if triggered.
    pub fn maybe_inject_fault(
        &mut self,
        component: &str,
        kind: FaultKind,
        detail: impl Into<String>,
    ) -> bool {
        if self.faults.should_inject(&mut self.rng, kind) {
            self.trace.push(SimEvent {
                step: self.step,
                timestamp_us: self.clock.now_us(),
                component: component.to_string(),
                detail: detail.into(),
                fault: Some(kind),
            });
            true
        } else {
            false
        }
    }

    /// Marks the simulation as failed and appends a failure marker event.
    pub fn fail(&mut self, component: &str, reason: impl Into<String>) {
        let reason_str = reason.into();
        if self.failure.is_none() {
            self.failure = Some(reason_str.clone());
        }
        self.record_event(component, format!("FAILURE: {reason_str}"));
    }

    /// Executes `steps` iterations of `step_fn`, stopping early on `Err`.
    ///
    /// Each iteration advances the virtual clock by `1..=100` microseconds
    /// deterministically using `self.rng` so identical seeds always produce
    /// identical timings and traces.
    pub fn run_steps<F>(&mut self, steps: u64, mut step_fn: F) -> SimOutcome
    where
        F: FnMut(&mut Self, u64) -> std::result::Result<(), String>,
    {
        for _ in 0..steps {
            let current = self.step;
            let dt = 1 + (self.rng.next_u64() % 100);
            self.clock.advance_us(dt);
            if let Err(reason) = step_fn(self, current) {
                self.fail("sim", reason);
                self.step += 1;
                break;
            }
            self.step += 1;
        }

        SimOutcome {
            seed: self.seed(),
            steps: self.step,
            elapsed_us: self.clock.now_us(),
            injected_faults: self.faults.injected_count(),
            failure: self.failure.clone(),
        }
    }

    /// Renders the entire event trace with the reproducing seed header.
    pub fn render_trace(&self) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        let _ = writeln!(out, "seed=0x{:016x} steps={}", self.seed(), self.step);
        for event in &self.trace {
            let _ = writeln!(out, "{event}");
        }
        if let Some(failure) = &self.failure {
            let _ = writeln!(out, "outcome=FAIL reason={failure}");
        } else {
            let _ = writeln!(out, "outcome=OK");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rng_same_seed_reproduces_identical_sequence() {
        let mut a = SimRng::from_seed(12345);
        let mut b = SimRng::from_seed(12345);
        let seq_a: Vec<u64> = (0..16).map(|_| a.next_u64()).collect();
        let seq_b: Vec<u64> = (0..16).map(|_| b.next_u64()).collect();
        assert_eq!(seq_a, seq_b);
        assert_ne!(seq_a[0], 0);
    }

    #[test]
    fn rng_zero_seed_does_not_get_stuck() {
        let mut rng = SimRng::from_seed(0);
        let first = rng.next_u64();
        let second = rng.next_u64();
        assert_ne!(first, 0);
        assert_ne!(first, second);
    }

    #[test]
    fn rng_different_seeds_diverge() {
        let mut a = SimRng::from_seed(1);
        let mut b = SimRng::from_seed(2);
        assert_ne!(a.next_u64(), b.next_u64());
    }

    #[test]
    fn parse_seed_supports_decimal_and_hex() {
        assert_eq!(parse_seed("42").unwrap(), 42);
        assert_eq!(parse_seed("0x2a").unwrap(), 42);
        assert_eq!(parse_seed("0XFF").unwrap(), 255);
        assert!(parse_seed("not-a-seed").is_err());
    }

    #[test]
    fn clock_advances_and_resets() {
        let mut clock = SimClock::new();
        assert_eq!(clock.now_us(), 0);
        clock.advance_ms(5);
        assert_eq!(clock.now_us(), 5_000);
        assert_eq!(clock.now_ms(), 5);
        clock.advance_us(250);
        assert_eq!(clock.now_us(), 5_250);
        clock.reset();
        assert_eq!(clock.now_us(), 0);
    }

    #[test]
    fn fault_schedule_validates_and_respects_cap() {
        let bad = FaultSchedule::none().with_io_error_rate(1.5);
        assert!(bad.validate().is_err());

        let neg = FaultSchedule::none().with_network_drop_rate(-0.1);
        assert!(neg.validate().is_err());

        let mut schedule = FaultSchedule::none()
            .with_io_error_rate(1.0)
            .with_max_injected_faults(2);
        let mut rng = SimRng::from_seed(7);
        assert!(schedule.should_inject(&mut rng, FaultKind::IoError));
        assert!(schedule.should_inject(&mut rng, FaultKind::IoError));
        assert!(!schedule.should_inject(&mut rng, FaultKind::IoError));
        assert_eq!(schedule.injected_count(), 2);
    }

    #[test]
    fn sim_world_reproduces_identical_failure_trace() {
        let run = |seed| {
            let schedule = FaultSchedule::none()
                .with_io_error_rate(0.35)
                .with_network_drop_rate(0.25);
            let mut world = SimWorld::new(seed, schedule).unwrap();
            let outcome = world.run_steps(50, |w, step| {
                w.record_event("wal", format!("append lsn={step}"));
                if w.maybe_inject_fault("wal", FaultKind::IoError, "disk write error") {
                    return Err(format!("wal write failed at step {step}"));
                }
                if w.maybe_inject_fault("pgwire", FaultKind::NetworkDrop, "connection reset") {
                    w.record_event("pgwire", "retrying frame");
                }
                Ok(())
            });
            (outcome, world.render_trace())
        };

        let (out1, trace1) = run(0xDEAD_BEEF);
        let (out2, trace2) = run(0xDEAD_BEEF);
        assert_eq!(out1, out2);
        assert_eq!(trace1, trace2);
        assert!(out1.failure.is_some());
        assert!(trace1.contains("seed=0x00000000deadbeef"));
        assert!(trace1.contains("outcome=FAIL"));
    }
}
