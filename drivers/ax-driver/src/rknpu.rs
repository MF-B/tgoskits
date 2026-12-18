use alloc::{boxed::Box, collections::VecDeque, format, sync::Arc, vec::Vec};
use core::{
    any::Any,
    cell::UnsafeCell,
    hint::spin_loop,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
};

use ax_sync::RawSpinLock;
use log::{info, warn};
use rdrive::{
    DriverGeneric,
    probe::{
        OnProbeError,
        fdt::{FdtInfo, ResetLine, ResourcePrepareConfig},
    },
    register::ProbeFdt,
};
pub use rockchip_npu::{
    GemBufferInfo, GemCachePolicy, GemOwner, RKNPU_CORE_AUTO_MASK, RKNPU_CORE0_MASK,
    RKNPU_CORE1_MASK, RKNPU_CORE2_MASK, RKNPU_JOB_NONBLOCK, RKNPU_MAX_CORES, RknpuAction,
    RknpuTask,
    ioctrl::{RknpuMemCreate, RknpuMemDestroy, RknpuMemMap, RknpuMemSync, RknpuSubmit},
};
use rockchip_npu::{
    GemPool, Rknpu, RknpuConfig, RknpuData, RknpuError, RknpuType, core_mask_for_index,
    ioctrl::submit_with_gate, normalize_core_mask_with_busy, registers::RknpuCore, run_action,
    supported_core_count,
};

use crate::mmio::iomap;

#[cfg(any(target_arch = "aarch64", test))]
mod power;
#[cfg(target_arch = "aarch64")]
pub use power::GovernorWorker;
#[cfg(target_arch = "aarch64")]
mod rock4d;

const NPU_CLOCK_NAME: &str = "clk_npu";
// Highest RK3588 NPU OPP that needs no more than the firmware-provided 750 mV.
const RK3588_NPU_FIXED_RATE_HZ: u64 = 800_000_000;
const NPU_SUPPLY: &str = "rknpu-supply";
const RK3588_NPU_MEM_SUPPLY: &str = "mem-supply";

const DEVICE_OPERATIONAL: u8 = 0;
const DEVICE_QUARANTINED: u8 = 1;

const SHORT_SPIN_ITERS: u64 = 64;
const SHORT_SPIN_WINDOW_NS: u64 = 50_000;
const NANOS_PER_MILLISECOND: u64 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("Rockchip NPU is unavailable or the requested object was not found")]
    NotFound,
    #[error("Rockchip NPU is busy")]
    Busy,
    #[error("Rockchip NPU request timed out")]
    TimedOut,
    #[error("Rockchip NPU execution could not be stopped safely; the device is quarantined")]
    Quarantined,
    #[error("Rockchip NPU request contains invalid data")]
    InvalidData,
    #[error("Rockchip NPU allocation or quota exhausted")]
    NoMemory,
    #[error("Rockchip NPU user task submission is not supported by this DMA setup")]
    NotSupported,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TelemetrySnapshot {
    pub submit_total: u64,
    pub busy_rejects: u64,
    pub wait_contentions: u64,
    pub timeout_recoveries: u64,
    pub shared_reset_skips: u64,
    pub per_core_jobs: [u64; RKNPU_MAX_CORES],
    pub per_core_busy_ns: [u64; RKNPU_MAX_CORES],
    pub max_concurrent_cores: u32,
}

struct TelemetryCounters {
    submit_total: AtomicU64,
    busy_rejects: AtomicU64,
    wait_contentions: AtomicU64,
    timeout_recoveries: AtomicU64,
    shared_reset_skips: AtomicU64,
    per_core_jobs: [AtomicU64; RKNPU_MAX_CORES],
    per_core_busy_ns: [AtomicU64; RKNPU_MAX_CORES],
    max_concurrent_cores: AtomicU32,
}

impl TelemetryCounters {
    const fn new() -> Self {
        Self {
            submit_total: AtomicU64::new(0),
            busy_rejects: AtomicU64::new(0),
            wait_contentions: AtomicU64::new(0),
            timeout_recoveries: AtomicU64::new(0),
            shared_reset_skips: AtomicU64::new(0),
            per_core_jobs: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
            per_core_busy_ns: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
            max_concurrent_cores: AtomicU32::new(0),
        }
    }

    fn record_acquire(&self, acquired_mask: u32, total_busy_mask: u32) {
        self.submit_total.fetch_add(1, Ordering::Relaxed);
        for (core_idx, counter) in self.per_core_jobs.iter().enumerate() {
            if acquired_mask & core_mask_for_index(core_idx) != 0 {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        }
        let concurrent = total_busy_mask.count_ones();
        self.max_concurrent_cores
            .fetch_max(concurrent, Ordering::Relaxed);
    }

    fn record_release(&self, acquired_mask: u32, elapsed_ns: u64) {
        for (core_idx, counter) in self.per_core_busy_ns.iter().enumerate() {
            if acquired_mask & core_mask_for_index(core_idx) != 0 {
                counter.fetch_add(elapsed_ns, Ordering::Relaxed);
            }
        }
    }

    fn snapshot(&self) -> TelemetrySnapshot {
        TelemetrySnapshot {
            submit_total: self.submit_total.load(Ordering::Relaxed),
            busy_rejects: self.busy_rejects.load(Ordering::Relaxed),
            wait_contentions: self.wait_contentions.load(Ordering::Relaxed),
            timeout_recoveries: self.timeout_recoveries.load(Ordering::Relaxed),
            shared_reset_skips: self.shared_reset_skips.load(Ordering::Relaxed),
            per_core_jobs: [
                self.per_core_jobs[0].load(Ordering::Relaxed),
                self.per_core_jobs[1].load(Ordering::Relaxed),
                self.per_core_jobs[2].load(Ordering::Relaxed),
            ],
            per_core_busy_ns: [
                self.per_core_busy_ns[0].load(Ordering::Relaxed),
                self.per_core_busy_ns[1].load(Ordering::Relaxed),
                self.per_core_busy_ns[2].load(Ordering::Relaxed),
            ],
            max_concurrent_cores: self.max_concurrent_cores.load(Ordering::Relaxed),
        }
    }
}

crate::model_register!(
    name: "Rockchip NPU",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[
        ProbeKind::Fdt {
            compatibles: &["rockchip,rk3576-rknpu", "rockchip,rk3588-rknpu"],
            on_probe: probe
        }
    ],
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceState {
    Operational,
    Quarantined,
}

impl DeviceState {
    fn ensure_operational(self) -> Result<(), Error> {
        if matches!(self, Self::Quarantined) {
            Err(Error::Quarantined)
        } else {
            Ok(())
        }
    }
}

trait ResetControl: Send + Sync {
    fn name(&self) -> Option<&str>;
    fn raw_id(&self) -> u64;
    fn reset(&self) -> Result<(), Error>;
}

impl ResetControl for ResetLine {
    fn name(&self) -> Option<&str> {
        ResetLine::name(self)
    }

    fn raw_id(&self) -> u64 {
        ResetLine::id(self).raw()
    }

    fn reset(&self) -> Result<(), Error> {
        ResetLine::reset(self).map_err(|err| {
            log::error!(
                "RKNPU reset {:?} ({:#x}) failed after timeout: {err}",
                ResetLine::name(self),
                ResetLine::id(self).raw()
            );
            Error::Quarantined
        })
    }
}

// ROCK 4D CRU reset IDs from the RK3576 NPU node. Do not infer reset
// ownership from a suffix or accept an unrecognized line as a shared reset.
const RK3576_RESETS: [(&str, u64); 4] = [
    ("srst_a0", 0x1c9),
    ("srst_a1", 0x1d0),
    ("srst_a_cbuf", 0x200),
    ("srst_h_cbuf", 0x20c),
];

struct CoreSlot {
    core: UnsafeCell<RknpuCore>,
    in_use: AtomicBool,
}

// SAFETY: mutable access to `core` is strictly gated by `CoreSchedulerState::busy_mask`
// and verified by `in_use` compare_exchange before creating any `&mut RknpuCore`.
unsafe impl Send for CoreSlot {}
unsafe impl Sync for CoreSlot {}

#[derive(Debug, Clone, Copy)]
struct WaiterEntry {
    id: u64,
    requested_mask: u32,
}

struct CoreSchedulerState {
    busy_mask: u32,
    auto_core_cursor: usize,
    next_waiter_id: u64,
    waiters: VecDeque<WaiterEntry>,
}

impl CoreSchedulerState {
    const fn new() -> Self {
        Self {
            busy_mask: 0,
            auto_core_cursor: 0,
            next_waiter_id: 1,
            waiters: VecDeque::new(),
        }
    }
}

/// Admission metrics for one synchronous submit, including queued timeouts.
#[derive(Default, Debug)]
pub struct Admission {
    pub queued: bool,
    pub wait_ns: u64,
    pub queue_timeout: bool,
    pub fault: bool,
}

struct RknpuRuntime {
    #[cfg(target_arch = "aarch64")]
    meter: Option<Arc<power::Meter>>,
    name: &'static str,
    rknpu_type: RknpuType,
    hw_version: u32,
    data: RknpuData,
    user_submit_supported: bool,
    iommu_enabled: bool,
    supported_mask: u32,
    state: AtomicU8,
    gem: RawSpinLock<GemPool>,
    scheduler: RawSpinLock<CoreSchedulerState>,
    core_slots: Vec<CoreSlot>,
    resets: Vec<Box<dyn ResetControl>>,
    telemetry: TelemetryCounters,
}

struct RknpuDevice {
    runtime: Arc<RknpuRuntime>,
}

impl DriverGeneric for RknpuDevice {
    fn name(&self) -> &str {
        self.runtime.name
    }
}

struct WaiterGuard<'a> {
    scheduler: &'a RawSpinLock<CoreSchedulerState>,
    waiter_id: u64,
    armed: bool,
}

impl<'a> WaiterGuard<'a> {
    fn new(scheduler: &'a RawSpinLock<CoreSchedulerState>, waiter_id: u64) -> Self {
        Self {
            scheduler,
            waiter_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut sched = self.scheduler.lock();
        if let Some(pos) = sched.waiters.iter().position(|w| w.id == self.waiter_id) {
            sched.waiters.remove(pos);
        }
    }
}

struct CoreLease<'a> {
    runtime: &'a RknpuRuntime,
    acquired_mask: u32,
    acquired_at_ns: u64,
    clock: fn() -> u64,
}

impl<'a> CoreLease<'a> {
    fn cores_mut(&mut self) -> Vec<(usize, &mut RknpuCore)> {
        let mut refs = Vec::new();
        for (core_idx, slot) in self.runtime.core_slots.iter().enumerate() {
            if self.acquired_mask & core_mask_for_index(core_idx) != 0 {
                // SAFETY: `CoreLease` holds exclusive ownership of every `core_idx` bit
                // in `acquired_mask`, enforced by `scheduler.busy_mask` and `slot.in_use`.
                let core = unsafe { &mut *slot.core.get() };
                refs.push((core_idx, core));
            }
        }
        refs
    }
}

impl Drop for CoreLease<'_> {
    fn drop(&mut self) {
        for (core_idx, slot) in self.runtime.core_slots.iter().enumerate() {
            if self.acquired_mask & core_mask_for_index(core_idx) != 0 {
                slot.in_use.store(false, Ordering::Release);
            }
        }
        {
            let mut sched = self.runtime.scheduler.lock();
            sched.busy_mask &= !self.acquired_mask;
        }
        let elapsed_ns = (self.clock)().saturating_sub(self.acquired_at_ns);
        self.runtime
            .telemetry
            .record_release(self.acquired_mask, elapsed_ns);
    }
}

