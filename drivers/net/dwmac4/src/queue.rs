use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use dma_api::CoherentArray;
use log::{debug, info, warn};
use mbarrier::{rmb, wmb};
use mmio_api::Mmio;
use rdif_eth::{
    DmaBuffer, IRxQueue, ITxQueue, NetError, NetQueueId, QueueConfig, RxCompletion, SubmitError,
    TxNotify, TxSubmitOptions,
};

use crate::{
    DMA_ALIGN, ETH_FCS_LEN, MAX_PACKET, QUEUE_ID0, RING_SIZE, RX_BUF_SIZE,
    desc::DmaDesc,
    regs::{
        DMA_CHAN0_RX_CONTROL, DMA_CHAN0_RX_END_ADDR, DMA_CHAN0_TX_CONTROL, DMA_CHAN0_TX_END_ADDR,
        DMA_CONTROL_SR, DMA_CONTROL_ST, GMAC_CONFIG, GMAC_CONFIG_RE, GMAC_CONFIG_TE, Regs,
        SharedIrqMask,
    },
};

pub struct Dwmac4TxQueue {
    pub(crate) regs: Regs,
    pub(crate) _mmio: Arc<Mmio>,
    pub(crate) desc: CoherentArray<DmaDesc>,
    pub(crate) dma_mask: u64,
    pub(crate) ring_base_lo: u32,
    pub(crate) buffers: [Option<DmaBuffer>; RING_SIZE],
    pub(crate) next_submit: usize,
    pub(crate) next_reclaim: usize,
    pub(crate) pending_doorbell: bool,
    pub(crate) started: bool,
    pub(crate) shared: Arc<SharedIrqMask>,
}

impl ITxQueue for Dwmac4TxQueue {
    fn id(&self) -> NetQueueId {
        QUEUE_ID0
    }

    fn config(&self) -> QueueConfig {
        QueueConfig {
            dma_mask: self.dma_mask,
            align: DMA_ALIGN,
            buf_size: MAX_PACKET,
            ring_size: RING_SIZE,
        }
    }

    fn submit(&mut self, buffer: DmaBuffer) -> core::result::Result<(), SubmitError> {
        self.submit_with_options(buffer, TxSubmitOptions::default())
    }

