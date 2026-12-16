use crate::{
    ClockError, ClockResult, Mmio, ResetRockchip, RstId,
    clock::{ClkId, ClockOp, ResetOp},
};

mod assignment;

const OSC_HZ: u64 = 24_000_000;
const CPLL_HZ: u64 = 1_000_000_000;
const GPLL_HZ: u64 = 1_188_000_000;

const CLKSEL_CON_OFFSET: u32 = 0x0300;
const CLKGATE_CON_OFFSET: u32 = 0x0800;
const SOFTRST_CON_OFFSET: u32 = 0x0a00;

const SECURE_NS_GATE_INDEX: u32 = 0x10000 / 4;
const CLK_GMAC0_125M_SRC: ClkId = ClkId::new(42);
const CLK_GMAC1_125M_SRC: ClkId = ClkId::new(43);
const REFCLKO25M_GMAC0_OUT: ClkId = ClkId::new(49);
const REFCLKO25M_GMAC1_OUT: ClkId = ClkId::new(50);
const CLK_GMAC0_RMII_CRU: ClkId = ClkId::new(52);
const CLK_GMAC1_RMII_CRU: ClkId = ClkId::new(53);
const PCLK_I2C1: ClkId = ClkId::new(110);
const CLK_I2C1: ClkId = ClkId::new(122);
// ROCK 4D BSP binding. CLK_TSADC is sourced directly from xin24m.
const CLK_TSADC: ClkId = ClkId::new(134);
const PCLK_NPUTOP_ROOT: ClkId = ClkId::new(239);
const PCLK_OTPC_NS: ClkId = ClkId::new(545);
const CLK_OTPC_NS: ClkId = ClkId::new(548);

const ACLK_RKNN0: ClkId = ClkId::new(235);
const ACLK_RKNN1: ClkId = ClkId::new(236);
const HCLK_RKNN_ROOT: ClkId = ClkId::new(237);
const CLK_RKNN_DSU0: ClkId = ClkId::new(238);
const ACLK_RKNN_CBUF: ClkId = ClkId::new(246);
const HCLK_RKNN_CBUF: ClkId = ClkId::new(250);
const HCLK_SDGMAC_ROOT: ClkId = ClkId::new(290);
const ACLK_SDGMAC_ROOT: ClkId = ClkId::new(291);
const PCLK_SDGMAC_ROOT: ClkId = ClkId::new(292);
const ACLK_GMAC0: ClkId = ClkId::new(293);
const ACLK_GMAC1: ClkId = ClkId::new(294);
const PCLK_GMAC0: ClkId = ClkId::new(295);
const PCLK_GMAC1: ClkId = ClkId::new(296);
const CLK_GMAC1_PTP_REF: ClkId = ClkId::new(299);
const CLK_GMAC0_PTP_REF: ClkId = ClkId::new(300);
const CLK_GMAC1_PTP_REF_SRC: ClkId = ClkId::new(301);
const CLK_GMAC0_PTP_REF_SRC: ClkId = ClkId::new(302);
const CCLK_SRC_SDMMC0: ClkId = ClkId::new(303);
const HCLK_SDMMC0: ClkId = ClkId::new(304);

const SDGMAC_GATE_INDEX: u32 = 42;
const ACLK_SDGMAC_ROOT_GATE: (u32, u32) = (SDGMAC_GATE_INDEX, 1 << 1);
const PCLK_SDGMAC_ROOT_GATE: (u32, u32) = (SDGMAC_GATE_INDEX, 1 << 2);
const CLK_GMAC1_PTP_REF_SRC_GATE: (u32, u32) = (SDGMAC_GATE_INDEX, 1 << 15);
const CLK_GMAC0_PTP_REF_SRC_GATE: (u32, u32) = (43, 1 << 0);
const CLK_CPLL_DIV20_GATE: (u32, u32) = (0, 1 << 0);

const SDMMC_CLKSEL_INDEX: u32 = 105;
const SDMMC_MUX_SHIFT: u32 = 13;
const SDMMC_MUX_MASK: u32 = 0x3 << SDMMC_MUX_SHIFT;
const SDMMC_DIV_SHIFT: u32 = 7;
const SDMMC_DIV_MASK: u32 = 0x3f << SDMMC_DIV_SHIFT;
const SDMMC_GATE_INDEX: u32 = 43;
const CCLK_SDMMC_GATE: u32 = 1 << 1;
const HCLK_SDMMC_GATE: u32 = 1 << 2;