impl RknpuRuntime {
    fn from_rknpu(npu: Rknpu, resets: Vec<Box<dyn ResetControl>>) -> Result<Self, Error> {
        let hw_version = npu.get_hw_version();
        let user_submit_supported = npu.user_submit_supported();
        let parts = npu.into_parts();
        let core_count = parts.cores.len();
        let required_cores = supported_core_count(parts.data.core_mask);
        if core_count < required_cores {
            return Err(Error::InvalidData);
        }

        let core_slots = parts
            .cores
            .into_iter()
            .map(|core| CoreSlot {
                core: UnsafeCell::new(core),
                in_use: AtomicBool::new(false),
            })
            .collect();

        Ok(Self {
            name: "rockchip-npu",
            rknpu_type: parts.config.rknpu_type,
            hw_version,
            supported_mask: parts.data.core_mask,
            data: parts.data,
            user_submit_supported,
            iommu_enabled: parts.iommu_enabled,
            state: AtomicU8::new(DEVICE_OPERATIONAL),
            gem: RawSpinLock::new(parts.gem),
            scheduler: RawSpinLock::new(CoreSchedulerState::new()),
            core_slots,
            resets,
            #[cfg(target_arch = "aarch64")]
            meter: None,
            telemetry: TelemetryCounters::new(),
        })
    }

    fn device_state(&self) -> DeviceState {
        if self.state.load(Ordering::Acquire) == DEVICE_QUARANTINED {
            DeviceState::Quarantined
        } else {
            DeviceState::Operational
        }
    }

    fn ensure_operational(&self) -> Result<(), Error> {
        self.device_state().ensure_operational()
    }

    fn quarantine(&self) {
        self.state.store(DEVICE_QUARANTINED, Ordering::Release);
        #[cfg(target_arch = "aarch64")]
        if let Some(meter) = &self.meter {
            meter.quarantine();
        }
    }

    fn normalize_requested_mask(&self, requested_mask: u32) -> Result<u32, Error> {
        if requested_mask == RKNPU_CORE_AUTO_MASK {
            return Ok(RKNPU_CORE_AUTO_MASK);
        }
        let mut dummy_cursor = 0;
        normalize_core_mask_with_busy(self.supported_mask, requested_mask, 0, &mut dummy_cursor)
            .map_err(|_| Error::InvalidData)
    }

    fn try_claim_locked(
        &self,
        sched: &mut CoreSchedulerState,
        normalized_req: u32,
        my_waiter_id: Option<u64>,
    ) -> Option<u32> {
        let mut ahead_fixed_mask = 0u32;
        let mut ahead_auto_count = 0usize;
        for waiter in &sched.waiters {
            if Some(waiter.id) == my_waiter_id {
                break;
            }
            if waiter.requested_mask == RKNPU_CORE_AUTO_MASK {
                ahead_auto_count += 1;
            } else {
                ahead_fixed_mask |= waiter.requested_mask;
            }
        }

        let free_mask = self.supported_mask & !sched.busy_mask;
        if normalized_req == RKNPU_CORE_AUTO_MASK {
            let avail = free_mask & !ahead_fixed_mask;
            if avail == 0 || (avail.count_ones() as usize) <= ahead_auto_count {
                return None;
            }
            let mut chosen = None;
            let mut supported_indices = [0usize; RKNPU_MAX_CORES];
            let mut count = 0usize;
            for core_idx in 0..RKNPU_MAX_CORES {
                let mask = core_mask_for_index(core_idx);
                if self.supported_mask & mask != 0 {
                    supported_indices[count] = core_idx;
                    count += 1;
                }
            }
            if count == 0 {
                return None;
            }
            let base_pos = sched.auto_core_cursor % count;
            for offset in 0..count {
                let pos = (base_pos + offset) % count;
                let mask = core_mask_for_index(supported_indices[pos]);
                if avail & mask != 0 {
                    sched.auto_core_cursor = (pos + 1) % count;
                    chosen = Some(mask);
                    break;
                }
            }
            let chosen_mask = chosen?;
            sched.busy_mask |= chosen_mask;
            return Some(chosen_mask);
        }

        if (sched.busy_mask & normalized_req) != 0 {
            return None;
        }
        if (ahead_fixed_mask & normalized_req) != 0 {
            return None;
        }
        if ahead_auto_count > 0
            && (free_mask & !normalized_req).count_ones() < ahead_auto_count as u32
        {
            return None;
        }
        sched.busy_mask |= normalized_req;
        Some(normalized_req)
    }

