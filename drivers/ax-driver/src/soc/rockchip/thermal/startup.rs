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

//! Guarded one-shot RK3576 TSADC startup with 120 C CRU hardware shutdown.
//!
//! This sequence follows the shared RK3588/RK3576 TSADC v8/v4
//! initialization order from Linux `rockchip_thermal.c` and upstream
//! RK3588 `sensors.rs`, while retaining user/auto/interrupt/route conflict
//! checks, full pre/post-enable state verification (including period,
//! debounce and shutdown thresholds), and latched fault isolation on
//! readback failure.

use super::{AUTO_CON, AUTO_SRC_CON, AUTO_STATUS, ZONE_TYPES};

const USER_CON: usize = 0x00;
const LT_EN: usize = 0x10;
const HT_INT_EN: usize = 0x14;
const SHUT_GPIO_EN: usize = 0x18;
pub(super) const SHUT_CRU_EN: usize = 0x1c;
const LT_INT_EN: usize = 0x20;
const INT_PD: usize = 0x24;
const EOC_SHUT_PD: usize = 0x28;
pub(super) const COMP_SHUT0: usize = 0x10c;
const INT_DEBOUNCE: usize = 0x14c;
const SHUT_DEBOUNCE: usize = 0x150;
const PERIOD: usize = 0x154;
const PERIOD_HT: usize = 0x158;

pub(super) const CHANNELS: u32 = (1 << ZONE_TYPES.len()) - 1;
const CYCLES: u32 = 5000; // 2.5 ms at 2 MHz.
const DEBOUNCE_COUNT: u32 = 4;
// Linear interpolation of the shared RK3588/RK3576 table maps 120 C to 389.
pub(super) const TSHUT_CODE: u32 = 389;
const POLARITY: u32 = 1 << 8;
// TRM v1.2 p.875-876: bits [1:0] are latched last_tshut_{cru,gpio} history
// (W1C). They are tolerated without clearing; bits [31:2] must be zero.
const LAST_TSHUT_MASK: u32 = 0x3;
const AUTO_STATUS_ACTIVE: u32 = 1 << 2;
const USER_BUSY_BIT: u32 = 1 << 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Observe,
    Active,
    UserConflict,
    AutoConflict,
    Inverted,
    PolarityConflict,
    InterruptOrShutdown,
    UnknownSource,
    Started,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct State {
    user: u32,
    control: u32,
    status: u32,
    sources: u32,
    low: u32,
    low_irq: u32,
    high_irq: u32,
    gpio: u32,
    cru: u32,
    pending: u32,
    eoc_shut: u32,
    comp_shut: [u32; ZONE_TYPES.len()],
    int_debounce: u32,
    shut_debounce: u32,
    period: u32,
    period_ht: u32,
}

impl State {
    pub(super) fn read(read: &impl Fn(usize) -> u32) -> Self {
        // Ignore write-only high-half masks. Never acknowledge pending bits.
        let low = |offset| read(offset) & 0xffff;
        Self {
            user: low(USER_CON),
            control: low(AUTO_CON),
            status: read(AUTO_STATUS),
            sources: low(AUTO_SRC_CON),
            low: low(LT_EN),
            low_irq: low(LT_INT_EN),
            high_irq: low(HT_INT_EN),
            gpio: low(SHUT_GPIO_EN),
            cru: low(SHUT_CRU_EN),
            pending: read(INT_PD),
            eoc_shut: read(EOC_SHUT_PD),
            comp_shut: core::array::from_fn(|i| read(COMP_SHUT0 + 4 * i)),
            int_debounce: read(INT_DEBOUNCE),
            shut_debounce: read(SHUT_DEBOUNCE),
            period: read(PERIOD),
            period_ht: read(PERIOD_HT),
        }
    }

