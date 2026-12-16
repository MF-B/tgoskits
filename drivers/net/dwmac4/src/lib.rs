#![no_std]

extern crate alloc;

use alloc::{boxed::Box, sync::Arc, vec};
use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::RawSpinLock;
use dma_api::DeviceDma;
use log::{info, warn};
use mbarrier::wmb;
use mmio_api::Mmio;
use rdif_eth::{
    NetControlEndpoint, NetDevice, NetDeviceInfo, NetDeviceParts, NetError, NetHardIrqEndpoint,
    NetHardIrqHandler, NetHardIrqResult, NetIrqSnapshot, NetIrqSourceId, NetPollGroupId,
    NetPollGroupParts, NetPollIrqControl, NetQueueId, NetQueuePairParts, NetRearmResult, NetRxMode,
};

pub mod desc;
pub mod mdio;
pub mod phy;
mod queue;
pub mod regs;

use desc::DmaDesc;
use mdio::MdioBus;
use phy::{PhyInfo, PhyLinkState, init_phy, read_link_state};
use queue::{Dwmac4RxQueue, Dwmac4TxQueue};
use regs::{
    DMA_AXI_BLEN_MASK, DMA_AXI_RD_OSR_LMT_MASK, DMA_AXI_RD_OSR_LMT_SHIFT, DMA_AXI_WR_OSR_LMT_MASK,
    DMA_AXI_WR_OSR_LMT_SHIFT, DMA_BUS_MODE, DMA_BUS_MODE_SFT_RESET, DMA_CHAN_CTRL_PBLX8,
    DMA_CHAN_RX_CTRL_RXPBL_SHIFT, DMA_CHAN_TX_CTRL_TXPBL_SHIFT, DMA_CHAN0_CONTROL,
    DMA_CHAN0_RX_BASE_ADDR, DMA_CHAN0_RX_BASE_ADDR_HI, DMA_CHAN0_RX_CONTROL, DMA_CHAN0_RX_END_ADDR,
    DMA_CHAN0_RX_RING_LEN, DMA_CHAN0_STATUS, DMA_CHAN0_TX_BASE_ADDR, DMA_CHAN0_TX_BASE_ADDR_HI,
    DMA_CHAN0_TX_CONTROL, DMA_CHAN0_TX_END_ADDR, DMA_CHAN0_TX_RING_LEN, DMA_CONTROL_OSP,
    DMA_CONTROL_SR, DMA_CONTROL_ST, DMA_DEBUG_STATUS0, DMA_DEBUG_STATUS0_CH0_ACTIVE_MASK,
    DMA_RBSZ_MASK, DMA_RBSZ_SHIFT, DMA_STATUS, DMA_STATUS_CHAN0, DMA_STATUS_MAC, DMA_STATUS_MTL,
    DMA_SYS_BUS_EAME, DMA_SYS_BUS_MB, DMA_SYS_BUS_MODE, DWMAC4_MIN_MMIO_SIZE, GMAC_CONFIG,
    GMAC_CONFIG_DM, GMAC_CONFIG_FES, GMAC_CONFIG_PS, GMAC_CONFIG_RE, GMAC_CONFIG_TE,
    GMAC_CORE_INIT, GMAC_HW_ADDR64_MASK, GMAC_HW_ADDR64_SHIFT, GMAC_HW_FEATURE1,
    GMAC_HW_RXFIFOSIZE_MASK, GMAC_HW_TXFIFOSIZE_MASK, GMAC_HW_TXFIFOSIZE_SHIFT, GMAC_INT_EN,
    GMAC_INT_RGSMIIS, GMAC_INT_STATUS, GMAC_PACKET_FILTER, GMAC_PACKET_FILTER_PM,
    GMAC_PACKET_FILTER_PR, GMAC_PACKET_FILTER_RA, GMAC_PHYIF_CONTROL_STATUS,
    GMAC_PHYIF_CTRLSTATUS_LNKSTS, GMAC_RX_DCB_QUEUE0_ENABLE, GMAC_RXQ_CTRL0, GMAC_RXQ_CTRL1,
    GMAC_RXQCTRL_MCBCQEN, GMAC_VERSION, GMAC4_LPI_CTRL_STATUS, GMAC4_MAC_ONEUS_TIC_COUNTER,
    MMC_RX_INTR_MASK, MMC_RX_IPC_INTR_MASK, MMC_TX_INTR_MASK, MTL_CHAN0_INT_CTRL,
    MTL_CHAN0_RX_OP_MODE, MTL_CHAN0_TX_OP_MODE, MTL_INT_STATUS, MTL_OP_MODE_DIS_TCP_EF,
    MTL_OP_MODE_RQS_MASK, MTL_OP_MODE_RQS_SHIFT, MTL_OP_MODE_RSF, MTL_OP_MODE_TQS_MASK,
    MTL_OP_MODE_TQS_SHIFT, MTL_OP_MODE_TSF, MTL_OP_MODE_TXQEN, MTL_OPERATION_MODE,
    MTL_RX_OVERFLOW_INT, MTL_RXQ_DMA_MAP0, Regs, SharedIrqMask, irq_mask_for_version,
};

pub const DRIVER_NAME: &str = "dwmac4";
const QUEUE_ID0: NetQueueId = NetQueueId::new(0);
const GROUP_ID0: NetPollGroupId = NetPollGroupId::new(0);
const IRQ_SOURCE0: NetIrqSourceId = NetIrqSourceId::new(0);

pub const RING_SIZE: usize = 256;
pub const MAX_PACKET: usize = 2048;
pub const RX_BUF_SIZE: usize = 2048;
pub const DMA_ALIGN: usize = 64;
const ETH_FCS_LEN: usize = 4;

const DMA_RESET_POLL_LIMIT: usize = 200_000;
const DMA_STOP_POLL_LIMIT: usize = 200_000;
const LINK_POLL_INTERVAL_NANOS: u64 = 1_000_000_000;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("DWMAC4 MMIO aperture {0:#x} is smaller than required {DWMAC4_MIN_MMIO_SIZE:#x}")]
    MmioTooSmall(usize),
    #[error("DWMAC4 DMA software reset timed out")]
    ResetTimeout,
    #[error("DWMAC4 MDIO transaction timed out")]
    MdioTimeout,
    #[error("DWMAC4 invalid MAC address")]
    InvalidMacAddress,
    #[error("DWMAC4 DMA allocation error: {0}")]
    Dma(#[from] dma_api::DmaError),
}

