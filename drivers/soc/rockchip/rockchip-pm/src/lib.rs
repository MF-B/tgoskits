#![no_std]
//! # RK3588 Power Management Driver
//!
//! This crate provides power management functionality for RK3588 series SoCs,
//! particularly for NPU power domain control.
//!
//! # Features
//!
//! - Dynamic power domain on/off control
//! - Support for multiple SoC variants (RK3588, RK3568)
//! - Device tree compatible string based auto-detection
//! - Safe register access and status checking
//!
//! # Example
//!
//! ```no_run
//! use core::ptr::NonNull;
//!
//! use rockchip_pm::{PowerDomain, RkBoard, RockchipPM};
//!
//! // Create driver instance with base address and board type
//! let base = unsafe { NonNull::new_unchecked(0xfd5d8000 as *mut u8) };
//! let mut pm = RockchipPM::new(base, RkBoard::Rk3588);
//!
//! // Turn on NPU power domain
//! pm.power_domain_on(PowerDomain(8)).unwrap();
//!
//! // Turn off NPU power domain
//! pm.power_domain_off(PowerDomain(8)).unwrap();
//! ```

extern crate alloc;

use alloc::vec::Vec;
use core::ptr::NonNull;

use mbarrier::mb;
use rdif_base::DriverGeneric;

use crate::{registers::PmuRegs, variants::RockchipPmuInfo};

mod registers;
mod variants;

pub use variants::PowerDomain;

/// Supported Rockchip SoC board types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RkBoard {
    /// RK3588 SoC
    Rk3588,
    /// RK3576 SoC
    Rk3576,
    /// RK3568 SoC
    Rk3568,
}

/// Power management operation errors
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PmError {
    /// The specified power domain does not exist
    DomainNotFound,
    /// Timeout waiting for power domain status
    Timeout,
    /// Hardware error
    HardwareError,
}

/// Result type for power management operations
pub type PmResult<T> = Result<T, PmError>;

/// Rockchip Power Management Unit driver
///
/// This structure provides control over power domains for Rockchip SoCs,
/// allowing dynamic power gating of various IP blocks like GPU, NPU, VCODEC, etc.
pub struct RockchipPM {
    _board: RkBoard,
    reg: PmuRegs,
    info: RockchipPmuInfo,
    qos: Vec<(PowerDomain, QosState)>,
    pending_power_on: Vec<PowerDomain>,
}

const QOS_OFFSETS: [usize; 5] = [0x08, 0x0c, 0x10, 0x14, 0x18];
const QOS_UNSAVED: [u32; 5] = [u32::MAX; 5];

#[cfg(test)]
static POWER_ON_DELAYS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

struct QosState {
    regs: mmio_api::MmioRaw,
    saved: [u32; 5],
}

fn default_qos(board: RkBoard) -> Vec<(PowerDomain, QosState)> {
    if board != RkBoard::Rk3576 {
        return Vec::new();
    }
    // pm_qos phandles 0x70 and 0x71 on ROCK 4D's RK3576 NPU0/NPU1 domains.
    [0x27f2_0000usize, 0x27f2_1000usize]
        .into_iter()
        .enumerate()
        .filter_map(|(index, address)| {
            let regs = axklib::mmio::ioremap_raw(mmio_api::MmioAddr::from(address as u64), 0x20)
                .map_err(|error| log::warn!("RK3576 QoS map {address:#x}: {error:?}"))
                .ok()?;
            Some((
                PowerDomain(index + 2),
                QosState {
                    regs,
                    saved: QOS_UNSAVED,
                },
            ))
        })
        .collect()
}

impl RockchipPM {
    /// Create a new RockchipPM driver instance
    ///
    /// # Arguments
    ///
    /// * `base` - Base address of the PMU registers
    /// * `board` - The specific board type (RK3588 or RK3568)
    ///
    /// # Example
    ///
    /// ```no_run
    /// use core::ptr::NonNull;
    ///
    /// use rockchip_pm::{RkBoard, RockchipPM};
    ///
    /// let base = unsafe { NonNull::new_unchecked(0xfd5d8000 as *mut u8) };
    /// let pm = RockchipPM::new(base, RkBoard::Rk3588);
    /// ```
    pub fn new(base: NonNull<u8>, board: RkBoard) -> Self {
        Self {
            _board: board,
            info: RockchipPmuInfo::new(board),
            reg: PmuRegs::new(base),
            qos: default_qos(board),
            pending_power_on: Vec::new(),
        }
    }

