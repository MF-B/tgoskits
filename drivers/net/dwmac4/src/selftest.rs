//! Opt-in external PHY 1000 Mbps near-end PCS loopback self-test (`MII_BMCR = 0x4140`) for
//! verifying DWMAC4 hardware TX checksum insertion (`TDES3.CIC = FULL`) across IPv4/IPv6
//! TCP/UDP frames and verifying `CIC = 0` preservation.

#[cfg(feature = "tx-csum-selftest")]
use core::hint::spin_loop;

#[cfg(feature = "tx-csum-selftest")]
use dma_api::{CoherentArray, DeviceDma};
#[cfg(feature = "tx-csum-selftest")]
use log::{info, warn};
#[cfg(feature = "tx-csum-selftest")]
use mbarrier::{rmb, wmb};
#[cfg(feature = "tx-csum-selftest")]
use rdif_eth::{TxChecksumOffload, TxNetworkProtocol, TxTransportProtocol};

#[cfg(feature = "tx-csum-selftest")]
use crate::{
    DMA_ALIGN, ETH_FCS_LEN, RING_SIZE,
    desc::DmaDesc,
    mdio::MdioBus,
    regs::{
        DMA_CHAN0_RX_BASE_ADDR, DMA_CHAN0_RX_BASE_ADDR_HI, DMA_CHAN0_RX_CONTROL,
        DMA_CHAN0_RX_END_ADDR, DMA_CHAN0_RX_RING_LEN, DMA_CHAN0_STATUS, DMA_CHAN0_TX_BASE_ADDR,
        DMA_CHAN0_TX_BASE_ADDR_HI, DMA_CHAN0_TX_CONTROL, DMA_CHAN0_TX_END_ADDR,
        DMA_CHAN0_TX_RING_LEN, DMA_CONTROL_SR, DMA_CONTROL_ST, DMA_DEBUG_STATUS0,
        DMA_DEBUG_STATUS0_CH0_ACTIVE_MASK, GMAC_CONFIG, GMAC_CONFIG_DM, GMAC_CONFIG_FES,
        GMAC_CONFIG_PS, GMAC_CONFIG_RE, GMAC_CONFIG_TE, GMAC_PACKET_FILTER, GMAC_PACKET_FILTER_PM,
        GMAC_PACKET_FILTER_PR, GMAC_PACKET_FILTER_RA, Regs,
    },
};

#[cfg(feature = "tx-csum-selftest")]
const LOOPBACK_BUF_LEN: usize = 256;
#[cfg(feature = "tx-csum-selftest")]
const LOOPBACK_POLL_LIMIT: usize = 2_000_000;
#[cfg(feature = "tx-csum-selftest")]
const DMA_STOP_POLL_LIMIT: usize = 200_000;
#[cfg(feature = "tx-csum-selftest")]
const MII_BMCR: u8 = 0x00;
#[cfg(feature = "tx-csum-selftest")]
const BMCR_ANRESTART: u16 = 1 << 9;
#[cfg(feature = "tx-csum-selftest")]
const BMCR_ANENABLE: u16 = 1 << 12;
#[cfg(feature = "tx-csum-selftest")]
const BMCR_LOOPBACK_1000M_FD: u16 = 0x4140;

fn checksum_acc(mut acc: u32, data: &[u8]) -> u32 {
    let (chunks, remainder) = data.as_chunks::<2>();
    for &[hi, lo] in chunks {
        acc = acc.wrapping_add(u32::from(u16::from_be_bytes([hi, lo])));
    }
    if let [last] = remainder {
        acc = acc.wrapping_add(u32::from(u16::from_be_bytes([*last, 0])));
    }
    acc
}

fn finalize_checksum(mut acc: u32) -> u16 {
    while (acc >> 16) != 0 {
        acc = (acc & 0xffff) + (acc >> 16);
    }
    !(acc as u16)
}