pub type Result<T> = core::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhyMode {
    Rgmii,
    RgmiiId,
    RgmiiRxId,
    RgmiiTxId,
    Rmii,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AxiConfig {
    pub wr_osr_lmt: u8,
    pub rd_osr_lmt: u8,
    /// AXI burst length bitmask (`BLEN4 = 1<<1`, `BLEN8 = 1<<2`, `BLEN16 = 1<<3`, etc.).
    pub blen_mask: u32,
    pub mixed_burst: bool,
}

impl Default for AxiConfig {
    fn default() -> Self {
        Self {
            wr_osr_lmt: 4,
            rd_osr_lmt: 8,
            blen_mask: (1 << 2) | (1 << 3) | (1 << 4),
            mixed_burst: true,
        }
    }
}

/// Platform-specific MAC callback invoked when the negotiated link speed changes.
pub trait PlatformMacHook: Send + Sync + 'static {
    fn on_link_change(&self, speed_mbps: u32, full_duplex: bool);
}

#[derive(Clone)]
pub struct Dwmac4Config {
    pub mac_address: [u8; 6],
    pub phy_addr: u8,
    pub phy_mode: PhyMode,
    /// `pclk_mac` CSR clock rate in Hz (used for MDIO clock range).
    pub csr_clk_hz: u32,
    /// `stmmaceth` clock rate in Hz (used for 1 us LPI tick counter).
    pub stmmac_clk_hz: u32,
    pub axi: AxiConfig,
    pub platform_hook: Option<Arc<dyn PlatformMacHook>>,
}

struct RxFilter {
    regs: Regs,
    _mmio: Arc<Mmio>,
    mode: RawSpinLock<NetRxMode>,
}

impl RxFilter {
    fn new(regs: Regs, mmio: Arc<Mmio>) -> Arc<Self> {
        Arc::new(Self {
            regs,
            _mmio: mmio,
            mode: RawSpinLock::new(NetRxMode::Normal),
        })
    }

    fn apply(&self, mode: NetRxMode) {
        let val = match mode {
            // Pass all multicast alongside unicast/broadcast so protocols such as
            // ARP, IPv6/mDNS, and ROS 2 DDS multicast (239.255.0.1) work out of the box.
            NetRxMode::Normal => GMAC_PACKET_FILTER_PM,
            NetRxMode::AllUnicast | NetRxMode::Promiscuous => {
                GMAC_PACKET_FILTER_PR | GMAC_PACKET_FILTER_PM | GMAC_PACKET_FILTER_RA
            }
        };
        self.regs.write(GMAC_PACKET_FILTER, val);
    }

    fn set_rx_mode(&self, mode: NetRxMode) {
        let mut current = self.mode.lock();
        *current = mode;
        self.apply(mode);
    }
}

pub struct Dwmac4 {
    regs: Regs,
    mmio: Arc<Mmio>,
    dma: DeviceDma,
    config: Dwmac4Config,
    phy_info: PhyInfo,
    initial_link: PhyLinkState,
    irq_ena_val: u32,
    dma_mask: u64,
    rx_filter: Arc<RxFilter>,
}

impl Dwmac4 {
    pub fn new(mmio: Mmio, dma: DeviceDma, config: Dwmac4Config) -> Result<Self> {
        if mmio.size() < DWMAC4_MIN_MMIO_SIZE {
            return Err(Error::MmioTooSmall(mmio.size()));
        }
        if !is_valid_mac(config.mac_address) {
            return Err(Error::InvalidMacAddress);
        }

        let mmio = Arc::new(mmio);
        let regs = Regs::from_raw(&mmio);

        // Reset DMA engine; ensure RX/TX IRQs start masked.
        regs.disable_dma_irq();
        regs.write(GMAC_INT_EN, 0);
        soft_reset_dma(regs)?;

        let version = regs.read(GMAC_VERSION);
        let feat1 = regs.read(GMAC_HW_FEATURE1);
        let addr64_code = (feat1 & GMAC_HW_ADDR64_MASK) >> GMAC_HW_ADDR64_SHIFT;
        let addr_bits = match addr64_code {
            1 => 40,
            2 => 48,
            _ => 32,
        };
        let tx_fifo_size =
            128usize << ((feat1 & GMAC_HW_TXFIFOSIZE_MASK) >> GMAC_HW_TXFIFOSIZE_SHIFT);
        let rx_fifo_size = 128usize << (feat1 & GMAC_HW_RXFIFOSIZE_MASK);
        let dma_mask = if addr_bits == 64 {
            u64::MAX
        } else {
            (1u64 << addr_bits) - 1
        };

        info!(
            "dwmac4: version={version:#x}, addr_bits={addr_bits}, tx_fifo={tx_fifo_size}, \
             rx_fifo={rx_fifo_size}, mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            config.mac_address[0],
            config.mac_address[1],
            config.mac_address[2],
            config.mac_address[3],
            config.mac_address[4],
            config.mac_address[5],
        );

        init_dma_global(regs, &config.axi, addr_bits > 32);
        init_mtl(regs, tx_fifo_size, rx_fifo_size);
        init_mac_core(regs, config.mac_address, config.stmmac_clk_hz);

        let rx_filter = RxFilter::new(regs, Arc::clone(&mmio));
        rx_filter.set_rx_mode(NetRxMode::Normal);

        let mdio = MdioBus::new(regs, config.csr_clk_hz);
        let phy_info = init_phy(mdio, config.phy_addr, config.phy_mode)?;
        let initial_link = read_link_state(mdio, config.phy_addr, phy_info.is_realtek)?;
        apply_mac_link(regs, initial_link, config.platform_hook.as_deref());
        info!(
            "dwmac4: initial link={} speed={}Mbps duplex={}",
            if initial_link.up { "up" } else { "down" },
            initial_link.speed_mbps,
            if initial_link.full_duplex {
                "full"
            } else {
                "half"
            }
        );

        let irq_ena_val = irq_mask_for_version(version);
        Ok(Self {
            regs,
            mmio,
            dma,
            config,
            phy_info,
            initial_link,
            irq_ena_val,
            dma_mask,
            rx_filter,
        })
    }

    pub fn mac_address(&self) -> [u8; 6] {
        self.config.mac_address
    }
}

impl rdif_eth::DriverGeneric for Dwmac4 {
    fn name(&self) -> &str {
        DRIVER_NAME
    }
}