    /// Create a new RockchipPM driver instance using device tree compatible string
    ///
    /// # Arguments
    ///
    /// * `base` - Base address of the PMU registers
    /// * `compatible` - Device tree compatible string (e.g., "rockchip,rk3588-power-controller")
    ///
    /// # Panics
    ///
    /// Panics if the compatible string is not supported
    ///
    /// # Example
    ///
    /// ```no_run
    /// use core::ptr::NonNull;
    ///
    /// use rockchip_pm::RockchipPM;
    ///
    /// let base = unsafe { NonNull::new_unchecked(0xfd5d8000 as *mut u8) };
    /// let pm = RockchipPM::new_with_compatible(base, "rockchip,rk3588-power-controller");
    /// ```
    pub fn new_with_compatible(base: NonNull<u8>, compatible: &str) -> Self {
        let board = match compatible {
            "rockchip,rk3568-power-controller" => RkBoard::Rk3568,
            "rockchip,rk3576-power-controller" => RkBoard::Rk3576,
            "rockchip,rk3588-power-controller" => RkBoard::Rk3588,
            _ => panic!("Unsupported compatible string: {compatible}"),
        };

        Self {
            _board: board,
            info: RockchipPmuInfo::new(board),
            reg: PmuRegs::new(base),
            qos: default_qos(board),
            pending_power_on: Vec::new(),
        }
    }

    /// Find a power domain by its name
    ///
    /// # Arguments
    ///
    /// * `name` - Name of the power domain (e.g., "npu", "gpu", "vcodec")
    ///
    /// # Returns
    ///
    /// `Some(PowerDomain)` if found, `None` otherwise
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use rockchip_pm::{RockchipPM, RkBoard, PowerDomain};
    /// # use core::ptr::NonNull;
    /// # let base = unsafe { NonNull::new_unchecked(0xfd5d8000 as *mut u8) };
    /// # let pm = RockchipPM::new(base, RkBoard::Rk3588);
    /// let domain = pm.get_power_dowain_by_name("npu");
    /// assert_eq!(domain, Some(PowerDomain(8)));
    /// ```
    pub fn get_power_dowain_by_name(&self, name: &str) -> Option<PowerDomain> {
        for (domain, info) in &self.info.domains {
            if info.name == name {
                return Some(*domain);
            }
        }
        None
    }

    /// Turn on the specified power domain
    ///
    /// This function enables power to the specified domain, initializing the
    /// associated hardware blocks.
    ///
    /// # Arguments
    ///
    /// * `domain` - The power domain to turn on
    ///
    /// # Errors
    ///
    /// Returns `PmError::DomainNotFound` if the domain does not exist
    /// Returns `PmError::Timeout` if the power domain fails to turn on within the timeout period
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use rockchip_pm::{RockchipPM, RkBoard, PowerDomain};
    /// # use core::ptr::NonNull;
    /// # let base = unsafe { NonNull::new_unchecked(0xfd5d8000 as *mut u8) };
    /// # let mut pm = RockchipPM::new(base, RkBoard::Rk3588);
    /// pm.power_domain_on(PowerDomain(8)).unwrap();
    /// ```
    pub fn power_domain_on(&mut self, domain: PowerDomain) -> PmResult<()> {
        self.set_power_domain(domain, true)
    }

