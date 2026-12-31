//! Two operating points qualified for the ROCK 4D NPU. All cores share a rail.

use alloc::sync::{Arc, Weak};

use ax_sync::RawSpinLock;

use super::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Point {
    pub hz: u32,
    pub uv: u32,
}

pub(super) const IDLE: Point = Point {
    hz: 700_000_000,
    uv: 775_000,
};
pub(super) const ACTIVE: Point = Point {
    hz: 800_000_000,
    uv: 800_000,
};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
enum GateState {
    #[default]
    Awake,
    Gating,
    Gated,
}

impl Point {
    pub fn for_rate(hz: u32) -> Result<Self, Error> {
        [IDLE, ACTIVE]
            .into_iter()
            .find(|opp| opp.hz == hz)
            .ok_or(Error::InvalidData)
    }
}

pub(super) trait Hardware {
    fn read(&mut self) -> Result<Point, Error>;
    fn set_voltage(&mut self, uv: u32) -> Result<(), Error>;
    fn set_rate(&mut self, hz: u32) -> Result<(), Error>;

    /// Enter the deepest idle state. `Ok(false)` means the backend does not
    /// implement it and the existing low-OPP idle behaviour must be retained.
    fn power_off_idle(&mut self) -> Result<bool, Error> {
        Ok(false)
    }