// ROCK 4D assigns the RKNN DSU clock to 198 MHz at boot, using GPLL / 6.
const RKNN_CLKSEL_INDEX: u32 = 86;
const RKNN_DSU0_FIXED_HZ: u64 = 198_000_000;
const RKNN_DSU0_MUX_SHIFT: u32 = 7;
const RKNN_DSU0_DIV_SHIFT: u32 = 2;
const RKNN_DSU0_SELECT_MASK: u32 = (0x3 << RKNN_DSU0_MUX_SHIFT) | (0x1f << RKNN_DSU0_DIV_SHIFT);
const RKNN_DSU0_GATE: (u32, u32) = (31, 1 << 5);
const RKNN_HCLK_ROOT_GATE: (u32, u32) = (31, 1 << 4);

// USB3 OTG0 (usb@23000000) & U2PHY0
const ACLK_USB3OTG0: ClkId = ClkId::new(331);
const CLK_REF_USB3OTG0: ClkId = ClkId::new(332);
const CLK_SUSPEND_USB3OTG0: ClkId = ClkId::new(333);
const ACLK_MMU2: ClkId = ClkId::new(334);
const ACLK_SLV_MMU2: ClkId = ClkId::new(335);

// USB3 OTG1 / Host (usb@23400000) & U2PHY1 & CombPHY1
const ACLK_USB3OTG1: ClkId = ClkId::new(267);
const CLK_REF_USB3OTG1: ClkId = ClkId::new(268);
const CLK_SUSPEND_USB3OTG1: ClkId = ClkId::new(269);
const ACLK_MMU1: ClkId = ClkId::new(272);
const ACLK_SLV_MMU1: ClkId = ClkId::new(273);
const PCLK_PCIE1: ClkId = ClkId::new(275);
const PCLK_PCIE2_COMBOPHY1: ClkId = ClkId::new(317);
const CLK_REF_PCIE1_PHY: ClkId = ClkId::new(321);

// USBDP PHY & USB2PHY GRF & PHY REF SRC
const PCLK_USBDPPHY: ClkId = ClkId::new(475);
const CLK_USBDP_COMBO_PHY_IMMORTAL: ClkId = ClkId::new(477);
const PCLK_PMUPHY_ROOT: ClkId = ClkId::new(500);
const CLK_PHY_REF_SRC: ClkId = ClkId::new(539);

const PHP_GATE_BASE_INDEX: u32 = 0x8000 / 4;
const PMU_GATE_BASE_INDEX: u32 = 0x20000 / 4;

#[derive(Clone, Copy)]
struct ClockParent {
    selector: u32,
    rate_hz: u64,
}

const CLOCK_PARENTS: [ClockParent; 3] = [
    ClockParent {
        selector: 0,
        rate_hz: GPLL_HZ,
    },
    ClockParent {
        selector: 1,
        rate_hz: CPLL_HZ,
    },
    ClockParent {
        selector: 2,
        rate_hz: OSC_HZ,
    },
];

#[derive(Clone, Copy)]
struct RateConfig {
    parent: ClockParent,
    divider: u32,
    rate_hz: u64,
}

#[derive(Clone)]
pub struct Cru {
    base: usize,
    reset: ResetRockchip,
}

impl Cru {
    pub fn new(base: Mmio, _sys_grf: Mmio) -> Self {
        let base = base.as_ptr() as usize;
        Self {
            base,
            reset: ResetRockchip::new(base + SOFTRST_CON_OFFSET as usize, 524_408),
        }
    }

