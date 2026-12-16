// Copyright 2026 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! RK3576 TSADC monitor with guarded startup and 120 C CRU shutdown.
//!
//! This driver never writes CRU registers, resets the converter, or reads OTP
//! trim. On ROCK 4D with matching DTB shutdown policy and a clean idle snapshot
//! (tolerating latched `last_tshut` history bits without clearing W1C flags),
//! it configures sampling period/debounce, 120 C CRU shutdown thresholds,
//! shutdown routing, all 6 sources, and `AUTO_EN` using full pre/post-enable
//! verification. Temperatures are nominal values without per-die OTP trim.

mod startup;

use ax_sync::RawSpinLock;
use log::{info, warn};
use mmio_api::MmioRaw;
use rdrive::probe::OnProbeError;

use crate::register::ProbeFdt;

// Fixed RK3576 register windows. Do not read from a different address just
// because a device tree node supplied the expected compatible string.
const CRU_BASE: u64 = 0x2720_0000;
const TSADC_BASE: u64 = 0x2ae7_0000;
const CRU_SIZE: usize = 0x1000;
const TSADC_SIZE: usize = 0x400;

// Linux clk-rk3576.c and rst-rk3576.c: CLK_TSADC and PCLK_TSADC use
// the same two bit positions in CLKGATE_CON13 and SOFTRST_CON13.
const BUS_GATE: usize = 0x800 + 11 * 4;
const GATE: usize = 0x800 + 13 * 4;
const RESET: usize = 0xa00 + 13 * 4;
const TSADC_BITS: u32 = (1 << 8) | (1 << 9);
const CLOCK_SELECT: usize = 0x300 + 59 * 4;
const AUTO_CON: usize = 0x04;
const AUTO_STATUS: usize = 0x08;
const AUTO_SRC_CON: usize = 0x0c;
const DATA0: usize = 0x2c;
const POLARITY_BIT: u32 = 1 << 8;

/// Channel order from the RK3576 thermal binding and ROCK 4D device tree.
pub const ZONE_TYPES: [&str; 6] = [
    "soc-thermal",
    "bigcore-thermal",
    "little-core-thermal",
    "ddr-thermal",
    "npu-thermal",
    "gpu-thermal",
];

/// Reasons a nominal temperature cannot be reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorError {
    Unavailable,
    InvalidChannel,
    ClockGated,
    InReset,
    UnexpectedRate,
    SamplingDisabled,
    Unprotected,
    InvalidReading,
}

struct Controller {
    cru: MmioRaw,
    tsadc: MmioRaw,
}

// One permanent on-chip controller. Publish the two mappings together; no
// register values are cached and no allocation occurs under the lock.
struct Monitor {
    controller: Option<Controller>,
    startup: startup::Startup,
}

static MONITOR: RawSpinLock<Monitor> = RawSpinLock::new(Monitor {
    controller: None,
    startup: startup::Startup::new(),
});

crate::model_register!(
    name: "RK3576 thermal monitor",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["rockchip,rk3576-tsadc"],
        on_probe: probe_tsadc
    }],
);

/// True once the RK3576 register windows have been validated and mapped.
/// Each temperature read independently checks the current sampling state.
pub fn is_present() -> bool {
    MONITOR.lock().controller.is_some()
}

/// Read the current nominal temperature in milli-degrees Celsius.
pub fn temperature_mc(channel: usize) -> Result<i32, SensorError> {
    let guard = MONITOR.lock();
    let controller = guard.controller.as_ref().ok_or(SensorError::Unavailable)?;
    sample(
        channel,
        |offset| controller.cru.read(offset),
        |offset| controller.tsadc.read(offset),
    )
}

fn sample(
    channel: usize,
    cru: impl Fn(usize) -> u32,
    tsadc: impl Fn(usize) -> u32,
) -> Result<i32, SensorError> {
    if channel >= ZONE_TYPES.len() {
        return Err(SensorError::InvalidChannel);
    }
    check_access(cru)?;
    // Never substitute another channel or return a previously cached value.
    // Match upstream RK3588 and Linux: do not require AUTO_STATUS[2] on each
    // read, since it can briefly drop between 2.5 ms conversion cycles.
    let auto_con = tsadc(AUTO_CON) & 0xffff;
    let sources = tsadc(AUTO_SRC_CON) & 0xffff;
    if auto_con & 3 != 1 || sources & !startup::CHANNELS != 0 || sources & (1 << channel) == 0 {
        return Err(SensorError::SamplingDisabled);
    }
    if auto_con & POLARITY_BIT != 0 {
        return Err(SensorError::Unprotected);
    }
    let cru_en = tsadc(startup::SHUT_CRU_EN) & 0xffff;
    let shut_code = tsadc(startup::COMP_SHUT0 + 4 * channel);
    if cru_en & (1 << channel) == 0 || !(215..=startup::TSHUT_CODE).contains(&shut_code) {
        return Err(SensorError::Unprotected);
    }
    let raw = tsadc(DATA0 + 4 * channel);
    // The TRM describes DATA[9:0], but the BSP conversion uses nine bits.
    // Do not turn e.g. 0x31d into an apparently valid 25 C reading.
    if raw > 0x1ff {
        return Err(SensorError::InvalidReading);
    }
    code_to_millidegrees(raw).ok_or(SensorError::InvalidReading)
}