    fn build_lease<'a>(
        &'a self,
        acquired_mask: u32,
        total_busy_mask: u32,
        clock: fn() -> u64,
    ) -> CoreLease<'a> {
        for (core_idx, slot) in self.core_slots.iter().enumerate() {
            if acquired_mask & core_mask_for_index(core_idx) != 0 {
                let claimed = slot
                    .in_use
                    .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok();
                assert!(claimed, "RKNPU core {} double-claimed", core_idx);
            }
        }
        self.telemetry
            .record_acquire(acquired_mask, total_busy_mask);
        CoreLease {
            runtime: self,
            acquired_mask,
            acquired_at_ns: clock(),
            clock,
        }
    }

    #[cfg(test)]
    fn acquire_cores(
        &self,
        mask: u32,
        nonblock: bool,
        timeout: u32,
        clock: fn() -> u64,
        on_yield: &mut impl FnMut(),
    ) -> Result<CoreLease<'_>, Error> {
        self.acquire_measured(
            mask,
            nonblock,
            timeout,
            clock,
            on_yield,
            &mut Admission::default(),
        )
    }

    fn acquire_measured<'a>(
        &'a self,
        requested_mask: u32,
        nonblock: bool,
        timeout_ms: u32,
        clock: fn() -> u64,
        on_yield: &mut impl FnMut(),
        metrics: &mut Admission,
    ) -> Result<CoreLease<'a>, Error> {
        self.ensure_operational()?;
        let normalized_req = self.normalize_requested_mask(requested_mask)?;

        let waiter_id = {
            let mut sched = self.scheduler.lock();
            self.ensure_operational()?;
            if let Some(acquired) = self.try_claim_locked(&mut sched, normalized_req, None) {
                let busy_after = sched.busy_mask;
                drop(sched);
                return Ok(self.build_lease(acquired, busy_after, clock));
            }
            if nonblock {
                self.telemetry.busy_rejects.fetch_add(1, Ordering::Relaxed);
                return Err(Error::Busy);
            }
            self.telemetry
                .wait_contentions
                .fetch_add(1, Ordering::Relaxed);
            let id = sched.next_waiter_id;
            sched.next_waiter_id = sched.next_waiter_id.wrapping_add(1).max(1);
            sched.waiters.push_back(WaiterEntry {
                id,
                requested_mask: normalized_req,
            });
            id
        };

        metrics.queued = true;
        let mut guard = WaiterGuard::new(&self.scheduler, waiter_id);
        let wait_start_ns = clock();
        let deadline_ns = wait_start_ns
            .saturating_add(u64::from(timeout_ms).saturating_mul(NANOS_PER_MILLISECOND));
        let mut spin_iters: u64 = 0;

        loop {
            let now_ns = {
                let mut sched = self.scheduler.lock();
                let now = clock();
                metrics.wait_ns = now.saturating_sub(wait_start_ns);
                self.ensure_operational()?;
                if now >= deadline_ns {
                    metrics.queue_timeout = true;
                    return Err(Error::TimedOut);
                }
                if let Some(acquired) =
                    self.try_claim_locked(&mut sched, normalized_req, Some(waiter_id))
                {
                    if let Some(pos) = sched.waiters.iter().position(|w| w.id == waiter_id) {
                        sched.waiters.remove(pos);
                    }
                    let busy_after = sched.busy_mask;
                    guard.disarm();
                    drop(sched);
                    return Ok(self.build_lease(acquired, busy_after, clock));
                }
                now
            };
            spin_iters = spin_iters.saturating_add(1);
            if spin_iters <= SHORT_SPIN_ITERS
                && now_ns.saturating_sub(wait_start_ns) < SHORT_SPIN_WINDOW_NS
            {
                spin_loop();
            } else {
                on_yield();
            }
        }
    }

    fn start_guard(&self) -> Result<ax_sync::RawSpinLockGuard<'_, CoreSchedulerState>, RknpuError> {
        let guard = self.scheduler.lock();
        self.ensure_operational()
            .map_err(|_| RknpuError::DeviceNotReady)?;
        Ok(guard)
    }

    // Fence under the same lock that grants cores and protects MMIO launch.
    // Quarantine is terminal for this runtime, including after successful
    // reset writes: CRU acknowledgements cannot prove that DMA has stopped.
    fn recover_fault(&self, lease: &CoreLease<'_>) -> Result<(), Error> {
        {
            let sched = self.scheduler.lock();
            self.ensure_operational()?;
            self.quarantine();
            if sched.busy_mask != lease.acquired_mask {
                self.telemetry
                    .shared_reset_skips
                    .fetch_add(1, Ordering::Relaxed);
                return Err(Error::Quarantined);
            }
        }

        // Best-effort containment only. Validate the complete set before
        // pulsing any line, and never reset a peer or an unknown topology.
        if self.rknpu_type == RknpuType::Rk3576 && self.resets.len() == RK3576_RESETS.len() {
            let ordered = RK3576_RESETS.map(|(name, id)| {
                self.resets
                    .iter()
                    .find(|line| line.name() == Some(name) && line.raw_id() == id)
            });
            // Four distinct required pairs in four slots also excludes duplicates.
            if ordered.iter().all(Option::is_some) {
                for line in ordered.into_iter().flatten() {
                    if line.reset().is_err() {
                        warn!(
                            "RKNPU reset {:?} ({:#x}) failed",
                            line.name(),
                            line.raw_id()
                        );
                        break;
                    }
                }
            }
        }
        Err(Error::Quarantined)
    }

    fn destroy_gem(&self, handle: u32) -> Result<(), Error> {
        let mut gem = self.gem.lock();
        cleanup_gem_if_safe(self.device_state(), || gem.destroy(handle))
    }

    fn submit_with_clock(
        &self,
        args: &mut RknpuSubmit,
        tasks: &mut [RknpuTask],
        require_user_submit: bool,
        clock: fn() -> u64,
        on_yield: &mut impl FnMut(),
    ) -> Result<(), Error> {
        self.submit_measured(
            args,
            tasks,
            require_user_submit,
            clock,
            on_yield,
            &mut Admission::default(),
        )
    }

    fn submit_measured(
        &self,
        args: &mut RknpuSubmit,
        tasks: &mut [RknpuTask],
        require_user_submit: bool,
        clock: fn() -> u64,
        on_yield: &mut impl FnMut(),
        metrics: &mut Admission,
    ) -> Result<(), Error> {
        self.ensure_operational()?;
        if require_user_submit && !self.user_submit_supported {
            return Err(Error::NotSupported);
        }

        let nonblock = (args.flags & RKNPU_JOB_NONBLOCK) != 0;
        let mut lease = self.acquire_measured(
            args.core_mask,
            nonblock,
            args.timeout,
            clock,
            on_yield,
            metrics,
        )?;
        let acquired_mask = lease.acquired_mask;
        // Charge the actual assignment after admission, not queue wait or
        // the user's AUTO mask. This guard drops before the core lease.
        #[cfg(target_arch = "aarch64")]
        let _execution = self
            .meter
            .as_ref()
            .map(|meter| meter.begin(acquired_mask))
            .transpose()?;
        let mut core_refs = lease.cores_mut();
        let mut clock_fn = clock;
        let mut wait_hook = |iters: u64| {
            if iters <= SHORT_SPIN_ITERS {
                spin_loop();
            } else {
                on_yield();
            }
        };

        match submit_with_gate(
            &self.data,
            acquired_mask,
            &mut core_refs,
            args,
            tasks,
            &mut clock_fn,
            (&mut wait_hook, || self.start_guard()),
        ) {
            Ok(()) => Ok(()),
            Err(RknpuError::DeviceNotReady) => Err(Error::Quarantined),
            Err(RknpuError::InvalidParameter) => Err(Error::InvalidData),
            Err(err) => {
                metrics.fault = true;
                drop(core_refs);
                if err == RknpuError::Timeout {
                    self.telemetry
                        .timeout_recoveries
                        .fetch_add(1, Ordering::Relaxed);
                }
                warn!("RKNPU submit fault {err:?}, leased mask={acquired_mask:#x}");
                self.recover_fault(&lease)
            }
        }
    }
}

fn cleanup_gem_if_safe<T>(state: DeviceState, cleanup: impl FnOnce() -> T) -> Result<T, Error> {
    state.ensure_operational()?;
    Ok(cleanup())
}

fn detect_rknpu_type(info: &FdtInfo<'_>) -> Result<RknpuType, OnProbeError> {
    info.node
        .as_node()
        .compatibles()
        .find_map(|compatible| match compatible {
            "rockchip,rk3576-rknpu" => Some(RknpuType::Rk3576),
            "rockchip,rk3588-rknpu" => Some(RknpuType::Rk3588),
            _ => None,
        })
        .ok_or_else(|| {
            OnProbeError::other(format!(
                "[{}] has no supported Rockchip NPU compatible",
                info.node.name()
            ))
        })
}