    fn gate(id: ClkId) -> Option<(u32, u32)> {
        match id {
            CLK_GMAC0_125M_SRC => Some((3, 1 << 6)),
            CLK_GMAC1_125M_SRC => Some((3, 1 << 7)),
            REFCLKO25M_GMAC0_OUT => Some((5, 1 << 10)),
            REFCLKO25M_GMAC1_OUT => Some((5, 1 << 11)),
            CLK_GMAC0_RMII_CRU => Some((5, 1 << 13)),
            CLK_GMAC1_RMII_CRU => Some((5, 1 << 14)),
            PCLK_I2C1 => Some((12, 1 << 0)),
            CLK_I2C1 => Some((12, 1 << 12)),
            PCLK_NPUTOP_ROOT => Some((31, 1 << 8)),
            HCLK_SDGMAC_ROOT => Some((SDGMAC_GATE_INDEX, 1 << 0)),
            ACLK_SDGMAC_ROOT => Some(ACLK_SDGMAC_ROOT_GATE),
            PCLK_SDGMAC_ROOT => Some(PCLK_SDGMAC_ROOT_GATE),
            ACLK_GMAC0 => Some((SDGMAC_GATE_INDEX, 1 << 7)),
            ACLK_GMAC1 => Some((SDGMAC_GATE_INDEX, 1 << 8)),
            PCLK_GMAC0 => Some((SDGMAC_GATE_INDEX, 1 << 9)),
            PCLK_GMAC1 => Some((SDGMAC_GATE_INDEX, 1 << 10)),
            CLK_GMAC1_PTP_REF => Some((SDGMAC_GATE_INDEX, 1 << 13)),
            CLK_GMAC0_PTP_REF => Some((SDGMAC_GATE_INDEX, 1 << 14)),
            CLK_GMAC1_PTP_REF_SRC => Some(CLK_GMAC1_PTP_REF_SRC_GATE),
            CLK_GMAC0_PTP_REF_SRC => Some(CLK_GMAC0_PTP_REF_SRC_GATE),
            PCLK_OTPC_NS => Some((SECURE_NS_GATE_INDEX, 1 << 8)),
            CLK_OTPC_NS => Some((SECURE_NS_GATE_INDEX, 1 << 9)),
            CCLK_SRC_SDMMC0 => Some((SDMMC_GATE_INDEX, CCLK_SDMMC_GATE)),
            HCLK_SDMMC0 => Some((SDMMC_GATE_INDEX, HCLK_SDMMC_GATE)),
            ACLK_RKNN0 => Some((28, 1 << 9)),
            ACLK_RKNN1 => Some((29, 1 << 0)),
            HCLK_RKNN_ROOT => Some(RKNN_HCLK_ROOT_GATE),
            CLK_RKNN_DSU0 => Some(RKNN_DSU0_GATE),
            ACLK_RKNN_CBUF => Some((32, 1 << 0)),
            HCLK_RKNN_CBUF => Some((32, 1 << 12)),
            // USB3 OTG0 & U2PHY0
            ACLK_USB3OTG0 => Some((47, 1 << 5)),
            CLK_REF_USB3OTG0 => Some((47, 1 << 6)),
            CLK_SUSPEND_USB3OTG0 => Some((47, 1 << 7)),
            ACLK_MMU2 => Some((47, 1 << 12)),
            ACLK_SLV_MMU2 => Some((47, 1 << 13)),

            // USB3 OTG1 (Host) & U2PHY1 & CombPHY1
            ACLK_USB3OTG1 => Some((35, 1 << 3)),
            CLK_REF_USB3OTG1 => Some((35, 1 << 4)),
            CLK_SUSPEND_USB3OTG1 => Some((35, 1 << 5)),
            ACLK_MMU1 => Some((35, 1 << 14)),
            ACLK_SLV_MMU1 => Some((36, 1 << 0)),
            PCLK_PCIE1 => Some((36, 1 << 7)),
            PCLK_PCIE2_COMBOPHY1 => Some((PHP_GATE_BASE_INDEX, 1 << 7)),
            CLK_REF_PCIE1_PHY => Some((PHP_GATE_BASE_INDEX + 1, 1 << 8)),

            // USBDP PHY & USB2PHY GRF
            PCLK_USBDPPHY => Some((PMU_GATE_BASE_INDEX, 1 << 12)),
            CLK_USBDP_COMBO_PHY_IMMORTAL => Some((PMU_GATE_BASE_INDEX, 1 << 15)),
            PCLK_PMUPHY_ROOT => Some((PMU_GATE_BASE_INDEX + 5, 1 << 0)),
            _ => None,
        }
    }