fn check_access(cru: impl Fn(usize) -> u32) -> Result<(), SensorError> {
    // Checking the bus and both functional gates must precede any TSADC
    // access. Reading an unclocked peripheral can stall the bus.
    if cru(BUS_GATE) & (1 << 1) != 0 || cru(GATE) & TSADC_BITS != 0 {
        return Err(SensorError::ClockGated);
    }
    if cru(RESET) & TSADC_BITS != 0 {
        return Err(SensorError::InReset);
    }
    // ROCK 4D supplies a 24 MHz oscillator and requests a 2 MHz ADC clock.
    if cru(CLOCK_SELECT) & 0xff != 11 {
        return Err(SensorError::UnexpectedRate);
    }
    Ok(())
}

fn rock4d_init_permitted(
    root_compat: Option<&str>,
    assigned_clocks_ok: bool,
    assigned_rates_ok: bool,
    tshut_temp: Option<u32>,
    tshut_mode: Option<u32>,
    tshut_polarity: Option<u32>,
) -> bool {
    root_compat == Some("radxa,rock-4d")
        && assigned_clocks_ok
        && assigned_rates_ok
        && (tshut_temp, tshut_mode, tshut_polarity) == (Some(120_000), Some(0), Some(0))
}

pub(super) fn code_to_millidegrees(code: u32) -> Option<i32> {
    // Linux uses rk3588_code_table on both RK3576 and RK3588. Reject
    // sentinel values, including values outside the characterized -40..125 C.
    const POINTS: [(u32, i32); 4] = [(215, -40_000), (285, 25_000), (350, 85_000), (395, 125_000)];
    let code = code & 0x1ff;
    for pair in POINTS.windows(2) {
        let (low_code, low_temp) = pair[0];
        let (high_code, high_temp) = pair[1];
        if (low_code..=high_code).contains(&code) {
            return Some(
                low_temp
                    + ((code - low_code) as i32 * (high_temp - low_temp))
                        / (high_code - low_code) as i32,
            );
        }
    }
    None
}