fn probe(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, plat_dev) = probe.into_parts();
    let rknpu_type = detect_rknpu_type(&info)?;
    #[cfg(target_arch = "aarch64")]
    let mut power = None;
    let resets = match rknpu_type {
        RknpuType::Rk3576 => prepare_rk3576(
            &info,
            #[cfg(target_arch = "aarch64")]
            &mut power,
        )?,
        RknpuType::Rk3588 => {
            prepare_resources(&info)?;
            configure_fixed_clock(&info)?;
            info.reset_lines()?
        }
    };
    if resets.is_empty() {
        return Err(OnProbeError::other("RKNPU node has no reset line"));
    }
    let regs = info.node.regs();

    let config = RknpuConfig { rknpu_type };
    let expected_cores = supported_core_count(RknpuData::new(rknpu_type).core_mask);

    let mut base_regs = Vec::new();
    let page_size = 0x1000;
    for reg in &regs {
        let start_raw = reg.address as usize;
        let end = start_raw + reg.size.unwrap_or(0x1000) as usize;

        let start = start_raw & !(page_size - 1);
        let offset = start_raw - start;
        let end = (end + page_size - 1) & !(page_size - 1);
        let size = end - start;

        base_regs.push(unsafe { iomap(start, size)?.add(offset) });
    }
    if base_regs.len() < expected_cores {
        return Err(OnProbeError::other(format!(
            "RKNPU ({rknpu_type:?}) expects {expected_cores} MMIO windows, got {}",
            base_regs.len()
        )));
    }

    let dma = axklib::dma::device(dma_api::DmaDeviceInfo::new(
        dma_api::DmaDomainId::Direct,
        crate::binding_resolver::dma_coherency_from_fdt(&info),
        dma_api::DmaConstraints::new(u32::MAX as u64),
    ));
    let reset_controls: Vec<Box<dyn ResetControl>> = resets
        .into_iter()
        .map(|line| Box::new(line) as Box<dyn ResetControl>)
        .collect();

    let mut core = Rknpu::new(&base_regs, config, dma).map_err(|error| {
        OnProbeError::other(format!("failed to initialize {rknpu_type:?} NPU: {error}"))
    })?;
    core.restore_register_state();
    if rknpu_type == RknpuType::Rk3576 {
        let version = core.get_hw_version();
        if version == 0 || version == u32::MAX {
            return Err(OnProbeError::other(format!(
                "unexpected RK3576 NPU version {version:#x}"
            )));
        }
        info!("RK3576 NPU hardware version {version:#x}");
    }
    let runtime = RknpuRuntime::from_rknpu(core, reset_controls).map_err(|error| {
        OnProbeError::other(format!(
            "failed to build {rknpu_type:?} NPU runtime: {error}"
        ))
    })?;
    #[cfg(target_arch = "aarch64")]
    let runtime = {
        let mut runtime = runtime;
        if let Some(control) = power {
            runtime.meter = Some(Arc::clone(&control.meter));
            plat_dev.register(control);
        }
        runtime
    };
    plat_dev.register(RknpuDevice {
        runtime: Arc::new(runtime),
    });
    info!("NPU ({rknpu_type:?}, {expected_cores} cores) registered successfully");
    Ok(())
}

fn prepare_rk3576(
    info: &FdtInfo<'_>,
    #[cfg(target_arch = "aarch64")] power: &mut Option<rock4d::Power>,
) -> Result<Vec<ResetLine>, OnProbeError> {
    // The firmware supplies the boot-on rail. Apply the DT's DSU clock and
    // enable the bus clocks before releasing the power domains and resets.
    info.prepare_resources(
        ResourcePrepareConfig::default()
            .with_assigned_clocks()
            .with_supply(NPU_SUPPLY)
            .without_clock_enable()
            .without_reset_deassert(),
    )?;
    let clocks = info.clock_lines()?;
    for clock in &clocks {
        clock.enable()?;
    }
    let clock = clocks
        .iter()
        .find(|clock| clock.name() == Some(NPU_CLOCK_NAME))
        .ok_or_else(|| OnProbeError::other("RK3576 NPU firmware clock missing"))?;
    let rate = clock.rate()?;
    if rate == 0 {
        return Err(OnProbeError::other("RK3576 NPU clock rate unavailable"));
    }
    for domain in info.power_domain_lines()? {
        domain.power_on()?;
    }
    let resets = info.reset_lines()?;
    for reset in &resets {
        reset.deassert()?;
    }
    info!("RK3576 NPU startup clock: {rate} Hz ({NPU_CLOCK_NAME})");
    #[cfg(target_arch = "aarch64")]
    {
        *power = rock4d::configure_fixed_rate(info.node, clock, rate)?;
    }
    Ok(resets)
}

/// Powers the NPU on before the first register access.
///
/// The OrangePi-5-Plus node declares three NPU power domains, eight clocks, six CRU
/// resets and two regulators in the DT.
fn prepare_resources(info: &FdtInfo<'_>) -> Result<(), OnProbeError> {
    info.prepare_resources(
        ResourcePrepareConfig::default()
            .with_assigned_clocks()
            .with_power_domains()
            .with_optional_clock_providers()
            .with_supply(NPU_SUPPLY)
            .with_supply(RK3588_NPU_MEM_SUPPLY),
    )?;
    Ok(())
}

fn configure_fixed_clock(info: &FdtInfo<'_>) -> Result<(), OnProbeError> {
    // The firmware-owned SCMI clock cannot be retuned without its driver, so keep the
    // rate the firmware set before handoff instead of failing the whole probe.
    let Some(clock) = info.find_optional_clock_line_by_name(NPU_CLOCK_NAME)? else {
        warn!(
            "RK3588 NPU {NPU_CLOCK_NAME} has no rdrive clock provider; keeping the rate \
             configured before handoff"
        );
        return Ok(());
    };
    clock.set_rate(RK3588_NPU_FIXED_RATE_HZ)?;
    let actual_rate = clock.rate()?;
    if actual_rate != RK3588_NPU_FIXED_RATE_HZ {
        return Err(OnProbeError::other(format!(
            "RK3588 NPU clock rate mismatch: requested {} Hz, got {actual_rate} Hz",
            RK3588_NPU_FIXED_RATE_HZ
        )));
    }
    info!("RK3588 NPU fixed clock rate: {actual_rate} Hz");
    Ok(())
}

fn get_runtime() -> Result<Arc<RknpuRuntime>, Error> {
    let dev = rdrive::get_one::<RknpuDevice>().ok_or(Error::NotFound)?;
    let guard = dev.lock().map_err(|_| Error::NotFound)?;
    Ok(guard.runtime.clone())
}

pub fn is_available() -> bool {
    rdrive::get_one::<RknpuDevice>().is_some()
}

pub fn telemetry_snapshot() -> Option<TelemetrySnapshot> {
    get_runtime()
        .ok()
        .map(|runtime| runtime.telemetry.snapshot())
}

pub fn obj_addr_and_size(handle: u32) -> Result<(usize, usize), Error> {
    with_gem(|gem| gem.get_obj_addr_and_size(handle).ok_or(Error::NotFound))
}

pub fn buffer_info(handle: u32) -> Result<GemBufferInfo, Error> {
    with_gem(|gem| gem.get_buffer_info(handle).ok_or(Error::NotFound))
}

/// A lifetime retainer for the buffer backing `handle`. Holding the returned
/// `Arc` keeps the backing allocation alive independent of the GEM pool, so a
/// mapping can outlive a `MemDestroy` without dangling.
pub fn buffer_retainer(handle: u32) -> Result<Arc<dyn Any + Send + Sync>, Error> {
    with_gem(|gem| gem.buffer_retainer(handle).ok_or(Error::NotFound))
}

pub fn submit(args: &mut RknpuSubmit, tasks: &mut [RknpuTask]) -> Result<(), Error> {
    let runtime = get_runtime()?;
    runtime.submit_with_clock(
        args,
        tasks,
        true,
        axklib::time::monotonic_nanos,
        &mut || spin_loop(),
    )
}

/// Submit a task snapshot for a producer authorized to issue raw DMA commands.
///
/// # Safety
/// The caller must check raw-I/O authority for the current submitting process
/// and keep its command/data buffers pinned until this synchronous operation
/// returns. The producer is trusted to access physical memory on Direct DMA.
pub unsafe fn submit_rawio(args: &mut RknpuSubmit, tasks: &mut [RknpuTask]) -> Result<(), Error> {
    // SAFETY: caller upholds raw-I/O contract documented above.
    unsafe { submit_rawio_with_yield(args, tasks, &mut || spin_loop()) }
}