    fn clk_enable(&mut self, id: ClkId) -> ClockResult<()> {
        if id == CLK_PHY_REF_SRC {
            return Ok(());
        }
        let (index, mask) = Self::gate(id).ok_or_else(|| ClockError::unsupported(id))?;
        // The NPU and SDGMAC blocks use shared parent clocks. Leave them on when
        // an individual child gate is disabled so sibling consumers keep running.
        let parent = match id {
            ACLK_RKNN0 | ACLK_RKNN1 | ACLK_RKNN_CBUF => Some(RKNN_DSU0_GATE),
            HCLK_RKNN_CBUF => Some(RKNN_HCLK_ROOT_GATE),
            ACLK_GMAC0 | ACLK_GMAC1 => Some(ACLK_SDGMAC_ROOT_GATE),
            PCLK_GMAC0 | PCLK_GMAC1 => Some(PCLK_SDGMAC_ROOT_GATE),
            CLK_GMAC0_RMII_CRU | CLK_GMAC1_RMII_CRU => Some(CLK_CPLL_DIV20_GATE),
            CLK_GMAC0_PTP_REF => Some(CLK_GMAC0_PTP_REF_SRC_GATE),
            CLK_GMAC1_PTP_REF => Some(CLK_GMAC1_PTP_REF_SRC_GATE),
            _ => None,
        };
        if let Some((parent_index, parent_mask)) = parent {
            self.write_mask(clkgate_con(parent_index), parent_mask, 0);
        }
        self.write_mask(clkgate_con(index), mask, 0);
        Ok(())
    }

    fn clk_disable(&mut self, id: ClkId) -> ClockResult<()> {
        if id == CLK_PHY_REF_SRC {
            return Ok(());
        }
        let (index, mask) = Self::gate(id).ok_or_else(|| ClockError::unsupported(id))?;
        self.write_mask(clkgate_con(index), mask, mask);
        Ok(())
    }

    fn clk_is_enabled(&self, id: ClkId) -> ClockResult<bool> {
        if id == CLK_PHY_REF_SRC {
            return Ok(true);
        }
        let (index, mask) = Self::gate(id).ok_or_else(|| ClockError::unsupported(id))?;
        Ok(self.read(clkgate_con(index)) & mask == 0)
    }

    fn clk_get_rate(&self, id: ClkId) -> ClockResult<u64> {
        if id == CLK_TSADC {
            let divider = (self.read(clksel_con(59)) & 0xff) + 1;
            return Ok(OSC_HZ / u64::from(divider));
        }
        if id == CLK_I2C1 {
            let mux = (self.read(clksel_con(57)) & 3) as usize;
            return Ok([GPLL_HZ / 6, CPLL_HZ / 10, CPLL_HZ / 20, OSC_HZ][mux]);
        }
        if id == CLK_GMAC0_125M_SRC {
            let div = ((self.read(clksel_con(30)) >> 10) & 0x1f) + 1;
            return Ok(CPLL_HZ / u64::from(div));
        }
        if id == CLK_GMAC1_125M_SRC {
            let div = (self.read(clksel_con(31)) & 0x1f) + 1;
            return Ok(CPLL_HZ / u64::from(div));
        }
        if matches!(id, REFCLKO25M_GMAC0_OUT | REFCLKO25M_GMAC1_OUT) {
            let shift = if id == REFCLKO25M_GMAC1_OUT { 8 } else { 0 };
            let value = self.read(clksel_con(36)) >> shift;
            let parent_hz = if (value >> 7) & 1 == 0 {
                GPLL_HZ
            } else {
                CPLL_HZ
            };
            let div = (value & 0x7f) + 1;
            return Ok(parent_hz / u64::from(div));
        }
        if matches!(id, CLK_GMAC0_RMII_CRU | CLK_GMAC1_RMII_CRU) {
            let value = self.read(clksel_con(0));
            let parent_hz = if (value >> 5) & 1 == 0 {
                GPLL_HZ
            } else {
                CPLL_HZ
            };
            let div = (value & 0x1f) + 1;
            return Ok(parent_hz / u64::from(div));
        }
        if matches!(id, PCLK_SDGMAC_ROOT | PCLK_GMAC0 | PCLK_GMAC1) {
            let mux = ((self.read(clksel_con(103)) >> 8) & 0x3) as usize;
            return Ok([CPLL_HZ / 10, CPLL_HZ / 20, OSC_HZ, OSC_HZ][mux]);
        }
        if matches!(id, CLK_GMAC0_PTP_REF | CLK_GMAC0_PTP_REF_SRC) {
            let value = self.read(clksel_con(105));
            let parent_hz = match (value >> 5) & 0x3 {
                0 => GPLL_HZ,
                1 => CPLL_HZ,
                selector => return Err(ClockError::invalid_clock_source(id, selector)),
            };
            let div = (value & 0x1f) + 1;
            return Ok(parent_hz / u64::from(div));
        }
        if matches!(id, CLK_GMAC1_PTP_REF | CLK_GMAC1_PTP_REF_SRC) {
            let value = self.read(clksel_con(104));
            let parent_hz = match (value >> 13) & 0x3 {
                0 => GPLL_HZ,
                1 => CPLL_HZ,
                selector => return Err(ClockError::invalid_clock_source(id, selector)),
            };
            let div = ((value >> 8) & 0x1f) + 1;
            return Ok(parent_hz / u64::from(div));
        }
        if id == CLK_RKNN_DSU0 {
            let value = self.read(clksel_con(RKNN_CLKSEL_INDEX));
            let selector = (value >> RKNN_DSU0_MUX_SHIFT) & 0x3;
            let parent_hz = match selector {
                0 => GPLL_HZ,
                1 => CPLL_HZ,
                _ => return Err(ClockError::invalid_clock_source(id, selector)),
            };
            let divider = ((value >> RKNN_DSU0_DIV_SHIFT) & 0x1f) + 1;
            return Ok(parent_hz / u64::from(divider));
        }
        if id != CCLK_SRC_SDMMC0 {
            return Err(ClockError::unsupported(id));
        }
        let value = self.read(clksel_con(SDMMC_CLKSEL_INDEX));
        let selector = (value & SDMMC_MUX_MASK) >> SDMMC_MUX_SHIFT;
        let divider = ((value & SDMMC_DIV_MASK) >> SDMMC_DIV_SHIFT) + 1;
        let parent = CLOCK_PARENTS
            .into_iter()
            .find(|parent| parent.selector == selector)
            .ok_or_else(|| ClockError::invalid_clock_source(id, selector))?;
        Ok(parent.rate_hz / u64::from(divider))
    }