    /// Turn off the specified power domain
    ///
    /// This function cuts power to the specified domain, putting the associated
    /// hardware blocks into a low-power state.
    ///
    /// # Arguments
    ///
    /// * `domain` - The power domain to turn off
    ///
    /// # Errors
    ///
    /// Returns `PmError::DomainNotFound` if the domain does not exist
    /// Returns `PmError::Timeout` if the power domain fails to turn off within the timeout period
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use rockchip_pm::{RockchipPM, RkBoard, PowerDomain};
    /// # use core::ptr::NonNull;
    /// # let base = unsafe { NonNull::new_unchecked(0xfd5d8000 as *mut u8) };
    /// # let mut pm = RockchipPM::new(base, RkBoard::Rk3588);
    /// pm.power_domain_off(PowerDomain(8)).unwrap();
    /// ```
    pub fn power_domain_off(&mut self, domain: PowerDomain) -> PmResult<()> {
        self.set_power_domain(domain, false)
    }

    /// Set power domain state
    ///
    /// Internal function that handles the actual power control sequence.
    /// This includes writing to power control registers and waiting for
    /// the power domain to reach the desired state.
    ///
    /// # Arguments
    ///
    /// * `domain` - The power domain to control
    /// * `power_on` - `true` to turn on, `false` to turn off
    fn set_power_domain(&mut self, domain: PowerDomain, power_on: bool) -> PmResult<()> {
        let domain_info = self
            .info
            .domains
            .get(&domain)
            .cloned()
            .ok_or(PmError::DomainNotFound)?;
        if domain_info.pwr_mask == 0 {
            return Ok(());
        }

        if power_on {
            return self.finish_power_on(&domain, &domain_info);
        }
        if !self.is_domain_on(&domain)? {
            self.clear_pending_power_on(&domain);
            return Ok(());
        }
        self.save_qos(domain);
        match self.try_power_off(&domain, &domain_info) {
            Ok(()) => Ok(()),
            Err(error) if self.rollback_power_off(&domain, &domain_info).is_ok() => Err(error),
            Err(_) => Err(PmError::Timeout),
        }
    }

    /// Finish a power-on transaction. It is valid to call this after a
    /// previous wait timed out: hardware status alone is not sufficient proof
    /// that the idle release, settling delay and QoS restore already happened.
    fn finish_power_on(
        &mut self,
        domain: &PowerDomain,
        domain_info: &crate::variants::RockchipDomainInfo,
    ) -> PmResult<()> {
        let retry = self.pending_power_on.contains(domain);
        if !retry
            && self.powered_on_confirmed(domain, domain_info)?
            && !self.clock_is_ungated(domain_info)
        {
            return Ok(());
        }
        self.mark_pending_power_on(domain);
        self.ungate_domain_clock(domain_info, true);
        // Rewriting power-on also cancels a power-off command left behind by
        // an earlier timeout.
        self.write_power_control(domain, true)?;
        self.wait_power_domain_stable(domain, true)?;
        self.set_idle_request(domain_info, false)?;
        Self::wait_power_on_delay(domain_info.delay_us);
        self.restore_qos(*domain);
        if !self.powered_on_confirmed(domain, domain_info)? {
            return Err(PmError::HardwareError);
        }
        self.ungate_domain_clock(domain_info, false);
        if self.clock_is_ungated(domain_info) {
            return Err(PmError::HardwareError);
        }
        self.clear_pending_power_on(domain);
        Ok(())
    }

    fn try_power_off(
        &mut self,
        domain: &PowerDomain,
        domain_info: &crate::variants::RockchipDomainInfo,
    ) -> PmResult<()> {
        self.ungate_domain_clock(domain_info, true);
        self.set_idle_request(domain_info, true)?;
        self.write_power_control(domain, false)?;
        self.wait_power_domain_stable(domain, false)?;
        // Wait success is necessary but not enough: the last power command
        // itself must be the requested one.
        if self.power_control_is_on(domain_info) {
            return Err(PmError::HardwareError);
        }
        self.ungate_domain_clock(domain_info, false);
        if self.clock_is_ungated(domain_info) {
            return Err(PmError::HardwareError);
        }
        self.clear_pending_power_on(domain);
        Ok(())
    }