impl NetDevice for Dwmac4 {
    fn into_parts(self: Box<Self>) -> core::result::Result<NetDeviceParts, NetError> {
        let Self {
            regs,
            mmio,
            dma,
            config,
            phy_info,
            initial_link,
            irq_ena_val,
            dma_mask,
            rx_filter,
        } = *self;

        let tx_desc = dma
            .coherent_array_zero_with_align::<DmaDesc>(RING_SIZE, DMA_ALIGN)
            .map_err(NetError::from)?;
        let rx_desc = dma
            .coherent_array_zero_with_align::<DmaDesc>(RING_SIZE, DMA_ALIGN)
            .map_err(NetError::from)?;

        let tx_ring_addr = tx_desc.dma_addr().as_u64();
        let rx_ring_addr = rx_desc.dma_addr().as_u64();
        let tx_base_lo = tx_ring_addr as u32;
        let rx_base_lo = rx_ring_addr as u32;

        // Program DMA channel 0 ring bases and lengths before arming queues.
        regs.write(DMA_CHAN0_CONTROL, DMA_CHAN_CTRL_PBLX8);
        regs.write(
            DMA_CHAN0_TX_CONTROL,
            (8u32 << DMA_CHAN_TX_CTRL_TXPBL_SHIFT) | DMA_CONTROL_OSP,
        );
        regs.write(
            DMA_CHAN0_RX_CONTROL,
            (8u32 << DMA_CHAN_RX_CTRL_RXPBL_SHIFT)
                | (((RX_BUF_SIZE as u32) << DMA_RBSZ_SHIFT) & DMA_RBSZ_MASK),
        );
        regs.write(DMA_CHAN0_TX_BASE_ADDR_HI, (tx_ring_addr >> 32) as u32);
        regs.write(DMA_CHAN0_TX_BASE_ADDR, tx_base_lo);
        regs.write(DMA_CHAN0_RX_BASE_ADDR_HI, (rx_ring_addr >> 32) as u32);
        regs.write(DMA_CHAN0_RX_BASE_ADDR, rx_base_lo);
        regs.write(DMA_CHAN0_TX_RING_LEN, (RING_SIZE - 1) as u32);
        regs.write(DMA_CHAN0_RX_RING_LEN, (RING_SIZE - 1) as u32);
        regs.write(DMA_CHAN0_TX_END_ADDR, tx_base_lo);
        regs.write(DMA_CHAN0_RX_END_ADDR, rx_base_lo);
        regs.write(DMA_CHAN0_STATUS, u32::MAX);
        regs.disable_dma_irq();
        regs.commit();

        let shared = Arc::new(SharedIrqMask::new(irq_ena_val, initial_link.up));
        let rx_started = Arc::new(AtomicBool::new(false));
        let mdio = MdioBus::new(regs, config.csr_clk_hz);

        let tx = Dwmac4TxQueue {
            regs,
            _mmio: Arc::clone(&mmio),
            desc: tx_desc,
            dma_mask,
            ring_base_lo: tx_base_lo,
            buffers: core::array::from_fn(|_| None),
            next_submit: 0,
            next_reclaim: 0,
            pending_doorbell: false,
            started: false,
            shared: Arc::clone(&shared),
        };

        let rx = Dwmac4RxQueue {
            regs,
            _mmio: Arc::clone(&mmio),
            desc: rx_desc,
            dma_mask,
            ring_base_lo: rx_base_lo,
            buffers: core::array::from_fn(|_| None),
            next_submit: 0,
            next_reclaim: 0,
            started: Arc::clone(&rx_started),
            posted_count: 0,
        };

        Ok(NetDeviceParts {
            info: NetDeviceInfo::new(DRIVER_NAME, config.mac_address),
            control: Box::new(Dwmac4Control {
                mac: config.mac_address,
                filter: rx_filter,
            }),
            wifi_control: None,
            poll_groups: vec![NetPollGroupParts {
                id: GROUP_ID0,
                queues: NetQueuePairParts {
                    tx: Box::new(tx),
                    rx: Box::new(rx),
                },
                irq_control: Box::new(Dwmac4IrqControl {
                    regs,
                    _mmio: Arc::clone(&mmio),
                    shared: Arc::clone(&shared),
                    mdio,
                    phy_addr: config.phy_addr,
                    is_realtek: phy_info.is_realtek,
                    last_link: initial_link,
                    next_link_poll_nanos: 0,
                    platform_hook: config.platform_hook,
                }),
                owner_startup: None,
                irq_endpoints: vec![NetHardIrqEndpoint::new(
                    IRQ_SOURCE0,
                    Box::new(Dwmac4IrqHandler {
                        regs,
                        _mmio: mmio,
                        shared,
                    }),
                )],
            }],
        })
    }
}

struct Dwmac4Control {
    mac: [u8; 6],
    filter: Arc<RxFilter>,
}

impl NetControlEndpoint for Dwmac4Control {
    fn mac_address(&mut self) -> core::result::Result<[u8; 6], NetError> {
        Ok(self.mac)
    }

    fn set_rx_mode(&mut self, mode: NetRxMode) -> core::result::Result<(), NetError> {
        self.filter.set_rx_mode(mode);
        Ok(())
    }
}

struct Dwmac4IrqControl {
    regs: Regs,
    _mmio: Arc<Mmio>,
    shared: Arc<SharedIrqMask>,
    mdio: MdioBus,
    phy_addr: u8,
    is_realtek: bool,
    last_link: PhyLinkState,
    next_link_poll_nanos: u64,
    platform_hook: Option<Arc<dyn PlatformMacHook>>,
}