    fn clk_set_rate(&mut self, id: ClkId, rate_hz: u64) -> ClockResult<u64> {
        if id == CLK_TSADC {
            // FDT defaults run before the thermal driver can check ownership.
            // Acknowledge an already satisfied request but never retime a
            // potentially active shutdown controller.
            if rate_hz == 2_000_000 && self.clk_get_rate(id)? == rate_hz {
                return Ok(rate_hz);
            }
            return Err(ClockError::invalid_rate(id, rate_hz));
        }
        if matches!(id, CLK_GMAC0_125M_SRC | CLK_GMAC1_125M_SRC) {
            let div = select_cpll_div(rate_hz, 32)
                .ok_or_else(|| ClockError::invalid_rate(id, rate_hz))?;
            if id == CLK_GMAC0_125M_SRC {
                self.write_mask(clksel_con(30), 0x1f << 10, (div - 1) << 10);
            } else {
                self.write_mask(clksel_con(31), 0x1f, div - 1);
            }
            return self.clk_get_rate(id);
        }
        if matches!(id, REFCLKO25M_GMAC0_OUT | REFCLKO25M_GMAC1_OUT) {
            let (mux, div) = select_pll_div(rate_hz, 128)
                .ok_or_else(|| ClockError::invalid_rate(id, rate_hz))?;
            let shift = if id == REFCLKO25M_GMAC1_OUT { 8 } else { 0 };
            self.write_mask(
                clksel_con(36),
                0xff << shift,
                ((mux << 7) | (div - 1)) << shift,
            );
            return self.clk_get_rate(id);
        }
        if id == CLK_RKNN_DSU0 {
            if rate_hz != RKNN_DSU0_FIXED_HZ {
                return Err(ClockError::invalid_rate(id, rate_hz));
            }
            let gpll_divider = (GPLL_HZ / RKNN_DSU0_FIXED_HZ) as u32;
            self.write_mask(
                clksel_con(RKNN_CLKSEL_INDEX),
                RKNN_DSU0_SELECT_MASK,
                (gpll_divider - 1) << RKNN_DSU0_DIV_SHIFT,
            );
            return self.clk_get_rate(id);
        }
        if id != CCLK_SRC_SDMMC0 {
            return Err(ClockError::unsupported(id));
        }
        let config = select_rate(rate_hz).ok_or_else(|| ClockError::invalid_rate(id, rate_hz))?;
        let value =
            (config.parent.selector << SDMMC_MUX_SHIFT) | ((config.divider - 1) << SDMMC_DIV_SHIFT);
        self.write_mask(
            clksel_con(SDMMC_CLKSEL_INDEX),
            SDMMC_MUX_MASK | SDMMC_DIV_MASK,
            value,
        );
        Ok(config.rate_hz)
    }