    fn submit_with_options(
        &mut self,
        buffer: DmaBuffer,
        options: TxSubmitOptions,
    ) -> core::result::Result<(), SubmitError> {
        if options.checksum.is_some() {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        if buffer.len() > MAX_PACKET || buffer.is_empty() {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        if !self.shared.link_up.load(Ordering::Acquire) {
            return Err(SubmitError::new(buffer, NetError::LinkDown));
        }

        let idx = self.next_submit;
        let next = (idx + 1) % RING_SIZE;
        if self.buffers[idx].is_some() || next == self.next_reclaim {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }

        let len = buffer.len();
        buffer.prepare_for_device();
        let cpu_desc = DmaDesc::new_tx_cpu(buffer.bus_addr(), len, true);
        self.desc.set_cpu(idx, cpu_desc);
        wmb();
        self.desc.set_cpu(idx, cpu_desc.with_tx_own());

        self.buffers[idx] = Some(buffer);
        self.next_submit = next;
        self.pending_doorbell = true;

        if matches!(options.notify, TxNotify::Immediate) {
            self.flush();
        }
        Ok(())
    }

    fn flush(&mut self) {
        if !self.pending_doorbell {
            return;
        }
        self.pending_doorbell = false;
        wmb();
        if !self.started {
            self.started = true;
            let tx_ctrl = self.regs.read(DMA_CHAN0_TX_CONTROL) | DMA_CONTROL_ST;
            self.regs.write(DMA_CHAN0_TX_CONTROL, tx_ctrl);
            let mac_cfg = self.regs.read(GMAC_CONFIG) | GMAC_CONFIG_TE;
            self.regs.write(GMAC_CONFIG, mac_cfg);
        }
        let tail_addr = self
            .ring_base_lo
            .wrapping_add((self.next_submit * 16) as u32);
        self.regs.write(DMA_CHAN0_TX_END_ADDR, tail_addr);
    }

    fn reclaim(&mut self) -> Option<DmaBuffer> {
        let idx = self.next_reclaim;
        self.buffers[idx].as_ref()?;
        let desc = self.desc.read_cpu(idx)?;
        if desc.is_owned_by_hw() {
            return None;
        }
        rmb();
        if desc.tx_has_error() {
            warn!("dwmac4: TX error on desc[{idx}] des3={:#x}", desc.des3);
        }
        self.desc.set_cpu(idx, DmaDesc::empty());
        self.next_reclaim = (idx + 1) % RING_SIZE;
        self.buffers[idx].take()
    }
}

pub struct Dwmac4RxQueue {
    pub(crate) regs: Regs,
    pub(crate) _mmio: Arc<Mmio>,
    pub(crate) desc: CoherentArray<DmaDesc>,
    pub(crate) dma_mask: u64,
    pub(crate) ring_base_lo: u32,
    pub(crate) buffers: [Option<DmaBuffer>; RING_SIZE],
    pub(crate) next_submit: usize,
    pub(crate) next_reclaim: usize,
    pub(crate) started: Arc<AtomicBool>,
    pub(crate) posted_count: usize,
}

impl Dwmac4RxQueue {
    fn push_tail_and_maybe_start(&mut self) {
        wmb();
        let tail_addr = self
            .ring_base_lo
            .wrapping_add((self.next_submit * 16) as u32);
        if !self.started.load(Ordering::Relaxed) && self.posted_count >= RING_SIZE - 1 {
            self.started.store(true, Ordering::Release);
            let rx_ctrl = self.regs.read(DMA_CHAN0_RX_CONTROL) | DMA_CONTROL_SR;
            self.regs.write(DMA_CHAN0_RX_CONTROL, rx_ctrl);
            let mac_cfg = self.regs.read(GMAC_CONFIG) | GMAC_CONFIG_RE;
            self.regs.write(GMAC_CONFIG, mac_cfg);
            self.regs.write(DMA_CHAN0_RX_END_ADDR, tail_addr);
            info!(
                "dwmac4: RX ring started with {} buffers (tail={tail_addr:#x})",
                self.posted_count
            );
        } else if self.started.load(Ordering::Acquire) {
            self.regs.write(DMA_CHAN0_RX_END_ADDR, tail_addr);
        }
    }
}

impl IRxQueue for Dwmac4RxQueue {
    fn id(&self) -> NetQueueId {
        QUEUE_ID0
    }

    fn config(&self) -> QueueConfig {
        QueueConfig {
            dma_mask: self.dma_mask,
            align: DMA_ALIGN,
            buf_size: RX_BUF_SIZE,
            ring_size: RING_SIZE,
        }
    }

    fn submit(&mut self, buffer: DmaBuffer) -> core::result::Result<(), SubmitError> {
        if buffer.capacity() < RX_BUF_SIZE {
            return Err(SubmitError::new(buffer, NetError::NotSupported));
        }
        let idx = self.next_submit;
        let next = (idx + 1) % RING_SIZE;
        if self.buffers[idx].is_some() || next == self.next_reclaim {
            return Err(SubmitError::new(buffer, NetError::Retry));
        }

        // Invalidate CPU cache lines before giving the RX buffer to DMA.
        buffer.prepare_for_device();
        let cpu_desc = DmaDesc::new_rx_cpu(buffer.bus_addr(), true);
        self.desc.set_cpu(idx, cpu_desc);
        wmb();
        self.desc.set_cpu(idx, cpu_desc.with_rx_own());

        self.buffers[idx] = Some(buffer);
        self.next_submit = next;
        self.posted_count = self.posted_count.saturating_add(1);
        self.push_tail_and_maybe_start();
        Ok(())
    }

    fn reclaim(&mut self) -> Option<RxCompletion> {
        loop {
            let idx = self.next_reclaim;
            self.buffers[idx].as_ref()?;
            let desc = self.desc.read_cpu(idx)?;
            if desc.is_owned_by_hw() {
                return None;
            }
            rmb();

            self.next_reclaim = (idx + 1) % RING_SIZE;
            let buffer = self.buffers[idx].take()?;

            if !desc.rx_is_valid_frame() {
                debug!(
                    "dwmac4: drop invalid RX frame idx={idx} des3={:#x}",
                    desc.des3
                );
                if let Err(err) = self.submit(buffer) {
                    let _ = err.into_buffer();
                }
                continue;
            }

            let raw_len = desc.rx_frame_len();
            let packet_len = raw_len.saturating_sub(ETH_FCS_LEN);
            if packet_len == 0 || raw_len > RX_BUF_SIZE || packet_len > buffer.capacity() {
                debug!(
                    "dwmac4: drop out-of-range RX frame idx={idx} raw_len={raw_len} cap={}",
                    buffer.capacity()
                );
                if let Err(err) = self.submit(buffer) {
                    let _ = err.into_buffer();
                }
                continue;
            }

            buffer.complete_for_cpu(packet_len);
            return Some(RxCompletion { buffer, packet_len });
        }
    }
}