/// Submit a task snapshot for raw DMA execution, invoking `on_yield` while waiting
/// on a busy core or long-running hardware completion.
///
/// # Safety
/// Same safety contract as [`submit_rawio`].
pub unsafe fn submit_rawio_with_yield(
    args: &mut RknpuSubmit,
    tasks: &mut [RknpuTask],
    on_yield: &mut impl FnMut(),
) -> Result<(), Error> {
    let runtime = get_runtime()?;
    runtime.submit_with_clock(args, tasks, false, axklib::time::monotonic_nanos, on_yield)
}

/// Submit with per-request admission metrics for the caller's diagnostic snapshot.
///
/// # Safety
/// Same permissions and buffer lifetime requirements as submit_rawio.
pub unsafe fn submit_rawio_measured(
    args: &mut RknpuSubmit,
    tasks: &mut [RknpuTask],
    on_yield: &mut impl FnMut(),
    metrics: &mut Admission,
) -> Result<(), Error> {
    *metrics = Admission::default();
    get_runtime()?.submit_measured(
        args,
        tasks,
        false,
        axklib::time::monotonic_nanos,
        on_yield,
        metrics,
    )
}

/// Reports whether the current RKNPU instance can safely accept user tasks.
pub fn submit_available() -> Result<bool, Error> {
    let runtime = get_runtime()?;
    runtime.ensure_operational()?;
    Ok(runtime.user_submit_supported)
}

/// Resolve the core mask using the current device state as a later submission.
pub fn normalize_core_mask(requested_mask: u32) -> Result<u32, Error> {
    submit_layout(requested_mask).map(|(core_mask, _)| core_mask)
}

/// Resolve the active cores and descriptor limit from one device lookup.
pub fn submit_layout(requested_mask: u32) -> Result<(u32, usize), Error> {
    let runtime = get_runtime()?;
    runtime.ensure_operational()?;
    let mut sched = runtime.scheduler.lock();
    let busy_mask = sched.busy_mask;
    let core_mask = normalize_core_mask_with_busy(
        runtime.supported_mask,
        requested_mask,
        busy_mask,
        &mut sched.auto_core_cursor,
    )
    .map_err(|_| Error::InvalidData)?;
    Ok((core_mask, runtime.data.max_submit_number as usize))
}

pub fn mem_create(owner: &GemOwner, args: &mut RknpuMemCreate) -> Result<(), Error> {
    with_gem(|gem| {
        gem.create(owner, args).map_err(|error| match error {
            RknpuError::OutOfMemory => Error::NoMemory,
            _ => Error::InvalidData,
        })
    })
}

/// Import an externally-owned, physically-contiguous buffer (resolved from a
/// dma-buf fd) into the GEM pool, returning a handle the rest of the NPU ABI
/// (`MemMap`/`mmap`/submit) resolves like any other. `retainer` keeps the
/// exporter's allocation alive for the handle's lifetime.
pub fn mem_import(
    dma_addr: u64,
    obj_addr: usize,
    size: usize,
    flags: u32,
    retainer: Arc<dyn Any + Send + Sync>,
) -> Result<u32, Error> {
    with_gem(|gem| Ok(gem.import(dma_addr, obj_addr, size, flags, retainer)))
}

pub fn mem_sync(args: &mut RknpuMemSync) -> Result<(), Error> {
    with_gem(|gem| gem.sync(args).map_err(|_| Error::InvalidData))
}

/// Release a GEM handle, freeing an owned allocation or dropping the retainer of
/// an imported buffer. A missing handle is a no-op. If the device is quarantined,
/// this returns [`Error::Quarantined`] and keeps the handle because the device may
/// still be accessing its backing allocation.
pub fn mem_destroy(handle: u32) -> Result<(), Error> {
    get_runtime()?.destroy_gem(handle)
}

pub fn mem_map_offset(handle: u32) -> Result<u64, Error> {
    with_gem(|gem| {
        gem.get_phys_addr_and_size(handle)
            .map(|_| (handle as u64) << 12)
            .ok_or(Error::InvalidData)
    })
}

/// Dispatch an action without bypassing paired frequency and voltage checks.
pub fn action(flags: RknpuAction) -> Result<u32, Error> {
    let runtime = get_runtime()?;
    runtime.ensure_operational()?;
    if matches!(flags, RknpuAction::SetFreq | RknpuAction::SetVolt) {
        return Err(Error::NotSupported);
    }
    #[cfg(target_arch = "aarch64")]
    if matches!(flags, RknpuAction::GetFreq | RknpuAction::GetVolt)
        && let Some(control) = rdrive::get_one::<rock4d::Power>()
    {
        let point = control.lock().map_err(|_| Error::NotFound)?.read()?;
        return Ok(if flags == RknpuAction::GetFreq {
            point.hz
        } else {
            point.uv
        });
    }
    run_action(
        runtime.hw_version,
        &runtime.data,
        runtime.iommu_enabled,
        flags,
    )
    .map_err(|_| Error::InvalidData)
}

/// Enable or reconfigure paired voltage and frequency scaling in task context.
/// The authorized caller must start an asynchronous worker that owns the token
/// until it exits. A failed spawn must not leave a runnable task.
#[cfg(target_arch = "aarch64")]
pub fn request_power(
    hz: u32,
    spawn: impl FnOnce(GovernorWorker) -> Result<(), Error>,
) -> Result<u32, Error> {
    rdrive::get_one::<rock4d::Power>()
        .ok_or(Error::NotSupported)?
        .lock()
        .map_err(|_| Error::NotFound)?
        .request(hz, spawn)
}

/// Sample in task context. Stop and drop the worker token on any error.
#[cfg(target_arch = "aarch64")]
pub fn poll_power(worker: &GovernorWorker) -> Result<(), Error> {
    rdrive::get_one::<rock4d::Power>()
        .ok_or(Error::NotFound)?
        .lock()
        .map_err(|_| Error::NotFound)?
        .poll(worker)
}