    /// Undo every visible part of a failed power-off. The caller still gets
    /// the original off failure; a successful rollback only makes the domain
    /// safe to use after a fresh, fully verified power-on request.
    fn rollback_power_off(
        &mut self,
        domain: &PowerDomain,
        domain_info: &crate::variants::RockchipDomainInfo,
    ) -> PmResult<()> {
        self.mark_pending_power_on(domain);
        self.ungate_domain_clock(domain_info, true);
        // The previous command may already have written power-off even though
        // its status wait timed out. Explicitly cancel it.
        self.write_power_control(domain, true)?;
        self.wait_power_domain_stable(domain, true)?;
        self.set_idle_request(domain_info, false)?;
        Self::wait_power_on_delay(domain_info.delay_us);
        self.restore_qos(*domain);
        if !self.powered_on_confirmed(domain, domain_info)? {
            return Err(PmError::HardwareError);
        }
        self.ungate_domain_clock(domain_info, false);
        if self.clock_is_ungated(domain_info) {
            return Err(PmError::HardwareError);
        }
        self.clear_pending_power_on(domain);
        Ok(())
    }

    fn mark_pending_power_on(&mut self, domain: &PowerDomain) {
        if !self.pending_power_on.contains(domain) {
            self.pending_power_on.push(*domain);
        }
    }

    fn clear_pending_power_on(&mut self, domain: &PowerDomain) {
        self.pending_power_on.retain(|pending| pending != domain);
    }

    fn powered_on_confirmed(
        &self,
        domain: &PowerDomain,
        domain_info: &crate::variants::RockchipDomainInfo,
    ) -> PmResult<bool> {
        if !self.is_domain_on(domain)? {
            return Ok(false);
        }
        Ok(self.power_control_is_on(domain_info)
            && !self.idle_state_pending(domain_info)
            && !self.qos_needs_restore(*domain))
    }

    fn power_control_is_on(&self, info: &crate::variants::RockchipDomainInfo) -> bool {
        let offset = (self.info.pwr_offset + info.pwr_offset) as usize;
        self.reg.read_u32(offset) & info.pwr_mask as u32 == 0
    }

    fn clock_is_ungated(&self, info: &crate::variants::RockchipDomainInfo) -> bool {
        let mask = info.clk_ungate_mask as u32;
        mask != 0
            && self.info.clk_ungate_offset != 0
            && self.reg.read_u32(self.info.clk_ungate_offset as usize) & mask != 0
    }

    fn idle_state_pending(&self, info: &crate::variants::RockchipDomainInfo) -> bool {
        if info.req_mask == 0 {
            return false;
        }
        let req_offset = (self.info.req_offset + info.req_offset) as usize;
        let request = self.reg.read_u32(req_offset) & info.req_mask as u32;
        let ack = self.reg.read_u32(self.info.ack_offset as usize) & info.ack_mask as u32;
        let idle = self.reg.read_u32(self.info.idle_offset as usize) & info.idle_mask as u32;
        request != 0 || ack != 0 || idle != 0
    }