    fn power_on_idle(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

fn verify(hw: &mut impl Hardware, expected: Point, meter: &Meter) -> Result<(), Error> {
    meter.check_online()?;
    let actual = hw.read()?;
    log::info!("rknpu opp readback hz={} uv={}", actual.hz, actual.uv);
    if actual == expected {
        Ok(())
    } else {
        Err(Error::InvalidData)
    }
}

/// Never advance past an unconfirmed write. Both intermediate states
/// keep the slower clock on the higher voltage.
fn transition(hw: &mut impl Hardware, hz: u32, meter: &Meter) -> Result<Point, Error> {
    let target = Point::for_rate(hz)?;
    meter.check_online()?;
    // A regulator bus error is retryable only before any write. Never replay
    // a write or retry its verification against a possibly changed rail.
    let current = match hw.read() {
        Err(Error::PowerRead) => {
            meter.check_online()?;
            hw.read()?
        }
        read => read?,
    };
    let safe = Point {
        hz: IDLE.hz,
        uv: ACTIVE.uv,
    };
    // A failed second write may have left the verified intermediate point.
    // A fresh read is mandatory before resuming either direction.
    if current == target {
        return Ok(target);
    }
    if current != safe {
        if current != Point::for_rate(current.hz)? {
            return Err(Error::InvalidData);
        }
        meter.check_online()?;
        if target == ACTIVE {
            hw.set_voltage(target.uv)?;
        } else {
            hw.set_rate(target.hz)?;
        }
        verify(hw, safe, meter)?;
    }
    meter.check_online()?;
    if target == ACTIVE {
        hw.set_rate(target.hz)?;
    } else {
        hw.set_voltage(target.uv)?;
    }
    verify(hw, target, meter)?;
    Ok(target)
}

const WINDOW_NS: u64 = 100_000_000;
const IDLE_GATE_QUIET_WINDOWS: u8 = 5;

#[derive(Default)]
struct Activity {
    running: u32,
    last_ns: u64,
    busy_ns: [u64; 2],
    suspended: bool,
    suspension_epoch: u64,
    quarantined: bool,
    gate: GateState,
    pending_wakes: u32,
}

impl Activity {
    fn admission_epoch(&self) -> Result<u64, Error> {
        if self.quarantined {
            Err(Error::Quarantined)
        } else if self.suspended {
            Err(Error::PowerSuspended)
        } else {
            Ok(self.suspension_epoch)
        }
    }

    // All timestamps are read under the short meter lock. Charge precisely the
    // part of an in-flight job that falls before this event or sample boundary.
    fn advance(&mut self, now: u64) {
        let elapsed = now.saturating_sub(self.last_ns);
        self.last_ns = now;
        for (index, busy) in self.busy_ns.iter_mut().enumerate() {
            if self.running & (1 << index) != 0 {
                *busy = busy.saturating_add(elapsed);
            }
        }
    }
}

/// Shared only for accounting, never held across a submission or a rail access.
pub(super) struct Meter {
    activity: RawSpinLock<Activity>,
    clock: fn() -> u64,
}

pub(super) struct Execution {
    meter: Arc<Meter>,
    mask: u32,
}

/// Keeps the governor from powering the NPU down while a submit is between
/// admission and obtaining its lease. Dropping an unsuccessful attempt also
/// releases the reservation.
pub(super) struct WakeReservation {
    meter: Arc<Meter>,
}

impl Drop for WakeReservation {
    fn drop(&mut self) {
        let mut activity = self.meter.activity.lock();
        activity.pending_wakes = activity.pending_wakes.saturating_sub(1);
    }
}

impl Drop for Execution {
    fn drop(&mut self) {
        let mut activity = self.meter.activity.lock();
        activity.advance((self.meter.clock)());
        activity.running &= !self.mask;
    }
}

impl Meter {
    // Admit one operation at a time. Quarantine cannot cancel in-flight I/O
    // and never waits for a clock or regulator transaction to complete.
    fn check_online(&self) -> Result<(), Error> {
        if self.activity.lock().quarantined {
            return Err(Error::Quarantined);
        }
        Ok(())
    }

    pub(super) fn admission_epoch(&self) -> Result<u64, Error> {
        self.activity.lock().admission_epoch()
    }

    pub(super) fn reserve_wake(self: &Arc<Self>) -> Result<(WakeReservation, bool), Error> {
        let mut activity = self.activity.lock();
        activity.admission_epoch()?;
        activity.pending_wakes = activity.pending_wakes.saturating_add(1);
        let must_resume = activity.gate != GateState::Awake;
        Ok((
            WakeReservation {
                meter: Arc::clone(self),
            },
            must_resume,
        ))
    }

    pub(super) fn begin(self: &Arc<Self>, mask: u32, epoch: u64) -> Result<Execution, Error> {
        let mut activity = self.activity.lock();
        if activity.admission_epoch()? != epoch {
            return Err(Error::PowerSuspended);
        }
        if activity.gate != GateState::Awake {
            return Err(Error::PowerSuspended);
        }
        if mask == 0 || mask & !3 != 0 || mask & activity.running != 0 {
            return Err(Error::InvalidData);
        }
        activity.advance((self.clock)());
        activity.running |= mask;
        Ok(Execution {
            meter: Arc::clone(self),
            mask,
        })
    }

    pub(super) fn quarantine(&self) {
        self.activity.lock().quarantined = true;
    }

    pub(super) fn is_quarantined(&self) -> bool {
        self.activity.lock().quarantined
    }
}

/// A single worker owns this token. Dropping the task, including a cancelled
/// entry or an early return, expires the controller's weak registration.
pub struct GovernorWorker(Arc<()>);

pub(super) struct Governor<H> {
    hw: H,
    pub(super) meter: Arc<Meter>,
    worker: Weak<()>,
    point: Point,
    previous_ns: u64,
    quiet: u8,
    gate_unavailable: bool,
}

impl<H: Hardware> Governor<H> {
    pub(super) fn new(hw: H, clock: fn() -> u64) -> Self {
        Self {
            hw,
            meter: Arc::new(Meter {
                activity: RawSpinLock::new(Activity::default()),
                clock,
            }),
            worker: Weak::new(),
            point: ACTIVE,
            previous_ns: 0,
            quiet: 0,
            gate_unavailable: false,
        }
    }

    pub(super) fn read(&mut self) -> Result<Point, Error> {
        // A gated domain's clock/ranges are off. Reading them directly can
        // block, so expose the last fully confirmed operating point instead.
        // `maybe_power_off` only gates at IDLE after that point has been
        // verified by the hardware readback before the gate.
        let gated = {
            let activity = self.meter.activity.lock();
            activity.gate == GateState::Gated && !activity.quarantined
        };
        if gated {
            return Ok(self.point);
        }
        self.hw.read()
    }

    fn switch(&mut self, target: Point, new_worker: bool) -> Result<(), Error> {
        let result = transition(&mut self.hw, target.hz, &self.meter);
        // Commit under the same short lock as quarantine, after all I/O.
        let mut activity = self.meter.activity.lock();
        if activity.quarantined {
            self.worker = Weak::new();
            return Err(Error::Quarantined);
        }
        match result {
            Ok(point) => {
                self.point = point;
                activity.suspended = false;
                // Repeated SetFreq calls must not starve an active window.
                if new_worker {
                    self.previous_ns = (self.meter.clock)();
                    activity.advance(self.previous_ns);
                    activity.busy_ns = [0; 2];
                    self.quiet = 0;
                }
                Ok(())
            }
            Err(error) => {
                // Leave the last confirmed safe ordering intact. Do not issue
                // another write blindly or admit work until a validated request.
                if !activity.suspended {
                    // A successful restart clears the pause but never revives
                    // a request that was waiting when the rail failed.
                    activity.suspension_epoch = activity.suspension_epoch.wrapping_add(1);
                    activity.suspended = true;
                }
                self.worker = Weak::new();
                Err(error)
            }
        }
    }

    pub(super) fn request(
        &mut self,
        hz: u32,
        spawn: impl FnOnce(GovernorWorker) -> Result<(), Error>,
    ) -> Result<u32, Error> {
        let target = Point::for_rate(hz)?;
        self.meter.check_online()?;
        if self.meter.activity.lock().gate != GateState::Awake {
            self.resume_idle_power()?;
        }
        // The controller is exclusively borrowed until commit. A new task
        // cannot sample an incomplete policy. Allocation/publication failure
        // precedes the first hardware write and cannot change the old window.
        let new_worker = self.worker.strong_count() == 0;
        if new_worker {
            let token = Arc::new(());
            let registration = Arc::downgrade(&token);
            spawn(GovernorWorker(token))?;
            if registration.strong_count() == 0 {
                return Err(Error::NotFound);
            }
            self.worker = registration;
        }
        self.switch(target, new_worker)?;
        Ok(hz)
    }

    pub(super) fn poll(&mut self, worker: &GovernorWorker) -> Result<(), Error> {
        if !self.worker.ptr_eq(&Arc::downgrade(&worker.0)) {
            return Err(Error::NotFound);
        }
        let (now, elapsed, busy) = {
            let mut activity = self.meter.activity.lock();
            if activity.quarantined {
                self.worker = Weak::new();
                return Err(Error::Quarantined);
            }
            let now = (self.meter.clock)();
            let elapsed = now.saturating_sub(self.previous_ns);
            if elapsed < WINDOW_NS {
                return Ok(());
            }
            self.previous_ns = now;
            activity.advance(now);
            (now, elapsed, core::mem::take(&mut activity.busy_ns))
        };

        // Both engines share one supply. A single busy engine is sufficient
        // to raise the common clock. Never double count overlapping work.
        let peak = busy[0].max(busy[1]);
        let target = if peak == 0 {
            self.quiet = self.quiet.saturating_add(1);
            (self.quiet >= 3).then_some(IDLE)
        } else {
            self.quiet = 0;
            (peak.saturating_mul(10) >= elapsed).then_some(ACTIVE)
        };
        if let Some(point) = target
            && point != self.point
        {
            log::info!(
                "rknpu load t_ns={now} core_busy_ns={busy:?} window_ns={elapsed} target_hz={}",
                point.hz
            );
            self.switch(point, false)?;
        }
        self.maybe_power_off();
        Ok(())
    }

    fn maybe_power_off(&mut self) {
        if self.gate_unavailable || self.point != IDLE || self.quiet < IDLE_GATE_QUIET_WINDOWS {
            return;
        }
        {
            let mut activity = self.meter.activity.lock();
            if activity.quarantined
                || activity.gate != GateState::Awake
                || activity.running != 0
                || activity.pending_wakes != 0
            {
                return;
            }
            // New arrivals observe Gating and wait for the controller lock.
            activity.gate = GateState::Gating;
        }
        log::info!("rknpu idle gate: entering clock-gated state");
        match self.hw.power_off_idle() {
            Ok(true) => {
                self.meter.activity.lock().gate = GateState::Gated;
                log::info!("rknpu idle clocks gated");
            }
            Ok(false) => {
                self.meter.activity.lock().gate = GateState::Awake;
                self.gate_unavailable = true;
            }
            Err(Error::Quarantined) => {
                // The hardware could not be put back into a confirmed state.
                // Keep the gate non-awake and quarantine admission instead of
                // falling back to "awake" on a partially powered domain.
                self.meter.quarantine();
                self.meter.activity.lock().gate = GateState::Gated;
                self.worker = Weak::new();
                log::warn!("rknpu idle gate rollback could not be confirmed; device quarantined");
            }
            Err(error) => {
                self.meter.activity.lock().gate = GateState::Awake;
                self.gate_unavailable = true;
                log::warn!("rknpu idle gate failed, keeping DVFS idle: {error:?}");
            }
        }
    }

    /// Called with the controller lock held before a new submission claims a
    /// core. The caller must already own a `WakeReservation`.
    pub(super) fn resume_idle_power(&mut self) -> Result<(), Error> {
        let gate = {
            let activity = self.meter.activity.lock();
            activity.admission_epoch()?;
            activity.gate
        };
        match gate {
            GateState::Awake => return Ok(()),
            GateState::Gated => {}
            GateState::Gating => return Err(Error::PowerSuspended),
        }
        self.hw.power_on_idle()?;
        let actual = self.hw.read()?;
        if actual != self.point {
            return Err(Error::InvalidData);
        }
        let mut activity = self.meter.activity.lock();
        activity.admission_epoch()?;
        activity.gate = GateState::Awake;
        self.quiet = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::{
        super::{Admission, RKNPU_CORE_AUTO_MASK, RknpuType, tests::build_mock_runtime},
        *,
    };

    enum Fault {
        ReadFailures(usize),
        SecondWrite,
        FinalRead,
        QuarantineOnReadback(usize, Arc<Meter>),
    }

    struct Sequence {
        at: Point,
        writes: Vec<Point>,
        stale: bool,
        fault: Option<Fault>,
    }

    impl Sequence {
        fn write(&mut self, next: Point) -> Result<(), Error> {
            self.writes.push(next);
            if self.writes.len() == 2 && matches!(self.fault, Some(Fault::SecondWrite)) {
                return Err(Error::InvalidData);
            }
            if !self.stale {
                self.at = next;
            }
            Ok(())
        }
    }

    impl Hardware for Sequence {
        fn read(&mut self) -> Result<Point, Error> {
            if let Some(Fault::ReadFailures(left)) = &mut self.fault
                && *left != 0
            {
                *left -= 1;
                return Err(Error::PowerRead);
            }
            if self.writes.len() == 2 && matches!(self.fault, Some(Fault::FinalRead)) {
                return Err(Error::InvalidData);
            }
            if let Some(Fault::QuarantineOnReadback(n, meter)) = &self.fault
                && self.writes.len() == *n
            {
                meter.quarantine();
            }
            Ok(self.at)
        }

        fn set_voltage(&mut self, uv: u32) -> Result<(), Error> {
            self.write(Point { uv, ..self.at })
        }

        fn set_rate(&mut self, hz: u32) -> Result<(), Error> {
            self.write(Point { hz, ..self.at })
        }
    }

    #[test]
    fn only_the_initial_regulator_read_can_retry_once() {
        let mut control = governor();
        control.hw.fault = Some(Fault::ReadFailures(2));
        assert_eq!(
            transition(&mut control.hw, IDLE.hz, &control.meter),
            Err(Error::PowerRead)
        );
        assert!(control.hw.writes.is_empty());
        control.hw.fault = Some(Fault::ReadFailures(1));
        assert_eq!(
            transition(&mut control.hw, IDLE.hz, &control.meter),
            Ok(IDLE)
        );
        assert_eq!(control.hw.writes.len(), 2);
    }

    #[test]
    fn both_directions_require_confirmed_headroom_before_the_second_write() {
        let meter = governor().meter;
        let mid = Point {
            hz: IDLE.hz,
            uv: ACTIVE.uv,
        };
        for (from, to) in [(IDLE, ACTIVE), (ACTIVE, IDLE)] {
            let mut seq = Sequence {
                at: from,
                writes: Vec::new(),
                stale: false,
                fault: None,
            };
            assert_eq!(
                transition(&mut seq, 750_000_000, &meter),
                Err(Error::InvalidData)
            );
            assert!(seq.writes.is_empty());
            assert_eq!(transition(&mut seq, to.hz, &meter), Ok(to));
            assert_eq!(seq.writes, [mid, to]);
            seq.stale = true;
            seq.writes.clear();
            assert_eq!(
                transition(&mut seq, from.hz, &meter),
                Err(Error::InvalidData)
            );
            assert_eq!(seq.writes, [mid]);
            seq.at = mid;
            seq.stale = false;
            seq.writes.clear();
            assert_eq!(transition(&mut seq, from.hz, &meter), Ok(from));
            assert_eq!(seq.writes, [from]);
        }
    }

    extern crate std;

    std::thread_local! {
        static NOW: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
    }

    fn clock() -> u64 {
        NOW.get()
    }

    fn governor() -> Governor<Sequence> {
        NOW.set(0);
        Governor::new(
            Sequence {
                at: ACTIVE,
                writes: Vec::new(),
                stale: false,
                fault: None,
            },
            clock,
        )
    }

    fn start<H: Hardware>(control: &mut Governor<H>, point: Point) -> GovernorWorker {
        let mut handle = None;
        assert_eq!(
            control.request(point.hz, |worker| {
                handle = Some(worker);
                Ok(())
            }),
            Ok(point.hz)
        );
        handle.expect("a stopped worker must restart")
    }

    #[test]
    fn suspension_wins_over_contention_and_queue_deadline() {
        let (mut rt, _pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        let mut control = governor();
        Arc::get_mut(&mut rt).unwrap().meter = Some(control.meter.clone());
        let _worker = start(&mut control, ACTIVE);
        let _holder = rt.acquire_cores(1, true, 0, clock, &mut || {}).unwrap();
        let mut metrics = Admission::default();
        let queued = rt.acquire_measured(
            1,
            false,
            1,
            clock,
            &mut || {
                control.hw.stale = true;
                assert_eq!(
                    control.request(IDLE.hz, |_| unreachable!()),
                    Err(Error::InvalidData)
                );
                NOW.set(1_000_000);
            },
            &mut metrics,
        );
        assert!(matches!(queued, Err(Error::PowerSuspended)));
        assert!(metrics.queued && !metrics.queue_timeout);
        for mask in [1, 2] {
            assert!(matches!(
                rt.acquire_cores(mask, true, 0, clock, &mut || {}),
                Err(Error::PowerSuspended)
            ));
        }
        assert_eq!(rt.telemetry_snapshot().busy_rejects, 0);
        assert_eq!(rt.telemetry_snapshot().wait_ns_total, 1_000_000);
    }

    #[test]
    fn reservation_invalidated_before_lease_does_not_leak_or_count_a_job() {
        let (mut rt, _pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        let mut control = governor();
        Arc::get_mut(&mut rt).unwrap().meter = Some(control.meter.clone());
        let _worker = start(&mut control, ACTIVE);
        let epoch = rt.admission_epoch().unwrap();
        let reserved = rt
            .try_claim_locked(&mut rt.scheduler.lock(), 1, None, epoch)
            .unwrap();
        control.hw.stale = true;
        assert_eq!(
            control.request(IDLE.hz, |_| unreachable!()),
            Err(Error::InvalidData)
        );
        control.hw.stale = false;
        let _restarted = start(&mut control, ACTIVE);
        assert!(matches!(
            rt.build_lease(reserved, reserved, epoch, clock),
            Err(Error::PowerSuspended)
        ));
        assert_eq!(rt.telemetry_snapshot().submit_total, 0);
        let _fresh = rt.acquire_cores(1, true, 0, clock, &mut || {}).unwrap();
        assert_eq!(rt.telemetry_snapshot().submit_total, 1);
    }

    #[test]
    fn review_new_same_core_request_before_stale_thread_resumes() {
        let (mut rt, _pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        let mut control = governor();
        Arc::get_mut(&mut rt).unwrap().meter = Some(control.meter.clone());
        let _worker = start(&mut control, ACTIVE);
        let epoch = rt.admission_epoch().unwrap();
        let reserved = rt
            .try_claim_locked(&mut rt.scheduler.lock(), 1, None, epoch)
            .unwrap();
        control.hw.stale = true;
        assert_eq!(
            control.request(IDLE.hz, |_| unreachable!()),
            Err(Error::InvalidData)
        );
        control.hw.stale = false;
        let _restarted = start(&mut control, ACTIVE);
        // Keep the old caller paused until the new caller has tried to claim the core.
        let fresh = rt.acquire_cores(1, true, 0, clock, &mut || {});
        assert!(matches!(
            rt.build_lease(reserved, reserved, epoch, clock),
            Err(Error::PowerSuspended)
        ));
        let fresh = fresh.expect("stale reservation blocked a fresh same-core request");
        assert_eq!(rt.telemetry_snapshot().submit_total, 1);
        assert!(matches!(
            rt.acquire_cores(1, true, 0, clock, &mut || {}),
            Err(Error::Busy)
        ));
        drop(fresh);
        assert!(rt.acquire_cores(1, true, 0, clock, &mut || {}).is_ok());
    }

    #[test]
    fn recovery_excludes_stale_fixed_and_auto_waiters_without_bypassing_live_ones() {
        for mask in [1, RKNPU_CORE_AUTO_MASK] {
            for fault in [false, true] {
                let (mut rt, _pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
                let mut control = governor();
                Arc::get_mut(&mut rt).unwrap().meter = Some(control.meter.clone());
                let _worker = start(&mut control, ACTIVE);
                let mut holder = Some(rt.acquire_cores(1, true, 0, clock, &mut || {}).unwrap());
                let _peer = rt.acquire_cores(2, true, 0, clock, &mut || {}).unwrap();
                let old = rt.acquire_cores(mask, false, 10, clock, &mut || {
                    if fault {
                        control.hw.stale = true;
                        assert_eq!(
                            control.request(IDLE.hz, |_| unreachable!()),
                            Err(Error::InvalidData)
                        );
                        control.hw.stale = false;
                        let _new = start(&mut control, ACTIVE);
                    }
                    drop(holder.take().unwrap());
                    let fresh = rt.acquire_cores(1, true, 0, clock, &mut || {});
                    if fault {
                        assert!(fresh.is_ok(), "stale waiter blocked a free core");
                    } else {
                        assert!(matches!(fresh, Err(Error::Busy)));
                    }
                });
                if fault {
                    assert!(matches!(old, Err(Error::PowerSuspended)));
                } else {
                    assert!(old.is_ok());
                }
                drop(old);
                assert!(rt.acquire_cores(1, true, 0, clock, &mut || {}).is_ok());
            }
        }
    }

    #[test]
    fn overlapping_load_is_charged_per_core_across_sample_boundaries() {
        let mut control = governor();
        let worker = start(&mut control, IDLE);
        let first = control.meter.begin(1, 0).unwrap();
        let second = control.meter.begin(2, 0).unwrap();
        NOW.set(6 * WINDOW_NS / 100);
        drop((first, second));
        NOW.set(WINDOW_NS);
        control.poll(&worker).unwrap();
        // Two overlapping 6% loads do not reach the 10% per-core threshold.
        assert_eq!(control.read(), Ok(IDLE));

        let running = control.meter.begin(2, 0).unwrap();
        for window in 2..=7 {
            NOW.set(window * WINDOW_NS);
            control.poll(&worker).unwrap();
            assert_eq!(control.read(), Ok(ACTIVE));
            assert_eq!(control.previous_ns, clock());
        }
        drop(running);
        for window in 8..=9 {
            NOW.set(window * WINDOW_NS);
            control.poll(&worker).unwrap();
            assert_eq!(control.read(), Ok(ACTIVE));
        }
        let running = control.meter.begin(1, 0).unwrap();
        NOW.set(10 * WINDOW_NS);
        drop(running);
        for window in 10..=13 {
            NOW.set(window * WINDOW_NS);
            control.poll(&worker).unwrap();
            assert_eq!(control.read(), Ok(if window == 13 { IDLE } else { ACTIVE }));
        }
    }

    #[test]
    fn repeated_requests_preserve_busy_time_and_the_sample_deadline() {
        let mut control = governor();
        let worker = start(&mut control, IDLE);
        let _running = control.meter.begin(2, 0).unwrap();
        for tick in 1..=6 {
            NOW.set(tick * WINDOW_NS / 2);
            control
                .request(IDLE.hz, |_| panic!("duplicate worker"))
                .unwrap();
            if tick % 2 == 0 {
                control.poll(&worker).unwrap();
                assert_eq!(control.previous_ns, clock());
                assert_eq!(control.read(), Ok(ACTIVE));
            }
        }
    }

    #[test]
    fn quarantine_during_either_readback_stops_the_transition_and_retires_the_worker() {
        for (from, to) in [(IDLE, ACTIVE), (ACTIVE, IDLE)] {
            for n in [1, 2] {
                let mut control = governor();
                let old = start(&mut control, from);
                control.hw.writes.clear();
                control.hw.fault = Some(Fault::QuarantineOnReadback(n, Arc::clone(&control.meter)));
                assert_eq!(
                    control.request(to.hz, |_| panic!("duplicate worker")),
                    Err(Error::Quarantined)
                );
                assert_eq!(control.hw.writes.len(), n);
                assert_eq!(control.point, from);
                assert_eq!(control.poll(&old), Err(Error::NotFound));
                assert!(matches!(control.meter.begin(1, 0), Err(Error::Quarantined)));
            }
        }
    }

    #[test]
    fn failed_second_write_or_final_read_requires_a_fresh_verified_restart() {
        let mid = Point {
            hz: IDLE.hz,
            uv: ACTIVE.uv,
        };
        for (from, to) in [(IDLE, ACTIVE), (ACTIVE, IDLE)] {
            for (failure, actual) in [(Fault::SecondWrite, mid), (Fault::FinalRead, to)] {
                let mut control = governor();
                let old = start(&mut control, from);
                control.hw.writes.clear();
                control.hw.fault = Some(failure);
                assert_eq!(
                    control.request(to.hz, |_| panic!("duplicate worker")),
                    Err(Error::InvalidData)
                );
                assert_eq!(control.hw.writes, [mid, to]);
                assert_eq!(control.hw.at, actual);
                assert_eq!(control.point, from);
                assert!(matches!(
                    control.meter.begin(1, 0),
                    Err(Error::PowerSuspended)
                ));
                assert_eq!(control.poll(&old), Err(Error::NotFound));

                control.hw.fault = None;
                control.hw.writes.clear();
                let worker = start(&mut control, to);
                if actual == mid {
                    assert_eq!(control.hw.writes, [to]);
                } else {
                    assert!(control.hw.writes.is_empty());
                }
                assert_eq!(control.read(), Ok(to));
                let epoch = control.meter.admission_epoch().unwrap();
                drop(control.meter.begin(3, epoch).unwrap());
                control.poll(&worker).unwrap();
            }
        }
    }

    #[test]
    fn failed_publication_preserves_the_previous_opp_and_policy() {
        let mut control = governor();
        let worker = start(&mut control, ACTIVE);
        NOW.set(WINDOW_NS);
        control.poll(&worker).unwrap();
        drop(worker);
        NOW.set(2 * WINDOW_NS);
        assert_eq!(
            control.request(IDLE.hz, |_| Err(Error::NoMemory)),
            Err(Error::NoMemory)
        );
        assert_eq!(control.request(IDLE.hz, |_| Ok(())), Err(Error::NotFound));
        assert!(control.hw.writes.is_empty());
        assert_eq!(control.read(), Ok(ACTIVE));
        assert_eq!(control.previous_ns, WINDOW_NS);
        assert_eq!(control.quiet, 1);
        let _restarted = start(&mut control, IDLE);
        assert_eq!(control.read(), Ok(IDLE));
    }

    #[test]
    fn poll_fault_retires_the_worker_and_requires_a_verified_restart() {
        let mut control = governor();
        let old = start(&mut control, IDLE);
        assert_eq!(
            control.request(IDLE.hz, |_| panic!("duplicate worker")),
            Ok(IDLE.hz)
        );
        let running = control.meter.begin(1, 0).unwrap();
        control.hw.stale = true;
        NOW.set(WINDOW_NS);
        assert_eq!(control.poll(&old), Err(Error::InvalidData));
        drop(running);
        assert!(matches!(
            control.meter.begin(1, 0),
            Err(Error::PowerSuspended)
        ));

        control.hw.stale = false;
        let worker = start(&mut control, ACTIVE);
        assert_eq!(control.poll(&old), Err(Error::NotFound));
        drop(old);
        control.poll(&worker).unwrap();
        let epoch = control.meter.admission_epoch().unwrap();
        drop(control.meter.begin(3, epoch).unwrap());
        control.meter.quarantine();
        assert_eq!(control.poll(&worker), Err(Error::Quarantined));
        assert_eq!(
            control.request(IDLE.hz, |_| panic!("terminal device")),
            Err(Error::Quarantined)
        );
    }

    struct IdleGateSequence {
        at: Point,
        gated: bool,
        gate_calls: u32,
        resume_calls: u32,
        fail_gate: bool,
        quarantine_gate: bool,
    }

    impl Hardware for IdleGateSequence {
        fn read(&mut self) -> Result<Point, Error> {
            Ok(self.at)
        }

        fn set_voltage(&mut self, uv: u32) -> Result<(), Error> {
            self.at.uv = uv;
            Ok(())
        }

        fn set_rate(&mut self, hz: u32) -> Result<(), Error> {
            self.at.hz = hz;
            Ok(())
        }

        fn power_off_idle(&mut self) -> Result<bool, Error> {
            self.gate_calls += 1;
            if self.quarantine_gate {
                return Err(Error::Quarantined);
            }
            if self.fail_gate {
                return Err(Error::InvalidData);
            }
            self.gated = true;
            Ok(true)
        }

        fn power_on_idle(&mut self) -> Result<(), Error> {
            self.resume_calls += 1;
            self.gated = false;
            Ok(())
        }
    }

    fn gated_governor() -> Governor<IdleGateSequence> {
        NOW.set(0);
        Governor::new(
            IdleGateSequence {
                at: ACTIVE,
                gated: false,
                gate_calls: 0,
                resume_calls: 0,
                fail_gate: false,
                quarantine_gate: false,
            },
            clock,
        )
    }

    fn poll_windows<H: Hardware>(control: &mut Governor<H>, worker: &GovernorWorker, count: u32) {
        for _ in 0..count {
            NOW.set(NOW.get() + WINDOW_NS);
            control.poll(worker).unwrap();
        }
    }

    #[test]
    fn idle_gate_waits_for_quiet_idle_and_resumes_before_begin() {
        let mut control = gated_governor();
        let worker = start(&mut control, ACTIVE);
        poll_windows(&mut control, &worker, 2);
        assert_eq!(control.read(), Ok(ACTIVE));
        poll_windows(&mut control, &worker, 1);
        assert_eq!(control.read(), Ok(IDLE));
        assert!(!control.hw.gated);
        poll_windows(&mut control, &worker, 2);
        assert!(control.hw.gated);
        assert_eq!(control.hw.gate_calls, 1);

        let (reservation, must_resume) = control.meter.reserve_wake().unwrap();
        assert!(must_resume);
        control.resume_idle_power().unwrap();
        assert!(!control.hw.gated);
        assert_eq!(control.hw.at, IDLE);
        let epoch = control.meter.admission_epoch().unwrap();
        let execution = control.meter.begin(1, epoch).unwrap();
        drop(reservation);
        NOW.set(NOW.get() + 1_000_000);
        drop(execution);
        poll_windows(&mut control, &worker, 1);
        assert!(!control.hw.gated);
        assert_eq!(control.quiet, 0);
        poll_windows(&mut control, &worker, 5);
        assert!(control.hw.gated);
        assert_eq!(control.hw.gate_calls, 2);
    }

    #[test]
    fn pending_admission_keeps_npu_awake_until_its_wake_reservation_drops() {
        let mut control = gated_governor();
        let worker = start(&mut control, ACTIVE);
        let (reservation, must_resume) = control.meter.reserve_wake().unwrap();
        assert!(!must_resume);
        poll_windows(&mut control, &worker, 8);
        assert_eq!(control.read(), Ok(IDLE));
        assert!(!control.hw.gated);
        assert_eq!(control.hw.gate_calls, 0);
        drop(reservation);
        poll_windows(&mut control, &worker, 5);
        assert!(control.hw.gated);
        assert_eq!(control.hw.gate_calls, 1);
    }

    #[test]
    fn gate_failure_keeps_confirmed_low_opp_and_does_not_retire_worker() {
        let mut control = gated_governor();
        control.hw.fail_gate = true;
        let worker = start(&mut control, ACTIVE);
        poll_windows(&mut control, &worker, 8);
        assert_eq!(control.read(), Ok(IDLE));
        assert!(!control.hw.gated);
        assert!(control.gate_unavailable);
        assert_eq!(control.hw.gate_calls, 1);
        poll_windows(&mut control, &worker, 3);
        assert_eq!(control.hw.gate_calls, 1);
        control.poll(&worker).unwrap();
    }

    #[test]
    fn explicit_power_request_resumes_a_gated_npu_before_transition() {
        let mut control = gated_governor();
        let worker = start(&mut control, ACTIVE);
        poll_windows(&mut control, &worker, 8);
        assert!(control.hw.gated);
        assert_eq!(
            control.request(IDLE.hz, |_| panic!("the existing worker must be reused")),
            Ok(IDLE.hz)
        );
        assert!(!control.hw.gated);
        assert_eq!(control.hw.resume_calls, 1);
        assert_eq!(control.read(), Ok(IDLE));
        poll_windows(&mut control, &worker, 5);
        assert!(control.hw.gated);
        assert_eq!(control.hw.gate_calls, 2);
    }

    #[test]
    fn review_bad_resume_readback_must_block_the_next_submit() {
        let mut control = gated_governor();
        let worker = start(&mut control, ACTIVE);
        poll_windows(&mut control, &worker, 5);
        assert!(control.hw.gated);
        let (first, needs_wake) = control.meter.reserve_wake().unwrap();
        assert!(needs_wake);
        control.hw.at = Point {
            hz: ACTIVE.hz,
            uv: IDLE.uv,
        };
        assert_eq!(control.resume_idle_power(), Err(Error::InvalidData));
        drop(first);
        let (_retry, needs_wake) = control.meter.reserve_wake().unwrap();
        assert!(needs_wake, "failed validation must keep the domain gated");
        let epoch = control.meter.admission_epoch().unwrap();
        assert!(
            control.meter.begin(1, epoch).is_err(),
            "submit admitted at {:?} after failed validation",
            control.hw.at
        );
        assert_eq!(control.resume_idle_power(), Err(Error::InvalidData));
        assert!(matches!(
            control.meter.begin(1, epoch),
            Err(Error::PowerSuspended)
        ));
        drop(_retry);
        control.hw.at = IDLE;
        let (_retry, needs_wake) = control.meter.reserve_wake().unwrap();
        assert!(needs_wake);
        control.resume_idle_power().unwrap();
        assert!(control.meter.begin(1, epoch).is_ok());
    }

    #[test]
    fn review_gate_rollback_failure_quarantines_runtime_and_telemetry() {
        let mut control = gated_governor();
        control.hw.quarantine_gate = true;
        let (mut runtime, _pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        std::sync::Arc::get_mut(&mut runtime)
            .expect("fresh mock runtime has one owner")
            .meter = Some(Arc::clone(&control.meter));
        assert!(!runtime.telemetry_snapshot().quarantined);

        let worker = start(&mut control, ACTIVE);
        poll_windows(&mut control, &worker, 5);
        assert_eq!(control.read(), Ok(IDLE));
        assert!(control.meter.is_quarantined());

        assert_eq!(runtime.ensure_operational(), Err(Error::Quarantined));
        assert!(runtime.telemetry_snapshot().quarantined);
        assert!(matches!(
            runtime.acquire_cores(1, true, 0, clock, &mut || {}),
            Err(Error::Quarantined)
        ));
        assert_eq!(control.poll(&worker), Err(Error::NotFound));
    }

    #[test]
    fn gated_opp_read_reports_the_confirmed_point_without_touching_hardware() {
        let mut control = gated_governor();
        let worker = start(&mut control, ACTIVE);
        poll_windows(&mut control, &worker, 5);
        assert!(control.hw.gated);
        assert_eq!(control.point, IDLE);

        // A hardware read while gated would either fail or stall on the
        // cleared clock gates. Reading the confirmed cache must not do so.
        control.hw.at = ACTIVE;
        assert_eq!(control.read(), Ok(IDLE));
        assert!(control.hw.gated);
        assert_eq!(control.hw.resume_calls, 0);
        assert_eq!(control.hw.gate_calls, 1);
    }
}