fn with_gem<F, R>(f: F) -> Result<R, Error>
where
    F: FnOnce(&mut GemPool) -> Result<R, Error>,
{
    let runtime = get_runtime()?;
    let mut gem = runtime.gem.lock();
    runtime.ensure_operational()?;
    f(&mut gem)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::{alloc::Layout, num::NonZeroUsize, ptr::NonNull};
    use std::{
        sync::{Arc as StdArc, Barrier},
        thread,
        time::{Duration, Instant},
    };

    use dma_api::{
        DeviceDma, DmaAllocHandle, DmaConstraints, DmaDeviceInfo, DmaDirection, DmaError,
        DmaMapHandle, DmaOp,
    };
    use rockchip_npu::ioctrl::RknpuSubcoreTask;

    use super::*;

    struct NoopDmaOp;

    impl DmaOp for NoopDmaOp {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: DmaConstraints,
            _layout: Layout,
        ) -> Option<DmaAllocHandle> {
            None
        }

        unsafe fn dealloc_contiguous(&self, _handle: DmaAllocHandle) {}

        unsafe fn alloc_coherent(
            &self,
            _constraints: DmaConstraints,
            _layout: Layout,
        ) -> Option<DmaAllocHandle> {
            None
        }

        unsafe fn dealloc_coherent(&self, _handle: DmaAllocHandle) -> Result<(), DmaError> {
            Ok(())
        }

        unsafe fn map_streaming(
            &self,
            _constraints: DmaConstraints,
            _addr: NonNull<u8>,
            _size: NonZeroUsize,
            _direction: DmaDirection,
        ) -> Result<DmaMapHandle, DmaError> {
            Err(DmaError::NoMemory)
        }

        unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) {}
    }

    static NOOP_DMA_OP: NoopDmaOp = NoopDmaOp;

    fn direct_dma() -> DeviceDma {
        DeviceDma::new(
            DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::Coherent,
                DmaConstraints::new(u32::MAX as u64),
            ),
            &NOOP_DMA_OP,
        )
    }

    fn test_clock_nanos() -> u64 {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let start = START.get_or_init(Instant::now);
        start.elapsed().as_nanos() as u64
    }

    #[repr(align(4096))]
    struct MockMmioPage([AtomicU32; 0x10000 / 4]);

    impl MockMmioPage {
        fn new() -> Box<Self> {
            let layout = Layout::new::<Self>();
            // SAFETY: `AtomicU32` is zero-initializable.
            let ptr = unsafe { alloc::alloc::alloc_zeroed(layout) as *mut Self };
            assert!(!ptr.is_null());
            // SAFETY: the allocation above has the exact size and alignment of Self.
            unsafe { Box::from_raw(ptr) }
        }

        fn base_ptr(&self) -> NonNull<u8> {
            NonNull::new(self.0.as_ptr() as *mut u8).unwrap()
        }

        fn set_interrupt_status(&self, val: u32) {
            // Offset 0x28 = PC_INTERRUPT_STATUS (word index 10).
            self.0[0x28 / 4].store(val, Ordering::Release);
        }

        fn interrupt_mask(&self) -> u32 {
            // Offset 0x20 = PC_INTERRUPT_MASK (word index 8).
            self.0[0x20 / 4].load(Ordering::Acquire)
        }
    }

    struct MockReset {
        name: &'static str,
        id: u64,
        calls: StdArc<AtomicU64>,
        fail: StdArc<AtomicBool>,
    }

    impl MockReset {
        fn new(
            name: &'static str,
            id: u64,
        ) -> (Box<dyn ResetControl>, StdArc<AtomicU64>, StdArc<AtomicBool>) {
            let calls = StdArc::new(AtomicU64::new(0));
            let fail = StdArc::new(AtomicBool::new(false));
            let ctrl = Box::new(Self {
                name,
                id,
                calls: calls.clone(),
                fail: fail.clone(),
            });
            (ctrl, calls, fail)
        }
    }

    impl ResetControl for MockReset {
        fn name(&self) -> Option<&str> {
            Some(self.name)
        }

        fn raw_id(&self) -> u64 {
            self.id
        }

        fn reset(&self) -> Result<(), Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                Err(Error::Quarantined)
            } else {
                Ok(())
            }
        }
    }

    fn build_mock_runtime(
        rknpu_type: RknpuType,
        resets: Vec<Box<dyn ResetControl>>,
    ) -> (StdArc<RknpuRuntime>, Vec<Box<MockMmioPage>>) {
        let core_count = match rknpu_type {
            RknpuType::Rk3576 => 2,
            RknpuType::Rk3588 => 3,
        };
        let pages: Vec<Box<MockMmioPage>> = (0..core_count).map(|_| MockMmioPage::new()).collect();
        let addrs: Vec<NonNull<u8>> = pages.iter().map(|p| p.base_ptr()).collect();
        let npu = Rknpu::new(&addrs, RknpuConfig { rknpu_type }, direct_dma())
            .expect("mock Rknpu construction should succeed");
        let runtime = StdArc::new(
            RknpuRuntime::from_rknpu(npu, resets).expect("mock RknpuRuntime should succeed"),
        );
        (runtime, pages)
    }

    fn single_core_submit(
        core_mask: u32,
        timeout_ms: u32,
        flags: u32,
    ) -> (RknpuSubmit, [RknpuTask; 1]) {
        let args = RknpuSubmit {
            flags,
            timeout: timeout_ms,
            task_number: 1,
            core_mask,
            ..RknpuSubmit::default()
        };
        let tasks = [RknpuTask {
            regcfg_amount: 4,
            regcmd_addr: 0x1000_0000,
            int_mask: 0x3,
            ..Default::default()
        }];
        (args, tasks)
    }

    fn multi_core_submit(
        core_mask: u32,
        timeout_ms: u32,
        flags: u32,
    ) -> (RknpuSubmit, [RknpuTask; 2]) {
        let mut args = RknpuSubmit {
            flags,
            timeout: timeout_ms,
            task_number: 2,
            core_mask,
            ..RknpuSubmit::default()
        };
        args.subcore_task[0] = RknpuSubcoreTask {
            task_start: 0,
            task_number: 1,
        };
        args.subcore_task[1] = RknpuSubcoreTask {
            task_start: 1,
            task_number: 1,
        };
        let tasks = [
            RknpuTask {
                regcfg_amount: 4,
                regcmd_addr: 0x1000_0000,
                int_mask: 0x3,
                ..Default::default()
            },
            RknpuTask {
                regcfg_amount: 4,
                regcmd_addr: 0x2000_0000,
                int_mask: 0x3,
                ..Default::default()
            },
        ];
        (args, tasks)
    }

    #[test]
    fn close_and_retry_cannot_reclaim_import_during_peer_fault() {
        let (rt, _pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        let owner = Arc::new(());
        let handle = rt
            .gem
            .lock()
            .import(0x8000_0000, 0x1000_0000, 4096, 0, owner.clone());
        let peer = rt
            .acquire_cores(2, true, 0, test_clock_nanos, &mut || {})
            .unwrap();
        let fault = rt
            .acquire_cores(1, true, 0, test_clock_nanos, &mut || {})
            .unwrap();
        let fenced = Barrier::new(2);
        let closed = Barrier::new(2);
        let retry = Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                fenced.wait();
                let first = rt.destroy_gem(handle);
                closed.wait();
                retry.wait();
                assert_eq!(first, Err(Error::Quarantined));
                assert_eq!(rt.destroy_gem(handle), Err(Error::Quarantined));
            });
            let result = rt.recover_fault(&fault);
            drop(fault);
            fenced.wait();
            closed.wait();
            drop(peer);
            retry.wait();
            assert_eq!(result, Err(Error::Quarantined));
        });
        assert!(rt.gem.lock().get_buffer_info(handle).is_some());
        assert!(Arc::strong_count(&owner) > 1);
        drop(rt);
        assert_eq!(Arc::strong_count(&owner), 1);
    }

    #[test]
    fn unverified_platform_never_resets_or_reopens() {
        let (line, calls, _) = MockReset::new("srst_a0", 0x1c9);
        let (rt, _pages) = build_mock_runtime(RknpuType::Rk3588, alloc::vec![line]);
        let lease = rt
            .acquire_cores(1, true, 0, test_clock_nanos, &mut || {})
            .unwrap();
        assert_eq!(rt.recover_fault(&lease), Err(Error::Quarantined));
        drop(lease);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(rt.ensure_operational(), Err(Error::Quarantined));
    }

    #[test]
    fn disjoint_cores_execute_concurrently_on_rk3576_and_rk3588() {
        for rknpu_type in [RknpuType::Rk3576, RknpuType::Rk3588] {
            let (runtime, pages) = build_mock_runtime(rknpu_type, Vec::new());
            let page0_ptr = &*pages[0] as *const MockMmioPage as usize;
            let page1_ptr = &*pages[1] as *const MockMmioPage as usize;
            let barrier = StdArc::new(Barrier::new(3));

            let rt0 = runtime.clone();
            let b0 = barrier.clone();
            let h0 = thread::spawn(move || {
                let (mut args, mut tasks) = single_core_submit(RKNPU_CORE0_MASK, 1000, 0);
                let mut notified = false;
                rt0.submit_with_clock(&mut args, &mut tasks, false, test_clock_nanos, &mut || {
                    if !notified {
                        notified = true;
                        b0.wait();
                    }
                    thread::yield_now();
                })
            });

            let rt1 = runtime.clone();
            let b1 = barrier.clone();
            let h1 = thread::spawn(move || {
                let (mut args, mut tasks) = single_core_submit(RKNPU_CORE1_MASK, 1000, 0);
                let mut notified = false;
                rt1.submit_with_clock(&mut args, &mut tasks, false, test_clock_nanos, &mut || {
                    if !notified {
                        notified = true;
                        b1.wait();
                    }
                    thread::yield_now();
                })
            });

            // Both threads reach their polling loop simultaneously before either completes.
            barrier.wait();
            unsafe {
                (&*(page0_ptr as *const MockMmioPage)).set_interrupt_status(0x3);
                (&*(page1_ptr as *const MockMmioPage)).set_interrupt_status(0x3);
            }

            assert_eq!(h0.join().unwrap(), Ok(()));
            assert_eq!(h1.join().unwrap(), Ok(()));

            let stats = runtime.telemetry.snapshot();
            assert!(stats.max_concurrent_cores >= 2);
            assert_eq!(stats.busy_rejects, 0);
            assert_eq!(stats.per_core_jobs[0], 1);
            assert_eq!(stats.per_core_jobs[1], 1);
        }
    }

    #[test]
    fn gem_operations_never_return_busy_while_core0_is_running() {
        let (runtime, pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        let page0_ptr = &*pages[0] as *const MockMmioPage as usize;
        let inflight_barrier = StdArc::new(Barrier::new(2));

        let rt_job = runtime.clone();
        let b_job = inflight_barrier.clone();
        let job_thread = thread::spawn(move || {
            let (mut args, mut tasks) = single_core_submit(RKNPU_CORE0_MASK, 1000, 0);
            let mut signalled = false;
            rt_job.submit_with_clock(&mut args, &mut tasks, false, test_clock_nanos, &mut || {
                if !signalled {
                    signalled = true;
                    b_job.wait();
                }
                thread::yield_now();
            })
        });

        inflight_barrier.wait();

        let handle = {
            let mut gem = runtime.gem.lock();
            gem.import(0x8000_0000, 0x1000_0000, 4096, 0, Arc::new(()))
        };
        assert_eq!(
            runtime.gem.lock().get_obj_addr_and_size(handle),
            Some((0x1000_0000, 4096))
        );
        assert!(runtime.gem.lock().get_buffer_info(handle).is_some());
        assert!(runtime.gem.lock().buffer_retainer(handle).is_some());
        assert_eq!(
            run_action(
                runtime.hw_version,
                &runtime.data,
                runtime.iommu_enabled,
                RknpuAction::GetDrvVersion,
            ),
            Ok(908)
        );
        runtime.gem.lock().destroy(handle);

        unsafe {
            (&*(page0_ptr as *const MockMmioPage)).set_interrupt_status(0x3);
        }
        assert_eq!(job_thread.join().unwrap(), Ok(()));
    }

    #[test]
    fn same_core_contention_honors_nonblock_and_blocking_fifo() {
        let (runtime, pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        let page0_ptr = &*pages[0] as *const MockMmioPage as usize;
        let lease0 = runtime
            .acquire_cores(RKNPU_CORE0_MASK, false, 100, test_clock_nanos, &mut || {})
            .expect("initial CORE0 lease must succeed");

        let (mut nb_args, mut nb_tasks) =
            single_core_submit(RKNPU_CORE0_MASK, 100, RKNPU_JOB_NONBLOCK);
        assert_eq!(
            runtime.submit_with_clock(
                &mut nb_args,
                &mut nb_tasks,
                false,
                test_clock_nanos,
                &mut || {}
            ),
            Err(Error::Busy)
        );
        assert_eq!(runtime.telemetry.snapshot().busy_rejects, 1);

        let (mut short_args, mut short_tasks) = single_core_submit(RKNPU_CORE0_MASK, 5, 0);
        assert_eq!(
            runtime.submit_with_clock(
                &mut short_args,
                &mut short_tasks,
                false,
                test_clock_nanos,
                &mut || thread::sleep(Duration::from_millis(2)),
            ),
            Err(Error::TimedOut)
        );
        assert!(runtime.scheduler.lock().waiters.is_empty());

        let rt_waiter = runtime.clone();
        let waiter_handle = thread::spawn(move || {
            let (mut args, mut tasks) = single_core_submit(RKNPU_CORE0_MASK, 1000, 0);
            rt_waiter.submit_with_clock(&mut args, &mut tasks, false, test_clock_nanos, &mut || {
                if unsafe { (&*(page0_ptr as *const MockMmioPage)).interrupt_mask() } != 0 {
                    unsafe {
                        (&*(page0_ptr as *const MockMmioPage)).set_interrupt_status(0x3);
                    }
                }
                thread::yield_now();
            })
        });

        let deadline = Instant::now() + Duration::from_secs(1);
        while runtime.scheduler.lock().waiters.is_empty() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        drop(lease0);

        assert_eq!(waiter_handle.join().unwrap(), Ok(()));
        assert!(runtime.telemetry.snapshot().wait_contentions >= 1);
    }

    #[test]
    fn mixed_single_and_multicore_requests_are_deadlock_and_starvation_free() {
        let (runtime, pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        let page0_ptr = &*pages[0] as *const MockMmioPage as usize;
        let page1_ptr = &*pages[1] as *const MockMmioPage as usize;

        // Hold CORE0; AUTO must pick idle CORE1 without blocking.
        let lease0 = runtime
            .acquire_cores(RKNPU_CORE0_MASK, false, 100, test_clock_nanos, &mut || {})
            .unwrap();
        let lease_auto = runtime
            .acquire_cores(
                RKNPU_CORE_AUTO_MASK,
                true,
                100,
                test_clock_nanos,
                &mut || {},
            )
            .expect("AUTO must immediately route to idle CORE1");
        assert_eq!(lease_auto.acquired_mask, RKNPU_CORE1_MASK);
        drop(lease_auto);

        // Queue a CORE0|CORE1 waiter while CORE0 is still held.
        let rt_multi = runtime.clone();
        let multi_handle = thread::spawn(move || {
            let (mut args, mut tasks) =
                multi_core_submit(RKNPU_CORE0_MASK | RKNPU_CORE1_MASK, 1000, 0);
            rt_multi.submit_with_clock(&mut args, &mut tasks, false, test_clock_nanos, &mut || {
                let p0 = unsafe { &*(page0_ptr as *const MockMmioPage) };
                let p1 = unsafe { &*(page1_ptr as *const MockMmioPage) };
                if p0.interrupt_mask() != 0 && p1.interrupt_mask() != 0 {
                    p0.set_interrupt_status(0x3);
                    p1.set_interrupt_status(0x3);
                }
                thread::yield_now();
            })
        });

        let deadline = Instant::now() + Duration::from_secs(1);
        while runtime.scheduler.lock().waiters.is_empty() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }

        // Late-arriving NONBLOCK CORE1 must not starve the queued CORE0|CORE1 waiter.
        let (mut cut_args, mut cut_tasks) =
            single_core_submit(RKNPU_CORE1_MASK, 100, RKNPU_JOB_NONBLOCK);
        assert_eq!(
            runtime.submit_with_clock(
                &mut cut_args,
                &mut cut_tasks,
                false,
                test_clock_nanos,
                &mut || {},
            ),
            Err(Error::Busy)
        );

        drop(lease0);
        assert_eq!(multi_handle.join().unwrap(), Ok(()));
    }

    #[test]
    fn queued_requests_expire_before_reclaim_at_the_deadline() {
        static NOW: AtomicU64 = AtomicU64::new(0);
        fn clock() -> u64 {
            NOW.load(Ordering::Relaxed)
        }
        let (rt, _pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        // The fast path may acquire a free core with a zero wait budget.
        let mut holder = Some(rt.acquire_cores(1, false, 0, clock, &mut || {}).unwrap());
        let mut zero = Admission::default();
        assert!(matches!(
            rt.acquire_measured(1, false, 0, clock, &mut || panic!(), &mut zero),
            Err(Error::TimedOut)
        ));
        assert!(zero.queue_timeout && zero.queued && zero.wait_ns == 0);
        let mut queued = Admission::default();
        let mut release = || {
            drop(holder.take());
            NOW.store(NANOS_PER_MILLISECOND, Ordering::Relaxed);
        };
        assert!(matches!(
            rt.acquire_measured(1, false, 1, clock, &mut release, &mut queued),
            Err(Error::TimedOut)
        ));
        assert!(queued.queue_timeout && queued.wait_ns == NANOS_PER_MILLISECOND);
        assert!(rt.scheduler.lock().waiters.is_empty());
        assert!(rt.acquire_cores(1, true, 0, clock, &mut || {}).is_ok());
    }

    #[test]
    fn partial_start_then_stuck_clear_retains_dma_through_cleanup() {
        let (runtime, pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        let owner = Arc::new(());
        let handle = runtime
            .gem
            .lock()
            .import(0x8000_0000, 0x1000_0000, 4096, 0, owner.clone());
        pages[1].set_interrupt_status(3);
        let (mut args, mut tasks) = multi_core_submit(3, 5, 0);
        let mut metrics = Admission::default();
        assert_eq!(
            runtime.submit_measured(
                &mut args,
                &mut tasks,
                false,
                test_clock_nanos,
                &mut thread::yield_now,
                &mut metrics
            ),
            Err(Error::Quarantined)
        );
        assert!(metrics.fault && !metrics.queue_timeout);
        assert_ne!(pages[0].interrupt_mask(), 0);
        assert_eq!(pages[1].interrupt_mask(), 0);
        for _ in 0..2 {
            let mut pool = runtime.gem.lock();
            assert_eq!(
                cleanup_gem_if_safe(runtime.device_state(), || pool.destroy(handle)),
                Err(Error::Quarantined)
            );
            assert!(Arc::strong_count(&owner) > 1);
        }
    }

    #[test]
    fn concurrent_hardware_timeouts_fence_both_jobs() {
        std::thread_local! {
            static TIME: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
        }
        fn clock() -> u64 {
            TIME.with(|t| t.get())
        }
        let (rt, pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        let started = StdArc::new(AtomicU32::new(0));
        let mut workers = Vec::new();
        for mask in [1, 2] {
            let rt = rt.clone();
            let started = started.clone();
            workers.push(thread::spawn(move || {
                let mut hook = || {
                    started.fetch_or(mask, Ordering::SeqCst);
                    let until = Instant::now() + Duration::from_secs(2);
                    while started.load(Ordering::SeqCst) != 3 {
                        assert!(Instant::now() < until);
                        thread::yield_now();
                    }
                    TIME.with(|t| t.set(NANOS_PER_MILLISECOND));
                };
                let (mut args, mut tasks) = single_core_submit(mask, 1, 0);
                assert_eq!(
                    rt.submit_with_clock(&mut args, &mut tasks, false, clock, &mut hook),
                    Err(Error::Quarantined)
                );
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(pages.iter().take(2).all(|page| page.interrupt_mask() != 0));
        assert_eq!(rt.telemetry.snapshot().timeout_recoveries, 2);
        assert_eq!(rt.telemetry.snapshot().shared_reset_skips, 1);
        assert_eq!(rt.device_state(), DeviceState::Quarantined);
    }

    #[test]
    fn conflicting_waiters_are_granted_in_order() {
        let (runtime, _pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        let first = runtime
            .acquire_cores(1, false, 100, test_clock_nanos, &mut || {})
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut workers = Vec::new();
        for index in 0..2 {
            let rt = runtime.clone();
            let tx = tx.clone();
            workers.push(thread::spawn(move || {
                let mut metrics = Admission::default();
                let _lease = rt
                    .acquire_measured(
                        1,
                        false,
                        2000,
                        test_clock_nanos,
                        &mut thread::yield_now,
                        &mut metrics,
                    )
                    .unwrap();
                assert!(metrics.queued);
                tx.send(index).unwrap();
            }));
            let deadline = Instant::now() + Duration::from_secs(1);
            while runtime.scheduler.lock().waiters.len() != index + 1 {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
        }
        drop(first);
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [0, 1]);
    }

    #[test]
    fn simultaneous_faults_cannot_restore_or_reclaim_a_peer() {
        let (r0, calls, _) = MockReset::new("srst_a0", 0x1c9);
        let (runtime, _pages) = build_mock_runtime(RknpuType::Rk3576, alloc::vec![r0]);
        let both = StdArc::new(Barrier::new(2));
        let mut workers = Vec::new();
        for mask in [1, 2] {
            let rt = runtime.clone();
            let barrier = both.clone();
            workers.push(thread::spawn(move || {
                let lease = rt
                    .acquire_cores(mask, true, 0, test_clock_nanos, &mut || {})
                    .unwrap();
                barrier.wait();
                assert_eq!(rt.recover_fault(&lease), Err(Error::Quarantined));
                assert!(matches!(rt.start_guard(), Err(RknpuError::DeviceNotReady)));
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.device_state(), DeviceState::Quarantined);
    }

    #[test]
    fn incomplete_dual_submit_fences_device_on_unexpected_status() {
        let (runtime, pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        let (mut args, mut tasks) = multi_core_submit(3, 1000, 0);
        let result =
            runtime.submit_with_clock(&mut args, &mut tasks, false, test_clock_nanos, &mut || {
                pages[0].set_interrupt_status(0xc);
            });
        assert_eq!(result, Err(Error::Quarantined));
        assert!(matches!(
            runtime.acquire_cores(2, true, 1, test_clock_nanos, &mut || {}),
            Err(Error::Quarantined)
        ));
    }

    #[test]
    fn zero_completion_mask_does_not_start_either_core() {
        let (runtime, pages) = build_mock_runtime(RknpuType::Rk3576, Vec::new());
        let (mut args, mut tasks) = multi_core_submit(3, 20, 0);
        tasks[1].int_mask = 0;
        assert_eq!(
            runtime.submit_with_clock(&mut args, &mut tasks, false, test_clock_nanos, &mut || {}),
            Err(Error::InvalidData)
        );
        assert_eq!(pages[0].interrupt_mask(), 0);
        assert_eq!(runtime.device_state(), DeviceState::Operational);
    }

    #[test]
    fn rk3576_timeout_reset_isolates_shared_cbuf_while_other_core_active() {
        let (r0, c0, _) = MockReset::new("srst_a0", 0x1c9);
        let (r1, c1, _f1) = MockReset::new("srst_a1", 0x1d0);
        let (rc0, cc0, _fc0) = MockReset::new("srst_a_cbuf", 0x200);
        let (rc1, cc1, _fc1) = MockReset::new("srst_h_cbuf", 0x20c);

        let (runtime, pages) = build_mock_runtime(RknpuType::Rk3576, alloc::vec![r0, r1, rc0, rc1]);

        // The second lease precludes safe reset. Fence without touching either core.
        let lease1 = runtime
            .acquire_cores(RKNPU_CORE1_MASK, false, 100, test_clock_nanos, &mut || {})
            .unwrap();
        let (mut args0, mut tasks0) = single_core_submit(RKNPU_CORE0_MASK, 5, 0);
        assert_eq!(
            runtime.submit_with_clock(
                &mut args0,
                &mut tasks0,
                false,
                test_clock_nanos,
                &mut || thread::sleep(Duration::from_millis(2)),
            ),
            Err(Error::Quarantined)
        );
        assert_eq!(c0.load(Ordering::SeqCst), 0);
        assert_eq!(c1.load(Ordering::SeqCst), 0);
        assert_eq!(cc0.load(Ordering::SeqCst), 0);
        assert_eq!(cc1.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.telemetry.snapshot().shared_reset_skips, 1);
        assert_eq!(runtime.recover_fault(&lease1), Err(Error::Quarantined));
        drop(lease1);
        assert_eq!(runtime.ensure_operational(), Err(Error::Quarantined));
        drop(runtime);
        drop(pages);
    }

    #[test]
    fn rk3576_fault_never_reopens_or_releases_backing() {
        let required = [
            ("srst_a0", 0x1c9),
            ("srst_a1", 0x1d0),
            ("srst_a_cbuf", 0x200),
            ("srst_h_cbuf", 0x20c),
        ];
        // Missing either CBUF, duplicate, wrong ID, unknown, extra, complete and failing reset.
        for case in 0..8 {
            let mut config = required.to_vec();
            match case {
                0 | 1 => {
                    config.remove(3 - case);
                }
                2 => config[3] = config[2],
                3 => config[3].1 = 0x200,
                4 => config[3].0 = "unknown",
                5 => config.push(required[0]),
                _ => config.reverse(),
            }
            let mut lines = Vec::new();
            let mut counts = Vec::new();
            for (name, id) in config {
                let (line, count, fail) = MockReset::new(name, id);
                fail.store(case == 7 && name == "srst_a0", Ordering::SeqCst);
                lines.push(line);
                counts.push(count);
            }
            let (rt, _pages) = build_mock_runtime(RknpuType::Rk3576, lines);
            let owner = Arc::new(());
            let handle = rt
                .gem
                .lock()
                .import(0x8000_0000, 0x1000_0000, 4096, 0, owner.clone());
            std::thread_local! {
                static TIME: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
            }
            fn now() -> u64 {
                TIME.with(|time| time.get())
            }
            TIME.with(|time| time.set(0));
            let (mut args, mut tasks) = single_core_submit(1, 1, 0);
            let result = rt.submit_with_clock(&mut args, &mut tasks, false, now, &mut || {
                TIME.with(|time| time.set(NANOS_PER_MILLISECOND));
            });
            assert_eq!(result, Err(Error::Quarantined), "case {case}");
            assert_eq!(rt.telemetry.snapshot().timeout_recoveries, 1);
            assert_eq!(rt.scheduler.lock().busy_mask, 0);
            assert!(matches!(
                rt.acquire_cores(2, true, 0, test_clock_nanos, &mut || {}),
                Err(Error::Quarantined)
            ));
            for _ in 0..2 {
                assert_eq!(rt.destroy_gem(handle), Err(Error::Quarantined));
                assert!(Arc::strong_count(&owner) > 1);
            }
            let writes: u64 = counts.iter().map(|c| c.load(Ordering::SeqCst)).sum();
            assert_eq!(
                writes,
                match case {
                    6 => 4,
                    7 => 1,
                    _ => 0,
                },
                "case {case}"
            );
        }
    }
}