pub(crate) fn ipv4_header_checksum(header: &[u8]) -> u16 {
    finalize_checksum(checksum_acc(0, header))
}

pub(crate) fn ipv4_transport_checksum(
    src: [u8; 4],
    dst: [u8; 4],
    proto: u8,
    segment: &[u8],
    is_udp: bool,
) -> u16 {
    let mut pseudo = [0u8; 12];
    pseudo[0..4].copy_from_slice(&src);
    pseudo[4..8].copy_from_slice(&dst);
    pseudo[9] = proto;
    pseudo[10..12].copy_from_slice(&(segment.len() as u16).to_be_bytes());
    let acc = checksum_acc(checksum_acc(0, &pseudo), segment);
    let sum = finalize_checksum(acc);
    if is_udp && sum == 0 { 0xffff } else { sum }
}

pub(crate) fn ipv6_transport_checksum(
    src: [u8; 16],
    dst: [u8; 16],
    next_hdr: u8,
    segment: &[u8],
    is_udp: bool,
) -> u16 {
    let mut pseudo = [0u8; 40];
    pseudo[0..16].copy_from_slice(&src);
    pseudo[16..32].copy_from_slice(&dst);
    pseudo[32..36].copy_from_slice(&(segment.len() as u32).to_be_bytes());
    pseudo[39] = next_hdr;
    let acc = checksum_acc(checksum_acc(0, &pseudo), segment);
    let sum = finalize_checksum(acc);
    if is_udp && sum == 0 { 0xffff } else { sum }
}