    fn reg(&self, offset: u32) -> *mut u32 {
        (self.base + offset as usize) as *mut u32
    }

    fn read(&self, offset: u32) -> u32 {
        // SAFETY: `base` comes from the CRU MMIO mapping and every caller uses an
        // aligned register offset within that mapping.
        unsafe { core::ptr::read_volatile(self.reg(offset)) }
    }

    fn write_mask(&mut self, offset: u32, mask: u32, value: u32) {
        // SAFETY: `base` comes from the CRU MMIO mapping and every caller uses an
        // aligned register offset within that mapping. Exclusive `&mut self` access
        // serializes register updates through the provider lock.
        unsafe { core::ptr::write_volatile(self.reg(offset), (mask << 16) | value) }
    }
}

impl ResetOp for Cru {
    fn reset_assert(&mut self, id: RstId) {
        self.reset.reset_assert(id);
    }

    fn reset_deassert(&mut self, id: RstId) {
        self.reset.reset_deassert(id);
    }
}

impl ClockOp for Cru {
    fn clk_enable(&mut self, id: ClkId) -> ClockResult<()> {
        self.clk_enable(id)
    }

    fn clk_disable(&mut self, id: ClkId) -> ClockResult<()> {
        self.clk_disable(id)
    }

    fn clk_is_enabled(&self, id: ClkId) -> ClockResult<bool> {
        self.clk_is_enabled(id)
    }

    fn clk_get_rate(&self, id: ClkId) -> ClockResult<u64> {
        self.clk_get_rate(id)
    }

    fn clk_set_rate(&mut self, id: ClkId, rate_hz: u64) -> ClockResult<u64> {
        self.clk_set_rate(id, rate_hz)
    }
}

fn select_cpll_div(request_hz: u64, max_div: u32) -> Option<u32> {
    if request_hz == 0 {
        return None;
    }
    let mut best_div = None;
    let mut best_rate = 0u64;
    for div in 1..=max_div {
        let rate_hz = CPLL_HZ / u64::from(div);
        if rate_hz <= request_hz && rate_hz > best_rate {
            best_rate = rate_hz;
            best_div = Some(div);
        }
    }
    best_div
}

fn select_pll_div(request_hz: u64, max_div: u32) -> Option<(u32, u32)> {
    if request_hz == 0 {
        return None;
    }
    let mut best = None;
    let mut best_rate = 0u64;
    for (mux, parent_hz) in [(0u32, GPLL_HZ), (1u32, CPLL_HZ)] {
        for div in 1..=max_div {
            let rate_hz = parent_hz / u64::from(div);
            if rate_hz <= request_hz && rate_hz > best_rate {
                best_rate = rate_hz;
                best = Some((mux, div));
            }
        }
    }
    best
}

fn select_rate(request_hz: u64) -> Option<RateConfig> {
    let mut best = None;
    for parent in CLOCK_PARENTS {
        for divider in 1..=64 {
            let rate_hz = parent.rate_hz / u64::from(divider);
            if rate_hz > request_hz {
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|current: &RateConfig| rate_hz > current.rate_hz)
            {
                best = Some(RateConfig {
                    parent,
                    divider,
                    rate_hz,
                });
            }
        }
    }
    best
}

const fn clksel_con(index: u32) -> u32 {
    CLKSEL_CON_OFFSET + index * 4
}

const fn clkgate_con(index: u32) -> u32 {
    CLKGATE_CON_OFFSET + index * 4
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    #[test]
    fn tsadc_accepts_only_the_existing_two_mhz_assignment() {
        let mut regs = vec![0_u32; 0x5_0000 / 4];
        let base = core::ptr::NonNull::new(regs.as_mut_ptr().cast()).unwrap();
        let mut cru = Cru::new(base, base);
        let id = ClkId::new(134);
        let select = (0x300 + 59 * 4) / 4;
        regs[select] = 0xab0b;
        assert_eq!(cru.clk_get_rate(id).unwrap(), 2_000_000);
        assert_eq!(cru.clk_set_rate(id, 2_000_000).unwrap(), 2_000_000);
        assert!(cru.clk_set_rate(id, 1_000_000).is_err());
        assert_eq!(regs[select], 0xab0b);
        regs[select] = 23;
        assert_eq!(cru.clk_get_rate(id).unwrap(), 1_000_000);
        assert!(cru.clk_set_rate(id, 2_000_000).is_err());
        assert_eq!(regs[select], 23);
    }
}