impl Dwmac4IrqControl {
    fn check_link_change(&mut self, now_nanos: u64, force: bool) {
        if !force && now_nanos < self.next_link_poll_nanos {
            return;
        }
        self.next_link_poll_nanos = now_nanos.saturating_add(LINK_POLL_INTERVAL_NANOS);
        let Ok(link) = read_link_state(self.mdio, self.phy_addr, self.is_realtek) else {
            return;
        };
        if link == self.last_link {
            return;
        }
        self.last_link = link;
        self.shared.link_up.store(link.up, Ordering::Release);
        if link.up {
            apply_mac_link(self.regs, link, self.platform_hook.as_deref());
            info!(
                "dwmac4: link up ({} Mbps, {})",
                link.speed_mbps,
                if link.full_duplex { "full" } else { "half" }
            );
        } else {
            warn!("dwmac4: link down");
        }
    }
    fn wait_dma_stopped(&self) -> bool {
        for _ in 0..DMA_STOP_POLL_LIMIT {
            let tx_stopped = (self.regs.read(DMA_CHAN0_TX_CONTROL) & DMA_CONTROL_ST) == 0;
            let rx_stopped = (self.regs.read(DMA_CHAN0_RX_CONTROL) & DMA_CONTROL_SR) == 0;
            let dma_idle =
                (self.regs.read(DMA_DEBUG_STATUS0) & DMA_DEBUG_STATUS0_CH0_ACTIVE_MASK) == 0;
            if tx_stopped && rx_stopped && dma_idle {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }
}

impl NetPollIrqControl for Dwmac4IrqControl {
    fn quiesce(&mut self) -> core::result::Result<(), NetError> {
        self.shared.irq_masked.store(true, Ordering::Release);
        self.regs.disable_all_irqs();
        self.regs.commit();
        Ok(())
    }

    fn shutdown(&mut self) -> core::result::Result<(), NetError> {
        self.quiesce()?;
        let tx_ctrl = self.regs.read(DMA_CHAN0_TX_CONTROL) & !DMA_CONTROL_ST;
        self.regs.write(DMA_CHAN0_TX_CONTROL, tx_ctrl);
        let rx_ctrl = self.regs.read(DMA_CHAN0_RX_CONTROL) & !DMA_CONTROL_SR;
        self.regs.write(DMA_CHAN0_RX_CONTROL, rx_ctrl);
        let mac_cfg = self.regs.read(GMAC_CONFIG) & !(GMAC_CONFIG_TE | GMAC_CONFIG_RE);
        self.regs.write(GMAC_CONFIG, mac_cfg);
        self.regs.commit();
        if self.wait_dma_stopped() {
            Ok(())
        } else {
            Err(NetError::DmaShutdownUnconfirmed)
        }
    }

    fn rearm_and_check(
        &mut self,
        now_nanos: u64,
    ) -> core::result::Result<NetRearmResult, NetError> {
        let dma_global = self.regs.read(DMA_STATUS);
        let before_events = clear_mac_and_mtl_irqs(self.regs, dma_global);
        self.check_link_change(now_nanos, before_events.rgsmii_changed);

        let before_ch = self.regs.read(DMA_CHAN0_STATUS);
        if before_ch != 0 {
            self.regs.write(DMA_CHAN0_STATUS, before_ch);
        }

        self.shared.irq_masked.store(false, Ordering::Release);
        wmb();
        self.regs.enable_all_irqs(self.shared.irq_ena_val);
        self.regs.commit();

        let after_global = self.regs.read(DMA_STATUS);
        let after_ch = self.regs.read(DMA_CHAN0_STATUS);
        let after_events = clear_mac_and_mtl_irqs(self.regs, after_global);
        if after_events.rgsmii_changed {
            self.check_link_change(now_nanos, true);
        }
        let pending = snapshot_from_chan_status(before_ch | after_ch)
            .union(if before_events.mtl_rx_overflow {
                NetIrqSnapshot::RX.union(NetIrqSnapshot::ERROR)
            } else {
                NetIrqSnapshot::empty()
            })
            .union(snapshot_from_mac_mtl(after_events));
        if pending != NetIrqSnapshot::empty() {
            self.shared.irq_masked.store(true, Ordering::Release);
            self.regs.disable_all_irqs();
            if after_ch != 0 {
                self.regs.write(DMA_CHAN0_STATUS, after_ch);
            }
            self.regs.commit();
            return Ok(NetRearmResult::WorkPending(pending));
        }

        Ok(NetRearmResult::RetryAt {
            deadline_nanos: self.next_link_poll_nanos,
        })
    }
}

struct Dwmac4IrqHandler {
    regs: Regs,
    _mmio: Arc<Mmio>,
    shared: Arc<SharedIrqMask>,
}

impl NetHardIrqHandler for Dwmac4IrqHandler {
    fn handle_irq(&mut self) -> NetHardIrqResult {
        let dma_global = self.regs.read(DMA_STATUS);
        let ch_status = self.regs.read(DMA_CHAN0_STATUS);

        if ch_status == 0 && (dma_global & (DMA_STATUS_MAC | DMA_STATUS_MTL)) == 0 {
            return NetHardIrqResult::Spurious;
        }

        let was_masked = self.shared.irq_masked.swap(true, Ordering::AcqRel);
        self.regs.disable_mac_and_dma_irqs();
        if ch_status != 0 {
            self.regs.write(DMA_CHAN0_STATUS, ch_status);
        }
        let events = clear_mac_and_mtl_irqs(self.regs, dma_global);
        self.regs.disable_mtl_irq();
        self.regs.commit();

        let mut snapshot =
            snapshot_from_chan_status(ch_status).union(snapshot_from_mac_mtl(events));
        if snapshot == NetIrqSnapshot::empty() {
            if (dma_global & DMA_STATUS_CHAN0) == 0 {
                if !was_masked {
                    self.shared.irq_masked.store(false, Ordering::Release);
                    wmb();
                    self.regs.enable_all_irqs(self.shared.irq_ena_val);
                    self.regs.commit();
                }
                return NetHardIrqResult::Spurious;
            }
            snapshot = NetIrqSnapshot::all_queue_work();
        }
        NetHardIrqResult::Schedule(snapshot)
    }
}

#[derive(Clone, Copy, Default)]
struct MacMtlIrqEvents {
    rgsmii_changed: bool,
    mtl_rx_overflow: bool,
}

fn snapshot_from_mac_mtl(events: MacMtlIrqEvents) -> NetIrqSnapshot {
    let mut snapshot = NetIrqSnapshot::empty();
    if events.mtl_rx_overflow {
        snapshot = snapshot
            .union(NetIrqSnapshot::RX)
            .union(NetIrqSnapshot::ERROR);
    }
    if events.rgsmii_changed {
        snapshot = snapshot.union(NetIrqSnapshot::ERROR);
    }
    snapshot
}

fn snapshot_from_chan_status(ch_status: u32) -> NetIrqSnapshot {
    let mut snapshot = NetIrqSnapshot::empty();
    if ch_status & regs::DMA_CHAN_STATUS_RX_MASK != 0 {
        snapshot = snapshot.union(NetIrqSnapshot::RX);
    }
    if ch_status & regs::DMA_CHAN_STATUS_TX_MASK != 0 {
        snapshot = snapshot.union(NetIrqSnapshot::TX);
    }
    if ch_status & regs::DMA_CHAN_STATUS_ERR_MASK != 0 {
        snapshot = snapshot.union(NetIrqSnapshot::ERROR);
    }
    snapshot
}

fn clear_mac_and_mtl_irqs(regs: Regs, dma_global: u32) -> MacMtlIrqEvents {
    let mut events = MacMtlIrqEvents::default();
    if dma_global & DMA_STATUS_MTL != 0 {
        let _ = regs.read(MTL_INT_STATUS);
        let mtl_chan = regs.read(MTL_CHAN0_INT_CTRL);
        if mtl_chan & MTL_RX_OVERFLOW_INT != 0 {
            events.mtl_rx_overflow = true;
            regs.write(MTL_CHAN0_INT_CTRL, mtl_chan | MTL_RX_OVERFLOW_INT);
        }
    }
    if dma_global & DMA_STATUS_MAC != 0 {
        let mac_isr = regs.read(GMAC_INT_STATUS);
        if mac_isr & regs::GMAC_INT_RGSMIIS != 0 {
            let _ = regs.read(GMAC_PHYIF_CONTROL_STATUS);
            events.rgsmii_changed = true;
        }
        if mac_isr & regs::GMAC_INT_PMT != 0 {
            let _ = regs.read(regs::GMAC_PMT);
        }
        if mac_isr & regs::GMAC_INT_LPI != 0 {
            let _ = regs.read(GMAC4_LPI_CTRL_STATUS);
        }
    }
    events
}

fn soft_reset_dma(regs: Regs) -> Result<()> {
    let val = regs.read(DMA_BUS_MODE) | DMA_BUS_MODE_SFT_RESET;
    regs.write(DMA_BUS_MODE, val);
    for _ in 0..DMA_RESET_POLL_LIMIT {
        if regs.read(DMA_BUS_MODE) & DMA_BUS_MODE_SFT_RESET == 0 {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(Error::ResetTimeout)
}

fn init_dma_global(regs: Regs, axi: &AxiConfig, enable_64bit_addr: bool) {
    let mut sys_bus = regs.read(DMA_SYS_BUS_MODE);
    sys_bus &= !(DMA_AXI_WR_OSR_LMT_MASK | DMA_AXI_RD_OSR_LMT_MASK | DMA_AXI_BLEN_MASK);
    sys_bus |= (u32::from(axi.wr_osr_lmt) << DMA_AXI_WR_OSR_LMT_SHIFT) & DMA_AXI_WR_OSR_LMT_MASK;
    sys_bus |= (u32::from(axi.rd_osr_lmt) << DMA_AXI_RD_OSR_LMT_SHIFT) & DMA_AXI_RD_OSR_LMT_MASK;
    sys_bus |= axi.blen_mask & DMA_AXI_BLEN_MASK;
    if axi.mixed_burst {
        sys_bus |= DMA_SYS_BUS_MB;
    }
    if enable_64bit_addr {
        sys_bus |= DMA_SYS_BUS_EAME;
    }
    regs.write(DMA_SYS_BUS_MODE, sys_bus);
}

fn init_mtl(regs: Regs, tx_fifo_size: usize, rx_fifo_size: usize) {
    regs.write(MTL_OPERATION_MODE, 0);
    regs.write(MTL_RXQ_DMA_MAP0, 0);

    let tqs = (tx_fifo_size / 256).saturating_sub(1) as u32;
    let mut tx_op = regs.read(MTL_CHAN0_TX_OP_MODE);
    tx_op = (tx_op & !MTL_OP_MODE_TQS_MASK)
        | ((tqs << MTL_OP_MODE_TQS_SHIFT) & MTL_OP_MODE_TQS_MASK)
        | MTL_OP_MODE_TXQEN
        | MTL_OP_MODE_TSF;
    regs.write(MTL_CHAN0_TX_OP_MODE, tx_op);

    let rqs = (rx_fifo_size / 256).saturating_sub(1) as u32;
    let mut rx_op = regs.read(MTL_CHAN0_RX_OP_MODE);
    rx_op = (rx_op & !MTL_OP_MODE_RQS_MASK)
        | ((rqs << MTL_OP_MODE_RQS_SHIFT) & MTL_OP_MODE_RQS_MASK)
        | MTL_OP_MODE_RSF
        | MTL_OP_MODE_DIS_TCP_EF;
    regs.write(MTL_CHAN0_RX_OP_MODE, rx_op);
}

fn init_mac_core(regs: Regs, mac: [u8; 6], stmmac_clk_hz: u32) {
    regs.write_mac_address(mac);

    let cfg = regs.read(GMAC_CONFIG) | GMAC_CORE_INIT;
    regs.write(GMAC_CONFIG, cfg);

    if stmmac_clk_hz >= 1_000_000 {
        regs.write(GMAC4_MAC_ONEUS_TIC_COUNTER, (stmmac_clk_hz / 1_000_000) - 1);
    }

    // Enable DCB RX Queue 0 and route untagged + multicast/broadcast packets to queue 0.
    let rxq0 = (regs.read(GMAC_RXQ_CTRL0) & !0x3) | GMAC_RX_DCB_QUEUE0_ENABLE;
    regs.write(GMAC_RXQ_CTRL0, rxq0);
    let rxq1 = regs.read(GMAC_RXQ_CTRL1) | GMAC_RXQCTRL_MCBCQEN;
    regs.write(GMAC_RXQ_CTRL1, rxq1);

    // Mask all MMC counter interrupts so counter rollovers cannot trigger spurious MAC IRQs.
    regs.write(MMC_RX_INTR_MASK, u32::MAX);
    regs.write(MMC_TX_INTR_MASK, u32::MAX);
    regs.write(MMC_RX_IPC_INTR_MASK, u32::MAX);

    // Enable RGMII in-band link status interrupt if PHY reports it; clear stale MAC status.
    let _ = regs.read(GMAC_PHYIF_CONTROL_STATUS);
    let _ = regs.read(GMAC_INT_STATUS);
    regs.write(GMAC_INT_EN, GMAC_INT_RGSMIIS);
}

fn apply_mac_link(regs: Regs, link: PhyLinkState, platform_hook: Option<&dyn PlatformMacHook>) {
    let mut cfg = regs.read(GMAC_CONFIG);
    cfg &= !(GMAC_CONFIG_PS | GMAC_CONFIG_FES | GMAC_CONFIG_DM);
    match link.speed_mbps {
        1000 => {}
        100 => cfg |= GMAC_CONFIG_PS | GMAC_CONFIG_FES,
        _ => cfg |= GMAC_CONFIG_PS,
    }
    if link.full_duplex {
        cfg |= GMAC_CONFIG_DM;
    }
    regs.write(GMAC_CONFIG, cfg);

    if let Some(hook) = platform_hook {
        hook.on_link_change(link.speed_mbps, link.full_duplex);
    }
}

pub fn read_phyif_link_up(regs: Regs) -> bool {
    regs.read(GMAC_PHYIF_CONTROL_STATUS) & GMAC_PHYIF_CTRLSTATUS_LNKSTS != 0
}

pub fn is_valid_mac(mac: [u8; 6]) -> bool {
    mac != [0; 6] && mac != [0xff; 6] && mac[0] & 1 == 0
}

#[cfg(test)]
mod tests {
    use alloc::alloc::{Layout, alloc_zeroed, dealloc};
    use core::{ptr::NonNull, sync::atomic::AtomicUsize};

    use mmio_api::{MapError, MmioAddr, MmioOp, MmioRaw};

    use super::*;
    use crate::mdio::csr_clock_range;

    struct HostSpinOps;

    #[ax_crate_interface::impl_interface]
    impl ax_sync::interface::SpinOps for HostSpinOps {
        fn acquire(
            locked: &AtomicBool,
            _metadata: &ax_sync::interface::LockMetadata,
            _lock_addr: usize,
            _context: u8,
            _subclass: u32,
            _caller: &'static core::panic::Location<'static>,
        ) -> ax_sync::interface::ContextState {
            while locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                core::hint::spin_loop();
            }
            ax_sync::interface::ContextState::new(0, 0)
        }

        fn try_acquire(
            locked: &AtomicBool,
            _metadata: &ax_sync::interface::LockMetadata,
            _lock_addr: usize,
            _context: u8,
            _subclass: u32,
            _caller: &'static core::panic::Location<'static>,
        ) -> ax_sync::interface::AcquireResult {
            let acquired = locked
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok();
            ax_sync::interface::AcquireResult::new(
                acquired,
                ax_sync::interface::ContextState::new(0, 0),
            )
        }

        fn release(
            locked: &AtomicBool,
            _lock_addr: usize,
            _context: u8,
            _state: ax_sync::interface::ContextState,
        ) {
            locked.store(false, Ordering::Release);
        }

        fn force_release(locked: &AtomicBool, _lock_addr: usize, _context: u8) {
            locked.store(false, Ordering::Release);
        }

        fn is_locked(locked: &AtomicBool) -> bool {
            locked.load(Ordering::Relaxed)
        }
    }

    #[repr(C, align(4096))]
    struct FakeWindow([u32; DWMAC4_MIN_MMIO_SIZE / 4]);

    struct FakeMmio;

    impl MmioOp for FakeMmio {
        fn ioremap(&self, addr: MmioAddr, size: usize) -> core::result::Result<MmioRaw, MapError> {
            let ptr = NonNull::new(addr.as_usize() as *mut u8).ok_or(MapError::Invalid)?;
            // SAFETY: host tests pass pointers to stack-allocated `FakeWindow` storage.
            Ok(unsafe { MmioRaw::new(addr, ptr, size) })
        }

        fn iounmap(&self, _mmio: &MmioRaw) {}
    }

    static FAKE_MMIO: FakeMmio = FakeMmio;
    static FAKE_COUNT: AtomicUsize = AtomicUsize::new(0);

    fn fake_regs(win: &mut FakeWindow) -> (Regs, Arc<Mmio>) {
        let _ = FAKE_COUNT.fetch_add(1, Ordering::Relaxed);
        mmio_api::init(&FAKE_MMIO);
        let mmio = Arc::new(
            mmio_api::ioremap((win.0.as_mut_ptr() as usize).into(), DWMAC4_MIN_MMIO_SIZE).unwrap(),
        );
        (Regs::from_raw(&mmio), mmio)
    }

    #[test]
    fn tx_and_rx_descriptors_encode_and_decode_cleanly() {
        let tx = DmaDesc::new_tx_cpu(0x1_2345_6780, 512, true).with_tx_own();
        assert!(tx.is_owned_by_hw());
        assert_eq!(u32::from_le(tx.des0), 0x2345_6780);
        assert_eq!(u32::from_le(tx.des1), 0x1);
        assert_eq!(
            u32::from_le(tx.des2),
            512 | desc::TDES2_INTERRUPT_ON_COMPLETION
        );
        assert!(!tx.tx_has_error());

        let mut rx = DmaDesc::new_rx_cpu(0x8000_1000, true).with_rx_own();
        assert!(rx.is_owned_by_hw());
        // Simulate hardware write-back of a 558-byte valid frame (554 + 4 FCS).
        rx.des3 = (desc::RDES3_FIRST_DESCRIPTOR | desc::RDES3_LAST_DESCRIPTOR | 558).to_le();
        assert!(!rx.is_owned_by_hw());
        assert!(rx.rx_is_valid_frame());
        assert_eq!(rx.rx_frame_len(), 558);
    }

    struct HostTestDma;

    impl HostTestDma {
        unsafe fn alloc_zeroed_handle(layout: Layout) -> Option<dma_api::DmaAllocHandle> {
            // SAFETY: caller ensures `layout.size() > 0` via `DeviceDma` allocations.
            let ptr = NonNull::new(unsafe { alloc_zeroed(layout) })?;
            // SAFETY: `ptr` was allocated with `layout` and identity-mapped for host tests.
            Some(unsafe {
                dma_api::DmaAllocHandle::new(
                    ptr,
                    ptr,
                    (ptr.as_ptr() as usize as u64).into(),
                    layout,
                )
            })
        }
    }

    impl dma_api::DmaOp for HostTestDma {
        fn page_size(&self) -> usize {
            4096
        }

        unsafe fn alloc_contiguous(
            &self,
            _constraints: dma_api::DmaConstraints,
            layout: Layout,
        ) -> Option<dma_api::DmaAllocHandle> {
            // SAFETY: host test heap backing matches `DmaAllocHandle` contract.
            unsafe { Self::alloc_zeroed_handle(layout) }
        }

        unsafe fn dealloc_contiguous(&self, handle: dma_api::DmaAllocHandle) {
            // SAFETY: `handle` was created by `alloc_zeroed_handle` with matching `layout`.
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
        }

        unsafe fn alloc_coherent(
            &self,
            _constraints: dma_api::DmaConstraints,
            layout: Layout,
        ) -> Option<dma_api::DmaAllocHandle> {
            // SAFETY: host test heap backing matches `DmaAllocHandle` contract.
            unsafe { Self::alloc_zeroed_handle(layout) }
        }

        unsafe fn dealloc_coherent(
            &self,
            handle: dma_api::DmaAllocHandle,
        ) -> core::result::Result<(), dma_api::DmaError> {
            // SAFETY: `handle` was created by `alloc_zeroed_handle` with matching `layout`.
            unsafe { dealloc(handle.as_ptr().as_ptr(), handle.layout()) };
            Ok(())
        }

        unsafe fn map_streaming(
            &self,
            _constraints: dma_api::DmaConstraints,
            addr: NonNull<u8>,
            size: core::num::NonZeroUsize,
            _direction: dma_api::DmaDirection,
        ) -> core::result::Result<dma_api::DmaMapHandle, dma_api::DmaError> {
            let layout = Layout::from_size_align(size.get(), 1)?;
            // SAFETY: host tests use identity virtual/DMA addresses for stack/heap buffers.
            Ok(unsafe {
                dma_api::DmaMapHandle::new(
                    addr,
                    (addr.as_ptr() as usize as u64).into(),
                    layout,
                    None,
                )
            })
        }

        unsafe fn unmap_streaming(&self, _handle: dma_api::DmaMapHandle) {}
    }

    static HOST_TEST_DMA: HostTestDma = HostTestDma;

    fn fake_irq_control(
        win: &mut FakeWindow,
    ) -> (Regs, Arc<SharedIrqMask>, Dwmac4IrqControl, Dwmac4IrqHandler) {
        let (regs, mmio) = fake_regs(win);
        let shared = Arc::new(SharedIrqMask::new(regs::DMA_CHAN_INTR_DEFAULT_4_10, true));
        let control = Dwmac4IrqControl {
            regs,
            _mmio: Arc::clone(&mmio),
            shared: Arc::clone(&shared),
            mdio: MdioBus::new(regs, 100_000_000),
            phy_addr: 1,
            is_realtek: false,
            last_link: PhyLinkState {
                up: true,
                speed_mbps: 1000,
                full_duplex: true,
            },
            next_link_poll_nanos: u64::MAX,
            platform_hook: None,
        };
        let handler = Dwmac4IrqHandler {
            regs,
            _mmio: mmio,
            shared: Arc::clone(&shared),
        };
        (regs, shared, control, handler)
    }

    #[test]
    fn quiesce_and_shutdown_mask_mac_and_dma_and_verify_dma_stop() {
        let mut win = FakeWindow([0; DWMAC4_MIN_MMIO_SIZE / 4]);
        let (regs, shared, mut control, _handler) = fake_irq_control(&mut win);
        shared.irq_masked.store(false, Ordering::Release);
        regs.enable_all_irqs(shared.irq_ena_val);
        regs.write(MTL_CHAN0_INT_CTRL, 1 << 24);
        regs.write(DMA_CHAN0_TX_CONTROL, DMA_CONTROL_ST);
        regs.write(DMA_CHAN0_RX_CONTROL, DMA_CONTROL_SR);
        regs.write(GMAC_CONFIG, GMAC_CONFIG_TE | GMAC_CONFIG_RE);

        control.quiesce().unwrap();
        assert!(shared.is_masked());
        assert_eq!(regs.read(regs::DMA_CHAN0_INTR_ENA), 0);
        assert_eq!(regs.read(GMAC_INT_EN), 0);
        assert_eq!(regs.read(MTL_CHAN0_INT_CTRL), 0);

        // Re-arming enables both MAC and DMA interrupts, then shutdown masks both and confirms idle DMA.
        regs.enable_all_irqs(shared.irq_ena_val);
        shared.irq_masked.store(false, Ordering::Release);
        control.shutdown().unwrap();
        assert!(shared.is_masked());
        assert_eq!(regs.read(regs::DMA_CHAN0_INTR_ENA), 0);
        assert_eq!(regs.read(GMAC_INT_EN), 0);
        assert_eq!(regs.read(DMA_CHAN0_TX_CONTROL) & DMA_CONTROL_ST, 0);
        assert_eq!(regs.read(DMA_CHAN0_RX_CONTROL) & DMA_CONTROL_SR, 0);
        assert_eq!(
            regs.read(GMAC_CONFIG) & (GMAC_CONFIG_TE | GMAC_CONFIG_RE),
            0
        );

        // If DMA FSM/AXI stays active in DMA_DEBUG_STATUS0, shutdown must return DmaShutdownUnconfirmed.
        regs.enable_all_irqs(shared.irq_ena_val);
        regs.write(
            DMA_DEBUG_STATUS0,
            regs::DMA_DEBUG_STATUS0_RPS0_MASK & 0x0300,
        );
        assert!(matches!(
            control.shutdown(),
            Err(NetError::DmaShutdownUnconfirmed)
        ));
        assert_eq!(regs.read(regs::DMA_CHAN0_INTR_ENA), 0);
        assert_eq!(regs.read(GMAC_INT_EN), 0);
    }

    #[test]
    fn handle_irq_handles_mtl_rx_overflow_and_unmasked_spurious_without_losing_irqs() {
        let mut win = FakeWindow([0; DWMAC4_MIN_MMIO_SIZE / 4]);
        let (regs, shared, _control, mut handler) = fake_irq_control(&mut win);
        shared.irq_masked.store(false, Ordering::Release);
        regs.enable_all_irqs(shared.irq_ena_val);

        // Case 1: MTL RX overflow only with empty DMA channel status must schedule queue polling.
        regs.write(DMA_STATUS, DMA_STATUS_MTL);
        regs.write(MTL_INT_STATUS, 1);
        regs.write(MTL_CHAN0_INT_CTRL, MTL_RX_OVERFLOW_INT);
        regs.write(DMA_CHAN0_STATUS, 0);

        assert_eq!(
            handler.handle_irq(),
            NetHardIrqResult::Schedule(NetIrqSnapshot::RX.union(NetIrqSnapshot::ERROR))
        );
        assert!(shared.is_masked());

        // Case 2: Spurious MAC/MTL-only status while armed must restore interrupts before returning Spurious.
        shared.irq_masked.store(false, Ordering::Release);
        regs.enable_all_irqs(shared.irq_ena_val);
        regs.write(DMA_STATUS, DMA_STATUS_MTL);
        regs.write(MTL_INT_STATUS, 0);
        regs.write(MTL_CHAN0_INT_CTRL, 0);
        regs.write(DMA_CHAN0_STATUS, 0);

        assert_eq!(handler.handle_irq(), NetHardIrqResult::Spurious);
        assert!(!shared.is_masked());
        assert_eq!(regs.read(regs::DMA_CHAN0_INTR_ENA), shared.irq_ena_val);
        assert_eq!(regs.read(GMAC_INT_EN), GMAC_INT_RGSMIIS);
    }

    #[test]
    fn rx_reclaim_requires_both_fd_and_ld_and_rejects_split_2049_to_2052_tails() {
        use rdif_eth::{DmaBuffer, IRxQueue};

        let mut win = FakeWindow([0; DWMAC4_MIN_MMIO_SIZE / 4]);
        let (regs, mmio) = fake_regs(&mut win);
        let dma = DeviceDma::new(
            dma_api::DmaDeviceInfo::new(
                dma_api::DmaDomainId::Direct,
                dma_api::DmaCoherency::Coherent,
                dma_api::DmaConstraints::new(u64::MAX),
            ),
            &HOST_TEST_DMA,
        );
        let rx_desc = dma
            .coherent_array_zero_with_align::<DmaDesc>(RING_SIZE, DMA_ALIGN)
            .unwrap();
        let rx_base_lo = rx_desc.dma_addr().as_u64() as u32;

        let pool = dma.contiguous_buffer_pool(
            Layout::from_size_align(RX_BUF_SIZE, DMA_ALIGN).unwrap(),
            dma_api::DmaDirection::FromDevice,
            8,
        );

        let mut rx_queue = Dwmac4RxQueue {
            regs,
            _mmio: mmio,
            desc: rx_desc,
            dma_mask: u64::MAX,
            ring_base_lo: rx_base_lo,
            buffers: core::array::from_fn(|_| None),
            next_submit: 0,
            next_reclaim: 0,
            started: Arc::new(AtomicBool::new(false)),
            posted_count: 0,
        };

        for _ in 0..7 {
            let Ok(buf) = DmaBuffer::new(pool.alloc().unwrap(), RX_BUF_SIZE) else {
                panic!("test DMA buffer allocation must fit RX_BUF_SIZE");
            };
            rx_queue.submit(buf).unwrap();
        }

        // First segment of a split frame (FD=1, LD=0) at idx 0, followed by LD-only tails (FD=0, LD=1)
        // with total frame lengths 2049..=2052 bytes at idx 1..=4, an oversized FD+LD descriptor (2049)
        // at idx 5, and finally a valid single-buffer frame at idx 6.
        rx_queue.desc.set_cpu(
            0,
            DmaDesc {
                des0: 0,
                des1: 0,
                des2: 0,
                des3: (desc::RDES3_FIRST_DESCRIPTOR | RX_BUF_SIZE as u32).to_le(),
            },
        );
        for (offset, total_len) in (2049u32..=2052u32).enumerate() {
            rx_queue.desc.set_cpu(
                1 + offset,
                DmaDesc {
                    des0: 0,
                    des1: 0,
                    des2: 0,
                    des3: (desc::RDES3_LAST_DESCRIPTOR | total_len).to_le(),
                },
            );
        }
        rx_queue.desc.set_cpu(
            5,
            DmaDesc {
                des0: 0,
                des1: 0,
                des2: 0,
                des3: (desc::RDES3_FIRST_DESCRIPTOR | desc::RDES3_LAST_DESCRIPTOR | 2049).to_le(),
            },
        );
        rx_queue.desc.set_cpu(
            6,
            DmaDesc {
                des0: 0,
                des1: 0,
                des2: 0,
                des3: (desc::RDES3_FIRST_DESCRIPTOR | desc::RDES3_LAST_DESCRIPTOR | 1204).to_le(),
            },
        );

        let completion = rx_queue
            .reclaim()
            .expect("valid single-buffer frame must follow");
        assert_eq!(completion.packet_len, 1200);
        assert_eq!(rx_queue.next_reclaim, 7);
    }

    #[test]
    fn csr_clock_range_matches_stmmac_thresholds() {
        assert_eq!(csr_clock_range(24_000_000), 0x2);
        assert_eq!(csr_clock_range(50_000_000), 0x3);
        assert_eq!(csr_clock_range(80_000_000), 0x0);
        assert_eq!(csr_clock_range(100_000_000), 0x1);
        assert_eq!(csr_clock_range(150_000_000), 0x4);
    }

    #[test]
    fn mac_address_and_rx_filter_update_registers() {
        let mut win = FakeWindow([0; DWMAC4_MIN_MMIO_SIZE / 4]);
        let (regs, mmio) = fake_regs(&mut win);
        let mac = [0x4a, 0xff, 0xa8, 0x35, 0xfb, 0x5d];
        regs.write_mac_address(mac);
        assert_eq!(regs.read_mac_address(), mac);
        assert_eq!(
            regs.read(regs::GMAC_ADDR0_HIGH) & regs::GMAC_HI_REG_AE,
            regs::GMAC_HI_REG_AE
        );

        let filter = RxFilter::new(regs, mmio);
        filter.set_rx_mode(NetRxMode::Normal);
        assert_eq!(regs.read(GMAC_PACKET_FILTER), GMAC_PACKET_FILTER_PM);
        filter.set_rx_mode(NetRxMode::Promiscuous);
        assert_eq!(
            regs.read(GMAC_PACKET_FILTER),
            GMAC_PACKET_FILTER_PR | GMAC_PACKET_FILTER_PM | GMAC_PACKET_FILTER_RA
        );
    }

    #[test]
    fn speed_and_irq_snapshot_behave_as_expected() {
        let mut win = FakeWindow([0; DWMAC4_MIN_MMIO_SIZE / 4]);
        let (regs, _mmio) = fake_regs(&mut win);
        apply_mac_link(
            regs,
            PhyLinkState {
                up: true,
                speed_mbps: 100,
                full_duplex: true,
            },
            None,
        );
        assert_eq!(
            regs.read(GMAC_CONFIG) & (GMAC_CONFIG_PS | GMAC_CONFIG_FES | GMAC_CONFIG_DM),
            GMAC_CONFIG_PS | GMAC_CONFIG_FES | GMAC_CONFIG_DM
        );

        let snap = snapshot_from_chan_status(regs::DMA_CHAN_STATUS_RI | regs::DMA_CHAN_STATUS_TI);
        assert!(snap.contains(NetIrqSnapshot::RX));
        assert!(snap.contains(NetIrqSnapshot::TX));
        assert!(!snap.contains(NetIrqSnapshot::ERROR));
    }
}