pub(crate) fn build_ipv4_tcp_frame(mac: [u8; 6], dst: &mut [u8]) -> usize {
    const PAYLOAD: &[u8] = b"dwmac4-ipv4-tcp-csum";
    let ip_len: u16 = (20 + 20 + PAYLOAD.len()) as u16;
    let total = 14 + usize::from(ip_len);
    dst[..total].fill(0);
    // Ethernet header
    dst[0..6].copy_from_slice(&mac);
    dst[6..12].copy_from_slice(&mac);
    dst[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    // IPv4 header (checksum left 0x0000 for hardware insertion)
    dst[14] = 0x45;
    dst[16..18].copy_from_slice(&ip_len.to_be_bytes());
    dst[22] = 64;
    dst[23] = 6; // TCP
    dst[26..30].copy_from_slice(&[192, 168, 100, 2]);
    dst[30..34].copy_from_slice(&[192, 168, 100, 1]);
    // TCP header (checksum at offset 34+16 = 50 left 0x0000)
    dst[34..36].copy_from_slice(&12345u16.to_be_bytes());
    dst[36..38].copy_from_slice(&5201u16.to_be_bytes());
    dst[38..42].copy_from_slice(&0x0102_0304u32.to_be_bytes());
    dst[46] = 5 << 4; // data offset = 20 bytes
    dst[47] = 0x18; // PSH | ACK
    dst[48..50].copy_from_slice(&4096u16.to_be_bytes());
    dst[54..total].copy_from_slice(PAYLOAD);
    total
}

pub(crate) fn build_ipv4_udp_frame(mac: [u8; 6], dst: &mut [u8], initial_udp_csum: u16) -> usize {
    const PAYLOAD: &[u8] = b"dwmac4-ipv4-udp-csum-payload";
    let udp_len: u16 = (8 + PAYLOAD.len()) as u16;
    let ip_len: u16 = 20 + udp_len;
    let total = 14 + usize::from(ip_len);
    dst[..total].fill(0);
    dst[0..6].copy_from_slice(&mac);
    dst[6..12].copy_from_slice(&mac);
    dst[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    dst[14] = 0x45;
    dst[16..18].copy_from_slice(&ip_len.to_be_bytes());
    dst[22] = 64;
    dst[23] = 17; // UDP
    dst[26..30].copy_from_slice(&[192, 168, 100, 2]);
    dst[30..34].copy_from_slice(&[192, 168, 100, 1]);
    dst[34..36].copy_from_slice(&23456u16.to_be_bytes());
    dst[36..38].copy_from_slice(&19999u16.to_be_bytes());
    dst[38..40].copy_from_slice(&udp_len.to_be_bytes());
    dst[40..42].copy_from_slice(&initial_udp_csum.to_be_bytes());
    dst[42..total].copy_from_slice(PAYLOAD);
    total
}

pub(crate) fn build_ipv6_tcp_frame(mac: [u8; 6], dst: &mut [u8]) -> usize {
    const PAYLOAD: &[u8] = b"dwmac4-ipv6-tcp-csum";
    let tcp_len: u16 = (20 + PAYLOAD.len()) as u16;
    let total = 14 + 40 + usize::from(tcp_len);
    dst[..total].fill(0);
    dst[0..6].copy_from_slice(&mac);
    dst[6..12].copy_from_slice(&mac);
    dst[12..14].copy_from_slice(&0x86ddu16.to_be_bytes());
    dst[14] = 0x60; // IPv6
    dst[18..20].copy_from_slice(&tcp_len.to_be_bytes());
    dst[20] = 6; // TCP
    dst[21] = 64;
    dst[22..38].copy_from_slice(&[0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    dst[38..54].copy_from_slice(&[0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    dst[54..56].copy_from_slice(&34567u16.to_be_bytes());
    dst[56..58].copy_from_slice(&5201u16.to_be_bytes());
    dst[58..62].copy_from_slice(&0x1122_3344u32.to_be_bytes());
    dst[66] = 5 << 4;
    dst[67] = 0x18;
    dst[68..70].copy_from_slice(&4096u16.to_be_bytes());
    dst[74..total].copy_from_slice(PAYLOAD);
    total
}

pub(crate) fn build_ipv6_udp_frame(mac: [u8; 6], dst: &mut [u8]) -> usize {
    const PAYLOAD: &[u8] = b"dwmac4-ipv6-udp-csum";
    let udp_len: u16 = (8 + PAYLOAD.len()) as u16;
    let total = 14 + 40 + usize::from(udp_len);
    dst[..total].fill(0);
    dst[0..6].copy_from_slice(&mac);
    dst[6..12].copy_from_slice(&mac);
    dst[12..14].copy_from_slice(&0x86ddu16.to_be_bytes());
    dst[14] = 0x60;
    dst[18..20].copy_from_slice(&udp_len.to_be_bytes());
    dst[20] = 17; // UDP
    dst[21] = 64;
    dst[22..38].copy_from_slice(&[0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    dst[38..54].copy_from_slice(&[0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    dst[54..56].copy_from_slice(&45678u16.to_be_bytes());
    dst[56..58].copy_from_slice(&19999u16.to_be_bytes());
    dst[58..60].copy_from_slice(&udp_len.to_be_bytes());
    dst[62..total].copy_from_slice(PAYLOAD);
    total
}

#[cfg(feature = "tx-csum-selftest")]
struct LoopbackCase {
    name: &'static str,
    len: usize,
    checksum: Option<TxChecksumOffload>,
    expected_ip_csum: Option<u16>,
    expected_l4_csum: u16,
    l4_csum_offset: usize,
}

#[cfg(feature = "tx-csum-selftest")]
fn wait_dma_idle(regs: Regs) {
    for _ in 0..DMA_STOP_POLL_LIMIT {
        let tx_stopped = (regs.read(DMA_CHAN0_TX_CONTROL) & DMA_CONTROL_ST) == 0;
        let rx_stopped = (regs.read(DMA_CHAN0_RX_CONTROL) & DMA_CONTROL_SR) == 0;
        let dma_idle = (regs.read(DMA_DEBUG_STATUS0) & DMA_DEBUG_STATUS0_CH0_ACTIVE_MASK) == 0;
        if tx_stopped && rx_stopped && dma_idle {
            return;
        }
        spin_loop();
    }
}

#[cfg(feature = "tx-csum-selftest")]
pub(crate) fn run_tx_checksum_loopback_selftest(
    regs: Regs,
    mdio: MdioBus,
    phy_addr: u8,
    dma: &DeviceDma,
    tx_desc: &mut CoherentArray<DmaDesc>,
    rx_desc: &mut CoherentArray<DmaDesc>,
    mac: [u8; 6],
) {
    let Ok(mut tx_buf) = dma.coherent_array_zero_with_align::<u8>(LOOPBACK_BUF_LEN, DMA_ALIGN)
    else {
        warn!("dwmac4: tx-csum-selftest skipped (TX coherent buffer alloc failed)");
        return;
    };
    let Ok(mut rx_buf) = dma.coherent_array_zero_with_align::<u8>(LOOPBACK_BUF_LEN, DMA_ALIGN)
    else {
        warn!("dwmac4: tx-csum-selftest skipped (RX coherent buffer alloc failed)");
        return;
    };

    let tx_ring_addr = tx_desc.dma_addr().as_u64();
    let rx_ring_addr = rx_desc.dma_addr().as_u64();
    let tx_base_lo = tx_ring_addr as u32;
    let rx_base_lo = rx_ring_addr as u32;

    let saved_cfg = regs.read(GMAC_CONFIG);
    let saved_filter = regs.read(GMAC_PACKET_FILTER);
    let saved_bmcr = mdio.read(phy_addr, MII_BMCR).ok();

    // Put external RGMII PHY into IEEE 802.3 1000 Mbps full-duplex near-end PCS loopback
    // (`BMCR = 0x4140`) so the PHY drives RXC back into the MAC while looping TXD -> RXD.
    if let Err(err) = mdio.write(phy_addr, MII_BMCR, BMCR_LOOPBACK_1000M_FD) {
        warn!("dwmac4: tx-csum-selftest skipped (MDIO BMCR loopback write failed: {err})");
        return;
    }
    for _ in 0..500_000 {
        spin_loop();
    }

    // Force MAC to 1000 Mbps full-duplex and promiscuous capture with IRQs masked.
    regs.disable_all_irqs();
    regs.write(
        GMAC_PACKET_FILTER,
        GMAC_PACKET_FILTER_PR | GMAC_PACKET_FILTER_PM | GMAC_PACKET_FILTER_RA,
    );
    regs.write(
        GMAC_CONFIG,
        (saved_cfg & !(GMAC_CONFIG_PS | GMAC_CONFIG_FES))
            | GMAC_CONFIG_DM
            | GMAC_CONFIG_TE
            | GMAC_CONFIG_RE,
    );
    regs.write(
        DMA_CHAN0_TX_CONTROL,
        regs.read(DMA_CHAN0_TX_CONTROL) | DMA_CONTROL_ST,
    );
    regs.write(
        DMA_CHAN0_RX_CONTROL,
        regs.read(DMA_CHAN0_RX_CONTROL) | DMA_CONTROL_SR,
    );
    regs.commit();

    let mut scratch = [0u8; LOOPBACK_BUF_LEN];
    let mut passed = 0usize;
    let total_cases = 5usize;

    for idx in 0..total_cases {
        scratch.fill(0);
        let case = match idx {
            0 => {
                let len = build_ipv4_tcp_frame(mac, &mut scratch);
                let exp_ip = ipv4_header_checksum(&scratch[14..34]);
                let exp_l4 = ipv4_transport_checksum(
                    [192, 168, 100, 2],
                    [192, 168, 100, 1],
                    6,
                    &scratch[34..len],
                    false,
                );
                LoopbackCase {
                    name: "ipv4-tcp-cic-full",
                    len,
                    checksum: Some(TxChecksumOffload {
                        network: TxNetworkProtocol::Ipv4,
                        transport: TxTransportProtocol::Tcp,
                        transport_offset: 34,
                    }),
                    expected_ip_csum: Some(exp_ip),
                    expected_l4_csum: exp_l4,
                    l4_csum_offset: 50,
                }
            }
            1 => {
                let len = build_ipv4_udp_frame(mac, &mut scratch, 0);
                let exp_ip = ipv4_header_checksum(&scratch[14..34]);
                let exp_l4 = ipv4_transport_checksum(
                    [192, 168, 100, 2],
                    [192, 168, 100, 1],
                    17,
                    &scratch[34..len],
                    true,
                );
                LoopbackCase {
                    name: "ipv4-udp-cic-full",
                    len,
                    checksum: Some(TxChecksumOffload {
                        network: TxNetworkProtocol::Ipv4,
                        transport: TxTransportProtocol::Udp,
                        transport_offset: 34,
                    }),
                    expected_ip_csum: Some(exp_ip),
                    expected_l4_csum: exp_l4,
                    l4_csum_offset: 40,
                }
            }
            2 => {
                let len = build_ipv6_tcp_frame(mac, &mut scratch);
                let exp_l4 = ipv6_transport_checksum(
                    [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2],
                    [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
                    6,
                    &scratch[54..len],
                    false,
                );
                LoopbackCase {
                    name: "ipv6-tcp-cic-full",
                    len,
                    checksum: Some(TxChecksumOffload {
                        network: TxNetworkProtocol::Ipv6,
                        transport: TxTransportProtocol::Tcp,
                        transport_offset: 54,
                    }),
                    expected_ip_csum: None,
                    expected_l4_csum: exp_l4,
                    l4_csum_offset: 70,
                }
            }
            3 => {
                let len = build_ipv6_udp_frame(mac, &mut scratch);
                let exp_l4 = ipv6_transport_checksum(
                    [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2],
                    [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
                    17,
                    &scratch[54..len],
                    true,
                );
                LoopbackCase {
                    name: "ipv6-udp-cic-full",
                    len,
                    checksum: Some(TxChecksumOffload {
                        network: TxNetworkProtocol::Ipv6,
                        transport: TxTransportProtocol::Udp,
                        transport_offset: 54,
                    }),
                    expected_ip_csum: None,
                    expected_l4_csum: exp_l4,
                    l4_csum_offset: 60,
                }
            }
            _ => {
                let len = build_ipv4_udp_frame(mac, &mut scratch, 0x1234);
                let ip_csum = ipv4_header_checksum(&scratch[14..34]);
                scratch[24..26].copy_from_slice(&ip_csum.to_be_bytes());
                LoopbackCase {
                    name: "ipv4-udp-cic-none-preserve",
                    len,
                    checksum: None,
                    expected_ip_csum: Some(ip_csum),
                    expected_l4_csum: 0x1234,
                    l4_csum_offset: 40,
                }
            }
        };

        for (i, &b) in scratch[..case.len].iter().enumerate() {
            tx_buf.set_cpu(i, b);
        }
        for i in 0..LOOPBACK_BUF_LEN {
            rx_buf.set_cpu(i, 0);
        }

        let rx_d = DmaDesc::new_rx_cpu(rx_buf.dma_addr().as_u64(), true);
        rx_desc.set_cpu(idx, rx_d);
        wmb();
        rx_desc.set_cpu(idx, rx_d.with_rx_own());
        regs.write(
            DMA_CHAN0_RX_END_ADDR,
            rx_base_lo.wrapping_add(((idx + 1) * 16) as u32),
        );

        let tx_d = DmaDesc::new_tx_cpu_with_checksum(
            tx_buf.dma_addr().as_u64(),
            case.len,
            true,
            case.checksum,
        );
        tx_desc.set_cpu(idx, tx_d);
        wmb();
        tx_desc.set_cpu(idx, tx_d.with_tx_own());
        regs.write(
            DMA_CHAN0_TX_END_ADDR,
            tx_base_lo.wrapping_add(((idx + 1) * 16) as u32),
        );

        let mut received = None;
        for _ in 0..LOOPBACK_POLL_LIMIT {
            if let Some(d) = rx_desc.read_cpu(idx)
                && !d.is_owned_by_hw()
            {
                rmb();
                received = Some(d);
                break;
            }
            spin_loop();
        }

        let Some(done_rx) = received else {
            warn!(
                "dwmac4: tx-csum-selftest FAIL [{}] timeout waiting loopback RX (dma_status={:#x})",
                case.name,
                regs.read(DMA_CHAN0_STATUS)
            );
            break;
        };

        let rx_len = done_rx.rx_frame_len().saturating_sub(ETH_FCS_LEN);
        if !done_rx.rx_is_valid_frame() || rx_len < case.len {
            warn!(
                "dwmac4: tx-csum-selftest FAIL [{}] invalid RX desc={:#x} len={rx_len} \
                 expected>={}",
                case.name, done_rx.des3, case.len
            );
            break;
        }

        let mut got = [0u8; LOOPBACK_BUF_LEN];
        for (i, slot) in got[..case.len].iter_mut().enumerate() {
            *slot = rx_buf.read_cpu(i).unwrap_or(0);
        }

        let got_l4 = u16::from_be_bytes([got[case.l4_csum_offset], got[case.l4_csum_offset + 1]]);
        let ip_ok = match case.expected_ip_csum {
            Some(exp_ip) => {
                let got_ip = u16::from_be_bytes([got[24], got[25]]);
                if got_ip != exp_ip {
                    warn!(
                        "dwmac4: tx-csum-selftest FAIL [{}] IPv4 csum got={got_ip:#06x} \
                         expected={exp_ip:#06x}",
                        case.name
                    );
                    false
                } else {
                    true
                }
            }
            None => true,
        };

        if ip_ok && got_l4 == case.expected_l4_csum {
            passed += 1;
            info!(
                "dwmac4: tx-csum-selftest PASS [{}] len={rx_len} ip_csum={:#06x?} \
                 l4_csum={got_l4:#06x}",
                case.name,
                case.expected_ip_csum
                    .map(|_| u16::from_be_bytes([got[24], got[25]])),
            );
        } else if ip_ok {
            warn!(
                "dwmac4: tx-csum-selftest FAIL [{}] L4 csum got={got_l4:#06x} expected={:#06x}",
                case.name, case.expected_l4_csum
            );
        }
    }

    info!("dwmac4: tx-csum-selftest summary: {passed}/{total_cases} passed");

    // Stop DMA, restore PHY BMCR and normal MAC config/filter, and reset ring descriptors to 0.
    regs.write(
        DMA_CHAN0_TX_CONTROL,
        regs.read(DMA_CHAN0_TX_CONTROL) & !DMA_CONTROL_ST,
    );
    regs.write(
        DMA_CHAN0_RX_CONTROL,
        regs.read(DMA_CHAN0_RX_CONTROL) & !DMA_CONTROL_SR,
    );
    regs.write(GMAC_CONFIG, saved_cfg & !(GMAC_CONFIG_TE | GMAC_CONFIG_RE));
    regs.write(GMAC_PACKET_FILTER, saved_filter);
    regs.commit();
    wait_dma_idle(regs);

    if let Some(bmcr) = saved_bmcr {
        let restore = if bmcr & BMCR_ANENABLE != 0 {
            bmcr | BMCR_ANRESTART
        } else {
            bmcr
        };
        let _ = mdio.write(phy_addr, MII_BMCR, restore);
    }

    for i in 0..RING_SIZE {
        tx_desc.set_cpu(i, DmaDesc::empty());
        rx_desc.set_cpu(i, DmaDesc::empty());
    }
    wmb();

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
}