fn probe_tsadc(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let (info, _) = probe.into_parts();
    let fdt = rdrive::fdt_ref().ok_or_else(|| OnProbeError::other("RK3576 TSADC missing FDT"))?;
    let cru = fdt
        .find_compatible(&["rockchip,rk3576-cru"])
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other("RK3576 TSADC missing CRU"))?;
    let provider = cru
        .as_node()
        .phandle()
        .ok_or_else(|| OnProbeError::other("RK3576 CRU missing phandle"))?;
    let clocks = info.clocks()?;
    let resets = info.resets()?;
    // ROCK 4D uses the Rockchip BSP 6.1 CRU binding. Mainline clock
    // numbers differ, so reject an unrecognized binding explicitly.
    if clocks.len() != 2
        || resets.len() != 2
        || !clocks
            .iter()
            .zip([134, 133])
            .all(|(r, id)| r.phandle == provider && r.cells == 1 && r.select() == Some(id))
        || !resets
            .iter()
            .zip([217, 216])
            .all(|(r, id)| r.phandle == provider && r.cells == 1 && r.select() == Some(id))
    {
        return Err(OnProbeError::other(
            "RK3576 TSADC unexpected clock/reset providers",
        ));
    }
    let valid_cru = cru
        .regs()
        .into_iter()
        .next()
        .is_some_and(|reg| reg.address == CRU_BASE && reg.size.unwrap_or(0) >= CRU_SIZE as u64);
    let valid_adc =
        info.node.regs().into_iter().next().is_some_and(|reg| {
            reg.address == TSADC_BASE && reg.size.unwrap_or(0) >= TSADC_SIZE as u64
        });
    if !valid_cru || !valid_adc {
        return Err(OnProbeError::other(
            "invalid RK3576 TSADC or CRU register window",
        ));
    }
    let node = info.node.as_node();
    let root_compat = fdt
        .get_by_path("/")
        .and_then(|root| root.as_node().compatibles().next());
    let assigned_clocks_ok = node
        .get_property("assigned-clocks")
        .is_some_and(|p| p.get_u32_iter().eq([provider.raw(), 134]));
    let assigned_rates_ok = node
        .get_property("assigned-clock-rates")
        .is_some_and(|p| p.get_u32_iter().eq([2_000_000]));
    let tshut_temp = node
        .get_property("rockchip,hw-tshut-temp")
        .and_then(|p| p.get_u32());
    let tshut_mode = node
        .get_property("rockchip,hw-tshut-mode")
        .and_then(|p| p.get_u32());
    let tshut_polarity = node
        .get_property("rockchip,hw-tshut-polarity")
        .and_then(|p| p.get_u32());
    let permitted = rock4d_init_permitted(
        root_compat,
        assigned_clocks_ok,
        assigned_rates_ok,
        tshut_temp,
        tshut_mode,
        tshut_polarity,
    );
    let controller = Controller {
        cru: axklib::mmio::ioremap_raw((CRU_BASE as usize).into(), CRU_SIZE)
            .map_err(|_| OnProbeError::other("RK3576 thermal CRU mapping failed"))?,
        tsadc: axklib::mmio::ioremap_raw((TSADC_BASE as usize).into(), TSADC_SIZE)
            .map_err(|_| OnProbeError::other("RK3576 TSADC mapping failed"))?,
    };
    // Serialize the bounded MMIO sequence and publication. Never wait
    // for conversion or log while holding the register lock.
    let report = {
        let mut guard = MONITOR.lock();
        if guard.controller.is_some() {
            drop(guard);
            return Err(OnProbeError::other("duplicate RK3576 TSADC"));
        }
        if let Err(error) = check_access(|offset| controller.cru.read(offset)) {
            drop(guard);
            return Err(OnProbeError::other(alloc::format!(
                "RK3576 TSADC inaccessible: {error:?}"
            )));
        }
        let read = |offset| controller.tsadc.read::<u32>(offset);
        let write = |offset, value| controller.tsadc.write(offset, value);
        let report = match guard.startup.run(permitted, read, write) {
            Ok(report) => report,
            Err(fault) => {
                drop(guard);
                return Err(OnProbeError::other(alloc::format!(
                    "RK3576 TSADC startup fault (latched): {fault:x?}"
                )));
            }
        };
        guard.controller = Some(controller);
        report
    };

    let mut ready_ms = None;
    if report.outcome == startup::Outcome::Started {
        for waited_ms in 0..=50 {
            if (0..ZONE_TYPES.len()).all(|ch| temperature_mc(ch).is_ok()) {
                ready_ms = Some(waited_ms);
                break;
            }
            axklib::time::busy_wait(core::time::Duration::from_millis(1));
        }
    }
    let (after_wait_status, raw) = {
        let guard = MONITOR.lock();
        let ctrl = guard.controller.as_ref().expect("published above");
        let status = ctrl.tsadc.read::<u32>(AUTO_STATUS);
        let raw: [u32; ZONE_TYPES.len()] =
            core::array::from_fn(|i| ctrl.tsadc.read::<u32>(DATA0 + 4 * i));
        (status, raw)
    };
    info!("RK3576 TSADC: guarded init, 120 C CRU tshut, no OTP trim");
    info!(
        "RK3576 TSADC permitted={permitted} outcome={:?}",
        report.outcome
    );
    info!("RK3576 TSADC before={:x?}", report.before);
    info!("RK3576 TSADC after={:x?}", report.after);
    if report.outcome == startup::Outcome::Started {
        match ready_ms {
            Some(ms) => info!("RK3576 TSADC ready in {ms} ms, status={after_wait_status:#x}"),
            None => {
                warn!("RK3576 TSADC wait timeout after 50 ms, status={after_wait_status:#x}")
            }
        }
    }
    info!("RK3576 TSADC raw (hex)={raw:x?}");
    for (channel, name) in ZONE_TYPES.iter().enumerate() {
        match temperature_mc(channel) {
            Ok(mc) => info!("RK3576 TSADC {name}: {mc} mC"),
            Err(error) => warn!("RK3576 TSADC {name}: {error:?}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thermal_rejects_inaccessible_hardware_before_peripheral_reads() {
        for (offset, bits, expected) in [
            (BUS_GATE, 2, SensorError::ClockGated),
            (GATE, 1 << 8, SensorError::ClockGated),
            (GATE, 1 << 9, SensorError::ClockGated),
            (RESET, 1 << 9, SensorError::InReset),
            (CLOCK_SELECT, 0, SensorError::UnexpectedRate),
        ] {
            let result = sample(
                4,
                |reg| if reg == offset { bits } else { 0 },
                |_| panic!("read with an inaccessible TSADC"),
            );
            assert_eq!(result, Err(expected));
        }
    }

    #[test]
    fn thermal_samples_only_the_requested_live_channel() {
        let cru = |reg| if reg == CLOCK_SELECT { 11 } else { 0 };
        let mut adc = [0_u32; TSADC_SIZE / 4];
        adc[AUTO_CON / 4] = 1;
        adc[AUTO_SRC_CON / 4] = 0x3f;
        adc[startup::SHUT_CRU_EN / 4] = 0x3f;
        for ch in 0..ZONE_TYPES.len() {
            adc[startup::COMP_SHUT0 / 4 + ch] = startup::TSHUT_CODE;
        }
        adc[DATA0 / 4..DATA0 / 4 + 6].copy_from_slice(&[215, 285, 299, 350, 395, 0]);
        for status in [0, 3, 7] {
            adc[AUTO_STATUS / 4] = status;
            for (id, mc) in [-40_000, 25_000, 37_923, 85_000, 125_000]
                .into_iter()
                .enumerate()
            {
                assert_eq!(sample(id, cru, |reg| adc[reg / 4]), Ok(mc));
            }
        }
        assert_eq!(ZONE_TYPES[4], "npu-thermal");
        for code in [0, 214, 396, 511, 0x31d, 0x1000_011d] {
            adc[DATA0 / 4 + 4] = code;
            assert_eq!(
                sample(4, cru, |reg| adc[reg / 4]),
                Err(SensorError::InvalidReading)
            );
        }
        adc[DATA0 / 4 + 4] = 285;
        // Missing CRU route, out-of-range threshold, or inverted polarity.
        adc[startup::SHUT_CRU_EN / 4] = 0x2f;
        assert_eq!(
            sample(4, cru, |reg| adc[reg / 4]),
            Err(SensorError::Unprotected)
        );
        adc[startup::SHUT_CRU_EN / 4] = 0x3f;
        for bad_shut in [0, 214, 390, 511] {
            adc[startup::COMP_SHUT0 / 4 + 4] = bad_shut;
            assert_eq!(
                sample(4, cru, |reg| adc[reg / 4]),
                Err(SensorError::Unprotected)
            );
        }
        adc[startup::COMP_SHUT0 / 4 + 4] = startup::TSHUT_CODE;
        adc[AUTO_CON / 4] = 1 | POLARITY_BIT;
        assert_eq!(
            sample(4, cru, |reg| adc[reg / 4]),
            Err(SensorError::Unprotected)
        );
        // Sampling disabled or unknown sources.
        for (control, sources) in [(1, 1), (0, 0x3f), (3, 0x3f), (1, 0x7f)] {
            adc[AUTO_CON / 4] = control;
            adc[AUTO_SRC_CON / 4] = sources;
            assert_eq!(
                sample(4, cru, |reg| adc[reg / 4]),
                Err(SensorError::SamplingDisabled)
            );
        }
        assert_eq!(
            sample(6, cru, |_| unreachable!()),
            Err(SensorError::InvalidChannel)
        );
    }

    #[test]
    fn thermal_init_permission_requires_matching_board_and_dt_policy() {
        assert!(rock4d_init_permitted(
            Some("radxa,rock-4d"),
            true,
            true,
            Some(120_000),
            Some(0),
            Some(0),
        ));
        assert!(!rock4d_init_permitted(
            Some("other,board"),
            true,
            true,
            Some(120_000),
            Some(0),
            Some(0),
        ));
        assert!(!rock4d_init_permitted(
            Some("radxa,rock-4d"),
            false,
            true,
            Some(120_000),
            Some(0),
            Some(0),
        ));
        assert!(!rock4d_init_permitted(
            Some("radxa,rock-4d"),
            true,
            true,
            Some(125_000),
            Some(0),
            Some(0),
        ));
        assert!(!rock4d_init_permitted(
            Some("radxa,rock-4d"),
            true,
            true,
            Some(120_000),
            Some(1),
            Some(0),
        ));
        assert!(!rock4d_init_permitted(
            Some("radxa,rock-4d"),
            true,
            true,
            Some(120_000),
            Some(0),
            Some(1),
        ));
    }
}