    // Return the actual register that changed, including asynchronous
    // interference across timing, debounce, shutdown thresholds, and routes.
    fn mismatch(&self, expected: &Self) -> Option<(usize, u32)> {
        for (offset, actual, wanted) in [
            (USER_CON, self.user, expected.user),
            (AUTO_CON, self.control, expected.control),
            (AUTO_STATUS, self.status, expected.status),
            (AUTO_SRC_CON, self.sources, expected.sources),
            (LT_EN, self.low, expected.low),
            (LT_INT_EN, self.low_irq, expected.low_irq),
            (HT_INT_EN, self.high_irq, expected.high_irq),
            (SHUT_GPIO_EN, self.gpio, expected.gpio),
            (SHUT_CRU_EN, self.cru, expected.cru),
            (INT_PD, self.pending, expected.pending),
            (EOC_SHUT_PD, self.eoc_shut, expected.eoc_shut),
        ] {
            if actual != wanted {
                return Some((offset, actual));
            }
        }
        for i in 0..ZONE_TYPES.len() {
            if self.comp_shut[i] != expected.comp_shut[i] {
                return Some((COMP_SHUT0 + 4 * i, self.comp_shut[i]));
            }
        }
        for (offset, actual, wanted) in [
            (INT_DEBOUNCE, self.int_debounce, expected.int_debounce),
            (SHUT_DEBOUNCE, self.shut_debounce, expected.shut_debounce),
            (PERIOD, self.period, expected.period),
            (PERIOD_HT, self.period_ht, expected.period_ht),
        ] {
            if actual != wanted {
                return Some((offset, actual));
            }
        }
        None
    }

