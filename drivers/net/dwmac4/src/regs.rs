use core::{
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use mmio_api::MmioRaw;

/// Minimum MMIO aperture required by DWMAC4 core, MTL, and DMA channel 0 registers.
pub const DWMAC4_MIN_MMIO_SIZE: usize = 0x2000;

// ---- MAC registers ----
pub const GMAC_CONFIG: usize = 0x0000;
pub const GMAC_PACKET_FILTER: usize = 0x0008;
pub const GMAC_RX_FLOW_CTRL: usize = 0x0090;
pub const GMAC_TX_FLOW_CTRL_Q0: usize = 0x0070;
pub const GMAC_RXQ_CTRL0: usize = 0x00a0;
pub const GMAC_RXQ_CTRL1: usize = 0x00a4;
pub const GMAC_INT_STATUS: usize = 0x00b0;
pub const GMAC_INT_EN: usize = 0x00b4;
pub const GMAC_PMT: usize = 0x00c0;
pub const GMAC4_LPI_CTRL_STATUS: usize = 0x00d0;
pub const GMAC4_MAC_ONEUS_TIC_COUNTER: usize = 0x00dc;
pub const GMAC_PHYIF_CONTROL_STATUS: usize = 0x00f8;
pub const GMAC_VERSION: usize = 0x0110;
pub const GMAC_DEBUG: usize = 0x0114;
pub const GMAC_HW_FEATURE0: usize = 0x011c;
pub const GMAC_HW_FEATURE1: usize = 0x0120;
pub const GMAC_HW_FEATURE2: usize = 0x0124;
pub const GMAC_MDIO_ADDR: usize = 0x0200;
pub const GMAC_MDIO_DATA: usize = 0x0204;
pub const GMAC_ADDR0_HIGH: usize = 0x0300;
pub const GMAC_ADDR0_LOW: usize = 0x0304;

// ---- MMC registers (DWMAC4 base 0x700) ----
pub const MMC_RX_INTR_MASK: usize = 0x070c;
pub const MMC_TX_INTR_MASK: usize = 0x0710;
pub const MMC_RX_IPC_INTR_MASK: usize = 0x0800;

// ---- MTL registers ----
pub const MTL_OPERATION_MODE: usize = 0x0c00;
pub const MTL_INT_STATUS: usize = 0x0c20;
pub const MTL_RXQ_DMA_MAP0: usize = 0x0c30;
pub const MTL_CHAN0_TX_OP_MODE: usize = 0x0d00;
pub const MTL_CHAN0_INT_CTRL: usize = 0x0d2c;
pub const MTL_CHAN0_RX_OP_MODE: usize = 0x0d30;

// ---- DMA global & channel 0 registers ----
pub const DMA_BUS_MODE: usize = 0x1000;
pub const DMA_SYS_BUS_MODE: usize = 0x1004;
pub const DMA_STATUS: usize = 0x1008;
pub const DMA_DEBUG_STATUS0: usize = 0x100c;
pub const DMA_CHAN0_CONTROL: usize = 0x1100;
pub const DMA_CHAN0_TX_CONTROL: usize = 0x1104;
pub const DMA_CHAN0_RX_CONTROL: usize = 0x1108;
pub const DMA_CHAN0_TX_BASE_ADDR_HI: usize = 0x1110;
pub const DMA_CHAN0_TX_BASE_ADDR: usize = 0x1114;
pub const DMA_CHAN0_RX_BASE_ADDR_HI: usize = 0x1118;
pub const DMA_CHAN0_RX_BASE_ADDR: usize = 0x111c;
pub const DMA_CHAN0_TX_END_ADDR: usize = 0x1120;
pub const DMA_CHAN0_RX_END_ADDR: usize = 0x1128;
pub const DMA_CHAN0_TX_RING_LEN: usize = 0x112c;
pub const DMA_CHAN0_RX_RING_LEN: usize = 0x1130;
pub const DMA_CHAN0_INTR_ENA: usize = 0x1134;
pub const DMA_CHAN0_RX_WATCHDOG: usize = 0x1138;
pub const DMA_CHAN0_CUR_TX_DESC: usize = 0x1144;
pub const DMA_CHAN0_CUR_RX_DESC: usize = 0x114c;
pub const DMA_CHAN0_STATUS: usize = 0x1160;

// ---- GMAC_CONFIG bits ----
pub const GMAC_CONFIG_RE: u32 = 1 << 0;
pub const GMAC_CONFIG_TE: u32 = 1 << 1;
pub const GMAC_CONFIG_DCRS: u32 = 1 << 9;
pub const GMAC_CONFIG_DM: u32 = 1 << 13;
pub const GMAC_CONFIG_FES: u32 = 1 << 14;
pub const GMAC_CONFIG_PS: u32 = 1 << 15;
pub const GMAC_CONFIG_JE: u32 = 1 << 16;
pub const GMAC_CONFIG_JD: u32 = 1 << 17;
pub const GMAC_CONFIG_BE: u32 = 1 << 18;
pub const GMAC_CORE_INIT: u32 =
    GMAC_CONFIG_JD | GMAC_CONFIG_PS | GMAC_CONFIG_BE | GMAC_CONFIG_DCRS | GMAC_CONFIG_JE;

// ---- GMAC_PACKET_FILTER bits ----
pub const GMAC_PACKET_FILTER_PR: u32 = 1 << 0;
pub const GMAC_PACKET_FILTER_PM: u32 = 1 << 4;
pub const GMAC_PACKET_FILTER_RA: u32 = 1 << 31;

// ---- GMAC_RXQ_CTRL0 / CTRL1 ----
pub const GMAC_RX_DCB_QUEUE0_ENABLE: u32 = 1 << 1;
pub const GMAC_RXQCTRL_MCBCQEN: u32 = 1 << 20;

// ---- GMAC_INT_STATUS / GMAC_INT_EN ----
pub const GMAC_INT_RGSMIIS: u32 = 1 << 0;
pub const GMAC_INT_PCS_LINK: u32 = 1 << 1;
pub const GMAC_INT_PCS_ANE: u32 = 1 << 2;
pub const GMAC_INT_PMT: u32 = 1 << 4;
pub const GMAC_INT_LPI: u32 = 1 << 5;
pub const GMAC_INT_TSI: u32 = 1 << 12;

// ---- GMAC_PHYIF_CONTROL_STATUS ----
pub const GMAC_PHYIF_CTRLSTATUS_LNKSTS: u32 = 1 << 19;

// ---- GMAC_HW_FEATURE0 ----
pub const GMAC_HW_FEAT_TXCOSEL: u32 = 1 << 14;

// ---- GMAC_HW_FEATURE1 ----
pub const GMAC_HW_ADDR64_SHIFT: u32 = 14;
pub const GMAC_HW_ADDR64_MASK: u32 = 0x3 << GMAC_HW_ADDR64_SHIFT;
pub const GMAC_HW_TXFIFOSIZE_SHIFT: u32 = 6;
pub const GMAC_HW_TXFIFOSIZE_MASK: u32 = 0x1f << GMAC_HW_TXFIFOSIZE_SHIFT;
pub const GMAC_HW_RXFIFOSIZE_MASK: u32 = 0x1f;

// ---- GMAC_ADDR0_HIGH ----
pub const GMAC_HI_REG_AE: u32 = 1 << 31;

// ---- MTL_CHAN0_TX_OP_MODE / RX_OP_MODE ----
pub const MTL_OP_MODE_TSF: u32 = 1 << 1;
pub const MTL_OP_MODE_TXQEN: u32 = 1 << 3;
pub const MTL_OP_MODE_TQS_SHIFT: u32 = 16;
pub const MTL_OP_MODE_TQS_MASK: u32 = 0x1ff << MTL_OP_MODE_TQS_SHIFT;

pub const MTL_OP_MODE_RSF: u32 = 1 << 5;
pub const MTL_OP_MODE_DIS_TCP_EF: u32 = 1 << 6;
pub const MTL_OP_MODE_RQS_SHIFT: u32 = 20;
pub const MTL_OP_MODE_RQS_MASK: u32 = 0x3ff << MTL_OP_MODE_RQS_SHIFT;
pub const MTL_RX_OVERFLOW_INT: u32 = 1 << 16;

// ---- DMA_BUS_MODE / DMA_SYS_BUS_MODE / DMA_STATUS ----
pub const DMA_BUS_MODE_SFT_RESET: u32 = 1 << 0;
pub const DMA_SYS_BUS_FB: u32 = 1 << 0;
pub const DMA_SYS_BUS_EAME: u32 = 1 << 11;
pub const DMA_SYS_BUS_AAL: u32 = 1 << 12;
pub const DMA_SYS_BUS_MB: u32 = 1 << 14;
pub const DMA_AXI_RD_OSR_LMT_SHIFT: u32 = 16;
pub const DMA_AXI_RD_OSR_LMT_MASK: u32 = 0xf << DMA_AXI_RD_OSR_LMT_SHIFT;
pub const DMA_AXI_WR_OSR_LMT_SHIFT: u32 = 24;
pub const DMA_AXI_WR_OSR_LMT_MASK: u32 = 0xf << DMA_AXI_WR_OSR_LMT_SHIFT;
pub const DMA_AXI_BLEN_MASK: u32 = 0x7f << 1;

pub const DMA_STATUS_CHAN0: u32 = 1 << 0;
pub const DMA_STATUS_MTL: u32 = 1 << 16;
pub const DMA_STATUS_MAC: u32 = 1 << 17;

pub const DMA_DEBUG_STATUS0_AXWHSTS: u32 = 1 << 0;
pub const DMA_DEBUG_STATUS0_AXRHSTS: u32 = 1 << 1;
pub const DMA_DEBUG_STATUS0_RPS0_MASK: u32 = 0xf << 8;
pub const DMA_DEBUG_STATUS0_TPS0_MASK: u32 = 0xf << 12;
pub const DMA_DEBUG_STATUS0_CH0_ACTIVE_MASK: u32 = DMA_DEBUG_STATUS0_AXWHSTS
    | DMA_DEBUG_STATUS0_AXRHSTS
    | DMA_DEBUG_STATUS0_RPS0_MASK
    | DMA_DEBUG_STATUS0_TPS0_MASK;

// ---- DMA_CHAN0 control/status ----
pub const DMA_CHAN_CTRL_PBLX8: u32 = 1 << 16;
pub const DMA_CONTROL_ST: u32 = 1 << 0;
pub const DMA_CONTROL_OSP: u32 = 1 << 4;
pub const DMA_CHAN_TX_CTRL_TXPBL_SHIFT: u32 = 16;

pub const DMA_CONTROL_SR: u32 = 1 << 0;
pub const DMA_RBSZ_SHIFT: u32 = 1;
pub const DMA_RBSZ_MASK: u32 = 0x3fff << DMA_RBSZ_SHIFT;
pub const DMA_CHAN_RX_CTRL_RXPBL_SHIFT: u32 = 16;

// ---- DMA_CHAN0_RX_WATCHDOG ----
pub const DMA_CHAN_RX_WATCHDOG_RWT_MASK: u32 = 0xff;
pub const DMA_CHAN_RX_WATCHDOG_CLK_DIV: u64 = 256;

// DWMAC 4.10a+ / 4.20a interrupt bits
pub const DMA_CHAN_INTR_ENA_TIE: u32 = 1 << 0;
pub const DMA_CHAN_INTR_ENA_RIE: u32 = 1 << 6;
pub const DMA_CHAN_INTR_ENA_RBU: u32 = 1 << 7;
pub const DMA_CHAN_INTR_ENA_RPS: u32 = 1 << 8;
pub const DMA_CHAN_INTR_ENA_FBE: u32 = 1 << 12;
pub const DMA_CHAN_INTR_ENA_AIE_4_10: u32 = 1 << 14;
pub const DMA_CHAN_INTR_ENA_NIE_4_10: u32 = 1 << 15;
pub const DMA_CHAN_INTR_DEFAULT_4_10: u32 = DMA_CHAN_INTR_ENA_NIE_4_10
    | DMA_CHAN_INTR_ENA_AIE_4_10
    | DMA_CHAN_INTR_ENA_RIE
    | DMA_CHAN_INTR_ENA_TIE
    | DMA_CHAN_INTR_ENA_RBU
    | DMA_CHAN_INTR_ENA_RPS
    | DMA_CHAN_INTR_ENA_FBE;

pub const DMA_CHAN_STATUS_TI: u32 = 1 << 0;
pub const DMA_CHAN_STATUS_TPS: u32 = 1 << 1;
pub const DMA_CHAN_STATUS_TBU: u32 = 1 << 2;
pub const DMA_CHAN_STATUS_RI: u32 = 1 << 6;
pub const DMA_CHAN_STATUS_RBU: u32 = 1 << 7;
pub const DMA_CHAN_STATUS_RPS: u32 = 1 << 8;
pub const DMA_CHAN_STATUS_RWT: u32 = 1 << 9;
pub const DMA_CHAN_STATUS_ETI: u32 = 1 << 10;
pub const DMA_CHAN_STATUS_ERI: u32 = 1 << 11;
pub const DMA_CHAN_STATUS_FBE: u32 = 1 << 12;
pub const DMA_CHAN_STATUS_AIS: u32 = 1 << 14;
pub const DMA_CHAN_STATUS_NIS: u32 = 1 << 15;

pub const DMA_CHAN_STATUS_TX_MASK: u32 = DMA_CHAN_STATUS_TI | DMA_CHAN_STATUS_TBU;
pub const DMA_CHAN_STATUS_RX_MASK: u32 = DMA_CHAN_STATUS_RI | DMA_CHAN_STATUS_RBU;
pub const DMA_CHAN_STATUS_ERR_MASK: u32 =
    DMA_CHAN_STATUS_FBE | DMA_CHAN_STATUS_TPS | DMA_CHAN_STATUS_RPS;
pub const DMA_CHAN_STATUS_CLEAR_MASK: u32 = DMA_CHAN_STATUS_NIS
    | DMA_CHAN_STATUS_AIS
    | DMA_CHAN_STATUS_FBE
    | DMA_CHAN_STATUS_ERI
    | DMA_CHAN_STATUS_ETI
    | DMA_CHAN_STATUS_RWT
    | DMA_CHAN_STATUS_RPS
    | DMA_CHAN_STATUS_RBU
    | DMA_CHAN_STATUS_RI
    | DMA_CHAN_STATUS_TBU
    | DMA_CHAN_STATUS_TPS
    | DMA_CHAN_STATUS_TI;

/// Lightweight volatile register handle backed by an owned `Arc<Mmio>` in the endpoints.
#[derive(Clone, Copy)]
pub struct Regs {
    base: NonNull<u8>,
    size: usize,
}

unsafe impl Send for Regs {}
unsafe impl Sync for Regs {}

impl Regs {
    pub fn from_raw(raw: &MmioRaw) -> Self {
        Self {
            base: raw.as_nonnull_ptr(),
            size: raw.size(),
        }
    }

    pub fn read(self, offset: usize) -> u32 {
        assert!(offset + size_of::<u32>() <= self.size);
        // SAFETY: `base` is derived from a valid mapped `Mmio` kept alive by the owning endpoints,
        // `offset` is bounds-checked, and all register offsets are 4-byte aligned.
        unsafe { self.base.add(offset).cast::<u32>().read_volatile() }
    }

    pub fn write(self, offset: usize, value: u32) {
        assert!(offset + size_of::<u32>() <= self.size);
        // SAFETY: same MMIO validity, bounds, and alignment guarantees as `read`.
        unsafe { self.base.add(offset).cast::<u32>().write_volatile(value) };
    }

    pub fn read_mac_address(self) -> [u8; 6] {
        let hi = self.read(GMAC_ADDR0_HIGH);
        let lo = self.read(GMAC_ADDR0_LOW);
        [
            (lo & 0xff) as u8,
            ((lo >> 8) & 0xff) as u8,
            ((lo >> 16) & 0xff) as u8,
            ((lo >> 24) & 0xff) as u8,
            (hi & 0xff) as u8,
            ((hi >> 8) & 0xff) as u8,
        ]
    }

    pub fn write_mac_address(self, mac: [u8; 6]) {
        let hi = GMAC_HI_REG_AE | u32::from(mac[4]) | (u32::from(mac[5]) << 8);
        let lo = u32::from(mac[0])
            | (u32::from(mac[1]) << 8)
            | (u32::from(mac[2]) << 16)
            | (u32::from(mac[3]) << 24);
        self.write(GMAC_ADDR0_HIGH, hi);
        self.write(GMAC_ADDR0_LOW, lo);
    }

    pub fn enable_dma_irq(self, intr_ena_mask: u32) {
        self.write(DMA_CHAN0_INTR_ENA, intr_ena_mask);
    }

    pub fn disable_dma_irq(self) {
        self.write(DMA_CHAN0_INTR_ENA, 0);
    }

    pub fn enable_all_irqs(self, intr_ena_mask: u32) {
        self.write(GMAC_INT_EN, GMAC_INT_RGSMIIS);
        self.enable_dma_irq(intr_ena_mask);
    }

    pub fn disable_mac_and_dma_irqs(self) {
        self.disable_dma_irq();
        self.write(GMAC_INT_EN, 0);
    }

    pub fn disable_mtl_irq(self) {
        // Clear MTL channel 0 interrupt enable bits without touching W1C status bits.
        self.write(MTL_CHAN0_INT_CTRL, 0);
    }

    pub fn disable_all_irqs(self) {
        self.disable_mac_and_dma_irqs();
        self.disable_mtl_irq();
    }

    pub fn commit(self) {
        let _ = self.read(DMA_CHAN0_INTR_ENA);
        let _ = self.read(GMAC_INT_EN);
    }
}

pub fn irq_mask_for_version(version: u32) -> u32 {
    let snps_ver = version & 0xff;
    if snps_ver >= 0x41 {
        DMA_CHAN_INTR_DEFAULT_4_10
    } else {
        // DWMAC 4.00 uses bits 16/15 for NIE/AIE.
        (1 << 16)
            | (1 << 15)
            | DMA_CHAN_INTR_ENA_RIE
            | DMA_CHAN_INTR_ENA_TIE
            | DMA_CHAN_INTR_ENA_RBU
            | DMA_CHAN_INTR_ENA_RPS
            | DMA_CHAN_INTR_ENA_FBE
    }
}

/// Convert a receive interrupt watchdog timeout in microseconds to DWMAC4 `RWT` ticks
/// (256-cycle units with `RWTU = 0`, matching Linux `stmmac_usec2riwt`).
///
/// Returns `0` when disabled (`usec == 0` or `clk_hz == 0`), otherwise clamps to `1..=255`
/// so a non-zero microsecond target never silently disables the hardware watchdog.
pub fn usec_to_riwt(usec: u32, clk_hz: u32) -> u8 {
    if usec == 0 || clk_hz == 0 {
        return 0;
    }
    let ticks = u64::from(usec).saturating_mul(u64::from(clk_hz))
        / (DMA_CHAN_RX_WATCHDOG_CLK_DIV * 1_000_000);
    ticks.clamp(1, u64::from(DMA_CHAN_RX_WATCHDOG_RWT_MASK)) as u8
}

/// Shared interrupt/link/MAC state touched atomically or under lock by task endpoints.
pub struct SharedIrqMask {
    pub irq_ena_val: u32,
    pub link_up: AtomicBool,
    pub irq_masked: AtomicBool,
    pub rx_started: AtomicBool,
    pub rx_reclaim_idx: AtomicUsize,
}

impl SharedIrqMask {
    pub fn new(irq_ena_val: u32, initial_link_up: bool) -> Self {
        Self {
            irq_ena_val,
            link_up: AtomicBool::new(initial_link_up),
            irq_masked: AtomicBool::new(true),
            rx_started: AtomicBool::new(false),
            rx_reclaim_idx: AtomicUsize::new(0),
        }
    }

    pub fn is_masked(&self) -> bool {
        self.irq_masked.load(Ordering::Acquire)
    }
}