    fn wait_power_on_delay(delay_us: u32) {
        #[cfg(test)]
        if delay_us != 0 {
            POWER_ON_DELAYS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        #[cfg(not(test))]
        if delay_us != 0 {
            axklib::time::busy_wait(core::time::Duration::from_micros(u64::from(delay_us)));
        }
    }

    fn save_qos(&mut self, domain: PowerDomain) {
        for (record_domain, qos) in &mut self.qos {
            if *record_domain != domain {
                continue;
            }
            for (index, offset) in QOS_OFFSETS.into_iter().enumerate() {
                qos.saved[index] = qos.regs.read::<u32>(offset);
            }
            log::debug!("saved RK3576 QoS state for domain {domain:?}");
        }
    }

    fn restore_qos(&mut self, domain: PowerDomain) {
        for (record_domain, qos) in &mut self.qos {
            if *record_domain != domain {
                continue;
            }
            if qos.saved == QOS_UNSAVED {
                continue;
            }
            let saved = qos.saved;
            for (index, offset) in QOS_OFFSETS.into_iter().enumerate() {
                qos.regs.write::<u32>(offset, saved[index]);
            }
            mb();
            if QOS_OFFSETS
                .into_iter()
                .enumerate()
                .all(|(index, offset)| qos.regs.read::<u32>(offset) == saved[index])
            {
                // A snapshot is pending only until its restore is physically
                // observed.  Later power-on calls must not overwrite a value
                // changed by the running device with this old snapshot.
                qos.saved = QOS_UNSAVED;
                log::debug!("restored RK3576 QoS state for domain {domain:?}");
            } else {
                log::warn!("RK3576 QoS restore was not confirmed for domain {domain:?}");
            }
        }
    }

    fn qos_needs_restore(&self, domain: PowerDomain) -> bool {
        for (record_domain, qos) in &self.qos {
            if *record_domain != domain || qos.saved == QOS_UNSAVED {
                continue;
            }
            for (index, offset) in QOS_OFFSETS.into_iter().enumerate() {
                if qos.regs.read::<u32>(offset) != qos.saved[index] {
                    return true;
                }
            }
        }
        false
    }

    fn ungate_domain_clock(&self, info: &crate::variants::RockchipDomainInfo, ungate: bool) {
        let mask = info.clk_ungate_mask as u32;
        if mask == 0 || self.info.clk_ungate_offset == 0 {
            return;
        }
        let value = if ungate {
            mask | (mask << 16)
        } else {
            mask << 16
        };
        self.reg
            .write_u32(self.info.clk_ungate_offset as usize, value);
    }

    fn set_idle_request(
        &self,
        info: &crate::variants::RockchipDomainInfo,
        idle: bool,
    ) -> PmResult<()> {
        if info.req_mask == 0 {
            return Ok(());
        }
        let offset = (self.info.req_offset + info.req_offset) as usize;
        if info.req_w_mask != 0 {
            let value = if idle {
                (info.req_mask as u32) | (info.req_w_mask as u32)
            } else {
                info.req_w_mask as u32
            };
            self.reg.write_u32(offset, value);
        } else {
            let current = self.reg.read_u32(offset);
            let value = if idle {
                current | info.req_mask as u32
            } else {
                current & !(info.req_mask as u32)
            };
            self.reg.write_u32(offset, value);
        }
        mb();
        let mask = info.ack_mask as u32;
        let target = if idle { mask } else { 0 };
        let mut acked = false;
        for _ in 0..10_000 {
            if self.reg.read_u32(self.info.ack_offset as usize) & mask == target {
                acked = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !acked {
            return Err(PmError::Timeout);
        }
        let idle_mask = info.idle_mask as u32;
        let mut is_idle = false;
        for _ in 0..10_000 {
            let value = self.reg.read_u32(self.info.idle_offset as usize);
            let target = if idle { idle_mask } else { 0 };
            if value & idle_mask == target {
                is_idle = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !is_idle {
            return Err(PmError::Timeout);
        }
        Ok(())
    }

    /// Write to power control register
    ///
    /// Internal function that handles writing to the PMU power control registers.
    /// Supports both write-enable mask mode and read-modify-write mode.
    ///
    /// # Arguments
    ///
    /// * `domain` - The power domain to control
    /// * `power_on` - `true` to turn on, `false` to turn off
    fn write_power_control(&mut self, domain: &PowerDomain, power_on: bool) -> PmResult<()> {
        let domain_info = self
            .info
            .domains
            .get(domain)
            .ok_or(PmError::DomainNotFound)?;
        let pwr_offset = self.info.pwr_offset + domain_info.pwr_offset;

        if domain_info.pwr_w_mask != 0 {
            // Use write-enable mask mode
            let value = if power_on {
                domain_info.pwr_w_mask
            } else {
                domain_info.pwr_mask | domain_info.pwr_w_mask
            };
            self.reg.write_u32(pwr_offset as usize, value as u32);
        } else {
            // Use read-modify-write mode
            let current = self.reg.read_u32(pwr_offset as usize);
            let new_value = if power_on {
                current & !(domain_info.pwr_mask as u32)
            } else {
                current | (domain_info.pwr_mask as u32)
            };
            self.reg.write_u32(pwr_offset as usize, new_value);
        }

        mb();

        Ok(())
    }

    /// Wait for power domain status to stabilize
    ///
    /// Polls the power domain status register until the expected state is reached
    /// or a timeout occurs.
    ///
    /// # Arguments
    ///
    /// * `domain` - The power domain to monitor
    /// * `expected_on` - The expected power state (`true` for on, `false` for off)
    ///
    /// # Errors
    ///
    /// Returns `PmError::Timeout` if the domain does not reach the expected state
    /// within the timeout period
    fn wait_power_domain_stable(&self, domain: &PowerDomain, expected_on: bool) -> PmResult<()> {
        for _ in 0..10000 {
            if self.is_domain_on(domain)? == expected_on {
                return Ok(());
            }
        }
        Err(PmError::Timeout)
    }

    /// Check if a power domain is powered on
    ///
    /// Reads the appropriate status register to determine if a power domain
    /// is currently powered on. Supports multiple status register types.
    ///
    /// # Arguments
    ///
    /// * `domain` - The power domain to check
    ///
    /// # Returns
    ///
    /// `true` if the domain is powered on, `false` otherwise
    fn is_domain_on(&self, domain: &PowerDomain) -> PmResult<bool> {
        let domain_info = self
            .info
            .domains
            .get(domain)
            .ok_or(PmError::DomainNotFound)?;

        if domain_info.repair_status_mask != 0 {
            // Use repair status register
            let val = self.reg.read_u32(self.info.repair_status_offset as usize);
            // 1'b1: power on, 1'b0: power off
            return Ok((val & (domain_info.repair_status_mask as u32)) != 0);
        }

        if domain_info.status_mask == 0 {
            // Domain only has idle status
            return Ok(!self.is_domain_idle(domain)?);
        }

        let val = self.reg.read_u32(self.info.status_offset as usize);
        // 1'b0: power on, 1'b1: power off
        Ok((val & (domain_info.status_mask as u32)) == 0)
    }

    /// Check if a power domain is idle
    ///
    /// Reads the idle status register to determine if a power domain
    /// is in idle state.
    ///
    /// # Arguments
    ///
    /// * `domain` - The power domain to check
    ///
    /// # Returns
    ///
    /// `true` if the domain is idle, `false` otherwise
    fn is_domain_idle(&self, domain: &PowerDomain) -> PmResult<bool> {
        let domain_info = self
            .info
            .domains
            .get(domain)
            .ok_or(PmError::DomainNotFound)?;

        let val = self.reg.read_u32(self.info.idle_offset as usize);
        Ok((val & (domain_info.idle_mask as u32)) == (domain_info.idle_mask as u32))
    }
}

impl DriverGeneric for RockchipPM {
    fn name(&self) -> &str {
        "Rockchip-PM"
    }
}

#[cfg(test)]
mod review_probe {
    use super::*;

    fn fake_pm(regs: &mut [u32; 512]) -> RockchipPM {
        RockchipPM {
            _board: RkBoard::Rk3576,
            reg: PmuRegs::new(NonNull::new(regs.as_mut_ptr().cast()).unwrap()),
            info: RockchipPmuInfo::new(RkBoard::Rk3576),
            qos: Vec::new(),
            pending_power_on: Vec::new(),
        }
    }

    #[test]
    fn review_npu0_ack_timeout_requires_idle_release_on_rollback() {
        let mut regs = [0u32; 512];
        regs[0x570 / 4] = 1 << 23; // NPU0 remains powered throughout.
        let mut pm = fake_pm(&mut regs);
        let id = PowerDomain(2);
        assert!(matches!(pm.power_domain_off(id), Err(PmError::Timeout)));
        if pm.power_domain_on(id).is_ok() {
            let req = pm.reg.read_u32(0x110);
            let clk = pm.reg.read_u32(0x140);
            assert_eq!(
                (req & 2, clk & 0x1a),
                (0, 0),
                "successful rollback left request={req:#x}, ungate={clk:#x}"
            );
        }
    }

    #[test]
    fn review_nputop_requires_the_full_idle_mask() {
        let mut regs = [0u32; 512];
        regs[0x120 / 4] = 0x18; // all ACK bits
        regs[0x128 / 4] = 0x08; // only one idle bit
        let pm = fake_pm(&mut regs);
        let top = pm.info.domains.get(&PowerDomain(1)).unwrap();
        assert!(
            matches!(pm.set_idle_request(top, true), Err(PmError::Timeout)),
            "accepted 0x08 of 0x18 as fully idle"
        );
    }

    #[test]
    fn review_off_failure_keeps_unconfirmed_domain_blocked() {
        for (ack, idle) in [(2, 0), (0, 2)] {
            let mut regs = [0u32; 512];
            regs[0x570 / 4] = 1 << 23; // NPU0 is still powered.
            regs[0x120 / 4] = ack;
            regs[0x128 / 4] = idle;
            let mut pm = fake_pm(&mut regs);
            let id = PowerDomain(2);
            assert!(matches!(pm.power_domain_off(id), Err(PmError::Timeout)));
            assert!(
                pm.power_domain_on(id).is_err(),
                "partial ACK/idle ({ack},{idle}) was reported as restored"
            );
        }
    }

    #[test]
    fn review_power_off_timeout_cancels_command_then_retry_restores_state() {
        let mut regs = [0u32; 512];
        regs[0x570 / 4] = 1 << 23; // Power status never turns off in this model.
        regs[0x120 / 4] = 2;
        regs[0x128 / 4] = 2;
        let mut pm = fake_pm(&mut regs);
        let id = PowerDomain(2);
        assert!(matches!(pm.power_domain_off(id), Err(PmError::Timeout)));
        // The power-off write must be cancelled even though cleanup could
        // not confirm that the ACK/idle state returned to zero.
        assert_eq!(pm.reg.read_u32(0x214), 0x800000);

        // Model the hardware finally releasing idle. A fresh power-on must
        // finish the remaining work and leave the last power write as ON.
        pm.reg.write_u32(0x120, 0);
        pm.reg.write_u32(0x128, 0);
        pm.power_domain_on(id).unwrap();
        assert_eq!(pm.reg.read_u32(0x214), 0x800000);
        assert_eq!(pm.reg.read_u32(0x110) & 2, 0);
        assert_eq!(pm.reg.read_u32(0x120) & 2, 0);
        assert_eq!(pm.reg.read_u32(0x128) & 2, 0);
        assert_eq!(pm.reg.read_u32(0x140) & 0x1a, 0);
    }

    #[test]
    fn review_power_on_timeout_retry_completes_qos_restore() {
        let mut regs = [0u32; 512];
        let mut qos_regs = [0u32; 8];
        let mut pm = fake_pm(&mut regs);
        let id = PowerDomain(2);
        let qos_ptr = NonNull::new(qos_regs.as_mut_ptr().cast()).unwrap();
        let qos_map =
            unsafe { mmio_api::MmioRaw::new(mmio_api::MmioAddr::from(0u64), qos_ptr, 0x20) };
        pm.qos.push((
            id,
            QosState {
                regs: qos_map,
                saved: [1, 2, 3, 4, 5],
            },
        ));

        // The first attempt writes power-on, but the status still reads off.
        assert!(matches!(pm.power_domain_on(id), Err(PmError::Timeout)));
        pm.reg.write_u32(0x570, 1 << 23); // The domain has now actually come up.
        pm.power_domain_on(id).unwrap();
        assert_eq!(pm.reg.read_u32(0x214), 0x800000);
        assert_eq!(pm.reg.read_u32(0x140) & 0x1a, 0);
        assert_eq!(&qos_regs[2..7], &[1, 2, 3, 4, 5]);
    }

    #[test]
    fn review_nputop_exit_requires_all_idle_bits_clear() {
        let mut regs = [0u32; 512];
        regs[0x120 / 4] = 0; // ACK bits are clear.
        regs[0x128 / 4] = 0x08; // Idle is only partially clear.
        let pm = fake_pm(&mut regs);
        let top = pm.info.domains.get(&PowerDomain(1)).unwrap();
        assert!(matches!(
            pm.set_idle_request(top, false),
            Err(PmError::Timeout)
        ));
    }

    #[test]
    fn review_successful_off_releases_forced_clock() {
        let mut regs = [0u32; 512];
        regs[0x120 / 4] = 2; // idle ACK
        regs[0x128 / 4] = 2; // idle state
        let mut pm = fake_pm(&mut regs);
        let id = PowerDomain(2);
        let info = pm.info.domains.get(&id).unwrap().clone();
        pm.try_power_off(&id, &info).unwrap();
        assert_eq!(pm.reg.read_u32(0x214), 0x800080);
        assert_eq!(pm.reg.read_u32(0x140) & 0x1a, 0);
    }

    #[test]
    fn review_restored_qos_snapshot_is_not_reapplied_by_another_power_on() {
        let mut regs = [0u32; 512];
        let mut qos_regs = [0u32; 8];
        qos_regs[2..7].copy_from_slice(&[1, 2, 3, 4, 5]);
        let mut pm = fake_pm(&mut regs);
        let id = PowerDomain(2);
        let qos_ptr = NonNull::new(qos_regs.as_mut_ptr().cast()).unwrap();
        let qos_map =
            unsafe { mmio_api::MmioRaw::new(mmio_api::MmioAddr::from(0u64), qos_ptr, 0x20) };
        pm.qos.push((
            id,
            QosState {
                regs: qos_map,
                saved: QOS_UNSAVED,
            },
        ));
        let info = pm.info.domains.get(&id).unwrap().clone();
        pm.reg.write_u32(0x120, 2);
        pm.reg.write_u32(0x128, 2);
        pm.save_qos(id);
        pm.try_power_off(&id, &info).unwrap();

        // Model the domain powering up and releasing its idle state.
        pm.reg.write_u32(0x570, 1 << 23);
        pm.reg.write_u32(0x120, 0);
        pm.reg.write_u32(0x128, 0);
        pm.power_domain_on(id).unwrap();
        assert_eq!(&qos_regs[2..7], &[1, 2, 3, 4, 5]);
        qos_regs[2] = 9;
        pm.power_domain_on(id).unwrap();
        assert_eq!(
            qos_regs[2], 9,
            "an already restored snapshot overwrote the active QoS state"
        );
    }

    #[test]
    fn review_nputop_retry_after_npu0_clears_overlap_still_waits() {
        let mut regs = [0u32; 512];
        regs[0x570 / 4] = 1 << 23; // NPU0 is on; NPUTOP is still off.
        let mut pm = fake_pm(&mut regs);
        let top = PowerDomain(1);
        let npu0 = PowerDomain(2);
        POWER_ON_DELAYS.store(0, core::sync::atomic::Ordering::Relaxed);

        assert!(matches!(pm.power_domain_on(top), Err(PmError::Timeout)));
        assert_eq!(
            POWER_ON_DELAYS.load(core::sync::atomic::Ordering::Relaxed),
            0
        );

        // Hardware eventually acknowledges NPUTOP.  NPU0 is powered by a
        // different caller and, on success, clears the overlapping clock bits.
        pm.reg.write_u32(0x570, (1 << 22) | (1 << 23));
        pm.power_domain_on(npu0).unwrap();
        assert_eq!(pm.reg.read_u32(0x140) & 0x18, 0);
        assert_eq!(
            POWER_ON_DELAYS.load(core::sync::atomic::Ordering::Relaxed),
            0
        );

        pm.power_domain_on(top).unwrap();
        assert_eq!(
            POWER_ON_DELAYS.load(core::sync::atomic::Ordering::Relaxed),
            1,
            "retried NPUTOP power-on skipped its 15 us settling delay"
        );
        assert_eq!(pm.reg.read_u32(0x140) & 0x18, 0);
        pm.power_domain_on(top).unwrap();
        assert_eq!(
            POWER_ON_DELAYS.load(core::sync::atomic::Ordering::Relaxed),
            1
        );
    }
}