    fn conflict(&self) -> Option<Outcome> {
        if self.control & 1 != 0 {
            return Some(Outcome::Active);
        }
        // Reject any user configuration, including ADC busy, a start
        // request, EOC, manual start, power or a selected input.
        if self.user != 0 {
            return Some(Outcome::UserConflict);
        }
        // Reject auto conversion in progress (bit 2), high-temperature warning
        // (bit 3) and any reserved bit. Tolerate latched last_tshut history
        // (bits [1:0]) without clearing W1C bits.
        if self.status & !LAST_TSHUT_MASK != 0 {
            return Some(Outcome::AutoConflict);
        }
        if self.control & 2 != 0 {
            return Some(Outcome::Inverted);
        }
        // Board DTB requests low-active shutdown; never flip polarity here.
        if self.control & POLARITY != 0 {
            return Some(Outcome::PolarityConflict);
        }
        if self.control != 0
            || self.low
                | self.low_irq
                | self.high_irq
                | self.gpio
                | self.cru
                | self.pending
                | self.eoc_shut
                != 0
        {
            return Some(Outcome::InterruptOrShutdown);
        }
        (self.sources & !CHANNELS != 0).then_some(Outcome::UnknownSource)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Fault {
    pub offset: usize,
    pub observed: u32,
    pub state: State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Report {
    pub before: State,
    pub after: State,
    pub outcome: Outcome,
}

/// Held under the controller lock. A failed write is terminal for this
/// kernel instance, even if the bus driver retries an unpopulated node.
pub(super) struct Startup {
    fault: Option<Fault>,
}

impl Startup {
    pub const fn new() -> Self {
        Self { fault: None }
    }

    pub fn run(
        &mut self,
        permitted: bool,
        read: impl Fn(usize) -> u32,
        mut write: impl FnMut(usize, u32),
    ) -> Result<Report, Fault> {
        if let Some(fault) = self.fault {
            return Err(fault);
        }
        let before = State::read(&read);
        if let Some(reason) = before.conflict() {
            return Ok(Report {
                before,
                after: before,
                outcome: reason,
            });
        }
        if !permitted {
            return Ok(Report {
                before,
                after: before,
                outcome: Outcome::Observe,
            });
        }

        let mut fail = |offset, observed| {
            let fault = Fault {
                offset,
                observed,
                state: State::read(&read),
            };
            self.fault = Some(fault);
            Err(fault)
        };

        // 1. Timing and debounce registers (rk_tsadcv8_initialize).
        for (offset, value) in [
            (PERIOD, CYCLES),
            (PERIOD_HT, CYCLES),
            (INT_DEBOUNCE, DEBOUNCE_COUNT),
            (SHUT_DEBOUNCE, DEBOUNCE_COUNT),
        ] {
            write(offset, value);
            let actual = read(offset);
            if actual != value {
                return fail(offset, actual);
            }
        }

        // 2. Per-channel 120 C shutdown thresholds before routing/sources.
        for channel in 0..ZONE_TYPES.len() {
            let offset = COMP_SHUT0 + 4 * channel;
            write(offset, TSHUT_CODE);
            let actual = read(offset);
            if actual != TSHUT_CODE {
                return fail(offset, actual);
            }
        }

        // 3. Route hardware shutdown to CRU reset for all 6 channels.
        write(SHUT_CRU_EN, (CHANNELS << 16) | CHANNELS);
        let cru_actual = read(SHUT_CRU_EN) & 0xffff;
        if cru_actual != CHANNELS {
            return fail(SHUT_CRU_EN, cru_actual);
        }

        // 4. Enable any missing auto-mode sensor sources.
        let missing = CHANNELS & !before.sources;
        if missing != 0 {
            write(AUTO_SRC_CON, (missing << 16) | missing);
        }

        // 5. Full snapshot re-check BEFORE committing AUTO_EN.
        let expected_pre = State {
            sources: CHANNELS,
            cru: CHANNELS,
            comp_shut: [TSHUT_CODE; ZONE_TYPES.len()],
            int_debounce: DEBOUNCE_COUNT,
            shut_debounce: DEBOUNCE_COUNT,
            period: CYCLES,
            period_ht: CYCLES,
            ..before
        };
        if let Some((offset, value)) = State::read(&read).mismatch(&expected_pre) {
            return fail(offset, value);
        }

        // 6. Commit point: enable auto conversion while preserving polarity.
        write(AUTO_CON, (1 << 16) | 1);

        // 7. Full snapshot re-check AFTER committing AUTO_EN.
        // Only the conversion-in-progress indicators may rise by themselves;
        // last_tshut history bits in `before.status` must remain unchanged.
        let after = State::read(&read);
        let expected_post = State {
            control: before.control | 1,
            status: before.status | (after.status & AUTO_STATUS_ACTIVE),
            user: after.user & USER_BUSY_BIT,
            ..expected_pre
        };
        if let Some((offset, value)) = after.mismatch(&expected_post) {
            return fail(offset, value);
        }

        Ok(Report {
            before,
            after,
            outcome: Outcome::Started,
        })
    }
}

#[cfg(test)]
mod tests {
    use core::cell::Cell;

    use super::*;

    fn apply_write(regs: &[Cell<u32>], offset: usize, value: u32) {
        let next = if matches!(offset, AUTO_CON | AUTO_SRC_CON | SHUT_CRU_EN) {
            let cur = regs[offset / 4].get();
            (cur & !(value >> 16)) | (value & (value >> 16))
        } else {
            value
        };
        regs[offset / 4].set(next);
    }

    #[test]
    fn thermal_startup_programs_protection_and_checks_every_write() {
        let expected: [(usize, u32); 13] = [
            (PERIOD, CYCLES),
            (PERIOD_HT, CYCLES),
            (INT_DEBOUNCE, DEBOUNCE_COUNT),
            (SHUT_DEBOUNCE, DEBOUNCE_COUNT),
            (COMP_SHUT0, TSHUT_CODE),
            (COMP_SHUT0 + 4, TSHUT_CODE),
            (COMP_SHUT0 + 8, TSHUT_CODE),
            (COMP_SHUT0 + 12, TSHUT_CODE),
            (COMP_SHUT0 + 16, TSHUT_CODE),
            (COMP_SHUT0 + 20, TSHUT_CODE),
            (SHUT_CRU_EN, (CHANNELS << 16) | CHANNELS),
            (AUTO_SRC_CON, 0x003e_003e),
            (AUTO_CON, 0x0001_0001),
        ];
        for fail in [None]
            .into_iter()
            .chain(expected.iter().map(|(r, _)| Some(*r)))
        {
            let regs = [const { Cell::new(0_u32) }; 0x160 / 4];
            // Reproduce the real board cold-boot state: last_tshut history=0x3.
            regs[AUTO_STATUS / 4].set(0x3);
            regs[AUTO_SRC_CON / 4].set(1);
            let read = |r: usize| regs[r / 4].get();
            let mut writes = alloc::vec::Vec::new();
            let mut startup = Startup::new();
            let result = startup.run(true, read, |r, v| {
                writes.push((r, v));
                if Some(r) != fail {
                    apply_write(&regs, r, v);
                    if r == AUTO_CON {
                        // Hardware sets auto_status while keeping history bits.
                        regs[AUTO_STATUS / 4].set(0x7);
                    }
                }
            });
            if let Some(offset) = fail {
                let fault = result.unwrap_err();
                assert_eq!(fault.offset, offset);
                assert_eq!(fault.state, State::read(&read));
                let retry =
                    startup.run(true, |_| panic!("retry read"), |_, _| panic!("retry write"));
                assert_eq!(retry, Err(fault));
                let last = expected.iter().position(|(r, _)| *r == offset).unwrap();
                assert_eq!(writes, expected[..=last]);
                assert_eq!(read(AUTO_CON), 0);
                assert_eq!(read(AUTO_STATUS), 0x3);
            } else {
                let report = result.unwrap();
                assert_eq!(report.outcome, Outcome::Started);
                assert_eq!(writes, expected);
                assert_eq!(read(AUTO_CON), 1);
                assert_eq!(read(AUTO_SRC_CON), CHANNELS);
                assert_eq!(read(SHUT_CRU_EN), CHANNELS);
                assert_eq!(read(AUTO_STATUS), 0x7);
                for ch in 0..ZONE_TYPES.len() {
                    assert_eq!(read(COMP_SHUT0 + 4 * ch), TSHUT_CODE);
                }
            }
        }
    }

    #[test]
    fn thermal_startup_catches_period_debounce_and_tshut_drift_before_and_after_enable() {
        // Catch timing/debounce/threshold/route drift before AUTO_EN is committed.
        let pre_cases = [
            (PERIOD_HT, PERIOD, 1u32),
            (SHUT_DEBOUNCE, INT_DEBOUNCE, 1u32),
            (COMP_SHUT0, SHUT_DEBOUNCE, 2u32),
            (AUTO_SRC_CON, COMP_SHUT0 + 16, 500u32),
            (AUTO_SRC_CON, LT_INT_EN, 1u32),
            (AUTO_SRC_CON, AUTO_SRC_CON, 0x40u32),
            (AUTO_SRC_CON, SHUT_CRU_EN, 0x1fu32),
        ];
        for (trigger, victim, bad_val) in pre_cases {
            let regs = [const { Cell::new(0_u32) }; 0x160 / 4];
            regs[AUTO_STATUS / 4].set(0x3);
            let read = |r: usize| regs[r / 4].get();
            let mut startup = Startup::new();
            let err = startup
                .run(true, read, |r, v| {
                    apply_write(&regs, r, v);
                    if r == trigger {
                        regs[victim / 4].set(bad_val);
                    }
                })
                .unwrap_err();
            assert_eq!(err.offset, victim);
            assert_eq!(read(AUTO_CON), 0, "AUTO_EN must not be set after pre drift");
            assert_eq!(
                startup.run(true, |_| panic!("retry read"), |_, _| panic!("retry write")),
                Err(err)
            );
        }

        // Post-enable drift: ht_wram asserted or last_tshut cleared unexpectedly.
        for (victim, bad_val) in [
            (AUTO_STATUS, 0x8u32),
            (AUTO_STATUS, 0x4u32),
            (PERIOD, 1u32),
            (AUTO_CON, 0x101u32),
        ] {
            let regs = [const { Cell::new(0_u32) }; 0x160 / 4];
            regs[AUTO_STATUS / 4].set(0x3);
            let read = |r: usize| regs[r / 4].get();
            let mut startup = Startup::new();
            let err = startup
                .run(true, read, |r, v| {
                    apply_write(&regs, r, v);
                    if r == AUTO_CON {
                        regs[victim / 4].set(bad_val);
                    }
                })
                .unwrap_err();
            assert_eq!(err.offset, victim);
            assert_eq!(
                startup.run(true, |_| panic!("retry read"), |_, _| panic!("retry write")),
                Err(err)
            );
        }
    }

    #[test]
    fn thermal_observe_never_writes() {
        for status in [0u32, 1, 2, 3] {
            for sources in [0u32, 1, CHANNELS] {
                let read = |r| match r {
                    AUTO_STATUS => status,
                    AUTO_SRC_CON => sources,
                    _ => 0,
                };
                let report = Startup::new()
                    .run(false, read, |_, _| panic!("unexpected write"))
                    .unwrap();
                assert_eq!(report.outcome, Outcome::Observe);
                assert_eq!(report.before, report.after);
            }
        }
    }

    #[test]
    fn thermal_conflicting_snapshot_is_never_written() {
        let cases = [
            (USER_CON, 0x1b0, Outcome::UserConflict),
            (USER_CON, 0x40, Outcome::UserConflict),
            (USER_CON, 1 << 8, Outcome::UserConflict),
            (USER_CON, 1 << 7, Outcome::UserConflict),
            (USER_CON, 1 << 5, Outcome::UserConflict),
            (USER_CON, 1 << 4, Outcome::UserConflict),
            (AUTO_STATUS, 4, Outcome::AutoConflict),
            (AUTO_STATUS, 8, Outcome::AutoConflict),
            (AUTO_STATUS, 1 << 4, Outcome::AutoConflict),
            (AUTO_CON, 1, Outcome::Active),
            (AUTO_CON, 2, Outcome::Inverted),
            (AUTO_CON, POLARITY, Outcome::PolarityConflict),
            (AUTO_CON, 4, Outcome::InterruptOrShutdown),
            (LT_EN, 1, Outcome::InterruptOrShutdown),
            (LT_INT_EN, 1, Outcome::InterruptOrShutdown),
            (LT_INT_EN, 2, Outcome::InterruptOrShutdown),
            (HT_INT_EN, 4, Outcome::InterruptOrShutdown),
            (SHUT_GPIO_EN, 1, Outcome::InterruptOrShutdown),
            (SHUT_CRU_EN, 32, Outcome::InterruptOrShutdown),
            (INT_PD, 1, Outcome::InterruptOrShutdown),
            (EOC_SHUT_PD, 1 << 17, Outcome::InterruptOrShutdown),
            (AUTO_SRC_CON, 0x40, Outcome::UnknownSource),
        ];
        for (offset, value, expected) in cases {
            let read = |r| {
                if r == offset {
                    value
                } else if offset == LT_INT_EN && value == 1 && r == LT_EN {
                    1
                } else {
                    0
                }
            };
            let report = Startup::new()
                .run(true, read, |_, _| panic!("write on conflict"))
                .unwrap();
            assert_eq!(
                report.outcome, expected,
                "offset={offset:#x} value={value:#x}"
            );
        }

        // Pure last_tshut history bits (0x0..=0x3) must be tolerated without clearing.
        for status in 0u32..=LAST_TSHUT_MASK {
            let regs = [const { Cell::new(0_u32) }; 0x160 / 4];
            regs[AUTO_STATUS / 4].set(status);
            let read = |r: usize| regs[r / 4].get();
            let report = Startup::new()
                .run(true, read, |r, v| apply_write(&regs, r, v))
                .unwrap();
            assert_eq!(report.outcome, Outcome::Started);
            assert_eq!(report.after.status, status);
        }
    }
}
