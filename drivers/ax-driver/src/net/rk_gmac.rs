use alloc::{format, sync::Arc};
use core::time::Duration;

use dwmac4::{
    AxiConfig, Dwmac4, Dwmac4Config, PhyMode, PlatformMacHook, is_valid_mac,
    regs::{DWMAC4_MIN_MMIO_SIZE, GMAC_ADDR0_HIGH, GMAC_ADDR0_LOW},
};
use fdt_edit::{Fdt, NodeType, Phandle};
use log::{debug, info, warn};
use mmio_api::Mmio;
use rdif_pinctrl::{
    ConfigSetting, FunctionId, GroupId, Interface as _, MuxSetting, MuxValue, PinConfig, PinId,
    PinctrlDevice,
};
use rdrive::{
    probe::{
        OnProbeError,
        fdt::{FdtInfo, ResourcePrepareConfig, clock_lines},
    },
    register::ProbeFdt,
};

use crate::{binding_info_from_fdt, net::ProbeFdtNet, soc::rockchip::pinctrl::gpio_bank_index};

const DRIVER_NAME: &str = "rk3576-gmac";
const GMAC0_ADDR: u64 = 0x2a22_0000;
const GMAC1_ADDR: u64 = 0x2a23_0000;

const STMMACETH_RATE_HZ: u64 = 125_000_000;
const PHY_REFCLK_RATE_HZ: u64 = 25_000_000;
const DEFAULT_PCLK_RATE_HZ: u32 = 100_000_000;
const DEFAULT_MAC_ADDRESS: [u8; 6] = [0x4a, 0xff, 0xa8, 0x35, 0xfb, 0x5d];

// RK3576 SDGMAC_GRF registers
const RK3576_GRF_GMAC_CON0: usize = 0x0020;
const RK3576_GRF_GMAC_CON1: usize = 0x0024;

// RK3576 IOC_GRF (php_grf) RGMII delay registers
const RK3576_VCCIO0_1_3_IOC_CON2: usize = 0x6408;
const RK3576_VCCIO0_1_3_IOC_CON4: usize = 0x6410;

#[inline]
const fn grf_bit(nr: u32) -> u32 {
    (1 << nr) | (1 << (nr + 16))
}

#[inline]
const fn grf_clr_bit(nr: u32) -> u32 {
    1 << (nr + 16)
}

#[inline]
const fn grf_field(hi: u32, lo: u32, val: u32) -> u32 {
    let width = hi - lo + 1;
    let mask = (1u32 << width) - 1;
    ((mask << lo) << 16) | ((val & mask) << lo)
}

const RK3576_GMAC_RGMII_MODE: u32 = grf_clr_bit(3);
const RK3576_GMAC_RMII_MODE: u32 = grf_bit(3);
const RK3576_GMAC_CLK_SELECT_IO: u32 = grf_bit(7);
const RK3576_GMAC_CLK_SELECT_CRU: u32 = grf_clr_bit(7);
const RK3576_GMAC_CLK_RMII_NOGATE: u32 = grf_clr_bit(4);
const RK3576_GMAC_CLK_RGMII_DIV1: u32 = grf_clr_bit(6) | grf_clr_bit(5);
const RK3576_GMAC_CLK_RGMII_DIV5: u32 = grf_bit(6) | grf_bit(5);
const RK3576_GMAC_CLK_RGMII_DIV50: u32 = grf_bit(6) | grf_clr_bit(5);

struct Rk3576MacHook {
    id: usize,
    grf: Arc<Mmio>,
}

impl Rk3576MacHook {
    fn gmac_con_offset(&self) -> usize {
        if self.id == 1 {
            RK3576_GRF_GMAC_CON1
        } else {
            RK3576_GRF_GMAC_CON0
        }
    }

    fn write_grf(&self, val: u32) {
        self.grf.write::<u32>(self.gmac_con_offset(), val);
    }
}

impl PlatformMacHook for Rk3576MacHook {
    fn on_link_change(&self, speed_mbps: u32, _full_duplex: bool) {
        let val = match speed_mbps {
            1000 => RK3576_GMAC_CLK_RGMII_DIV1,
            100 => RK3576_GMAC_CLK_RGMII_DIV5,
            10 => RK3576_GMAC_CLK_RGMII_DIV50,
            _ => return,
        };
        self.write_grf(val);
    }
}

crate::model_register!(
    name: "Rockchip RK3576 GMAC",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Fdt {
        compatibles: &["rockchip,rk3576-gmac"],
        on_probe: probe,
    }],
);

fn probe(probe: ProbeFdt<'_>) -> Result<(), OnProbeError> {
    let info = probe.info();
    let binding = binding_info_from_fdt(info)?;
    if binding.irq().is_none() {
        return Err(OnProbeError::other(format!(
            "[{}] RK3576 GMAC requires an interrupt binding",
            info.node.name()
        )));
    }

    let fdt = rdrive::fdt_ref().ok_or_else(|| OnProbeError::other("live FDT unavailable"))?;

    let reg = info
        .node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(format!("[{}] has no reg", info.node.name())))?;
    let id = match reg.address {
        GMAC0_ADDR => 0usize,
        GMAC1_ADDR => 1usize,
        other => {
            return Err(OnProbeError::other(format!(
                "[{}] unsupported RK3576 GMAC base {other:#x}",
                info.node.name()
            )));
        }
    };
    let mmio_size = usize::try_from(reg.size.unwrap_or(0x10000))
        .map_err(|_| OnProbeError::other("GMAC register aperture overflow"))?;
    if mmio_size < DWMAC4_MIN_MMIO_SIZE {
        return Err(OnProbeError::other(format!(
            "[{}] GMAC aperture {mmio_size:#x} < {DWMAC4_MIN_MMIO_SIZE:#x}",
            info.node.name()
        )));
    }

    // 1. Power domains, clocks, and reset.
    let res_report = info.prepare_resources(
        ResourcePrepareConfig::default()
            .with_power_domains()
            .with_named_clock_rate("pclk_mac"),
    )?;
    let pclk_hz = res_report
        .clock_rate("pclk_mac")
        .and_then(|r| u32::try_from(r).ok())
        .unwrap_or(DEFAULT_PCLK_RATE_HZ);

    if let Some(stmmac_clk) = info.find_optional_clock_line_by_name("stmmaceth")? {
        let _ = stmmac_clk.set_rate(STMMACETH_RATE_HZ);
    }

    // 2. Pin multiplexing (includes eth0m0_rgmii / miim / 25M refclk output).
    apply_pinctrl(fdt, info)?;

    // 3. Map SDGMAC_GRF and PHP_GRF (IOC_GRF), enabling GRF clock first.
    let grf_node = phandle_node(fdt, info, "rockchip,grf")?;
    for clk in clock_lines(grf_node)? {
        clk.enable()?;
    }
    let grf = Arc::new(map_node_mmio(grf_node, 0x1000)?);
    let php_grf_node = phandle_node(fdt, info, "rockchip,php_grf")?;
    let php_grf = map_node_mmio(php_grf_node, 0xc000)?;

    // 4. Parse PHY handle, address, mode, and optional PHY clock (25 MHz out).
    let (phy_addr, phy_node) = resolve_phy(fdt, info)?;
    if let Some(phy_node) = phy_node {
        for clk in clock_lines(phy_node)? {
            clk.enable()?;
            let _ = clk.set_rate(PHY_REFCLK_RATE_HZ);
        }
    }

    let phy_mode = parse_phy_mode(info);
    let clock_input = parse_clock_input(info);
    let tx_delay = prop_u32(info, "tx_delay").unwrap_or(0x30) as i32;
    let rx_delay = prop_u32(info, "rx_delay").unwrap_or(0x10) as i32;

    let hook = Arc::new(Rk3576MacHook {
        id,
        grf: Arc::clone(&grf),
    });
    configure_rk3576_grf(&hook, &php_grf, phy_mode, clock_input, tx_delay, rx_delay);

    // 5. Hardware reset external PHY (snps,reset-gpio) BEFORE DWMAC DMA reset so RXC is alive.
    reset_external_phy(fdt, info)?;

    // 6. Map MAC MMIO and resolve MAC address before reset wipes state.
    let mmio = axklib::mmio::ioremap((reg.address as usize).into(), mmio_size)
        .map_err(|err| OnProbeError::other(format!("failed to map GMAC MMIO: {err}")))?;
    let mac_address = resolve_mac_address(fdt, info, &mmio);

    let axi = parse_axi_config(fdt, info);
    let dev = Dwmac4::new(
        mmio,
        axklib::dma::device(dma_api::DmaDeviceInfo::new(
            dma_api::DmaDomainId::Direct,
            crate::binding_resolver::dma_coherency_from_fdt(info),
            dma_api::DmaConstraints::new(u64::MAX),
        )),
        Dwmac4Config {
            mac_address,
            phy_addr,
            phy_mode,
            csr_clk_hz: pclk_hz,
            stmmac_clk_hz: STMMACETH_RATE_HZ as u32,
            axi,
            platform_hook: Some(hook),
        },
    )
    .map_err(|err| OnProbeError::other(format!("failed to initialize RK3576 GMAC{id}: {err}")))?;

    probe.register_net(DRIVER_NAME, dev)?;
    info!(
        "rk3576-gmac{id}: registered at {:#x} MAC={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        reg.address,
        mac_address[0],
        mac_address[1],
        mac_address[2],
        mac_address[3],
        mac_address[4],
        mac_address[5],
    );
    Ok(())
}

fn configure_rk3576_grf(
    hook: &Rk3576MacHook,
    php_grf: &Mmio,
    phy_mode: PhyMode,
    clock_input: bool,
    tx_delay: i32,
    rx_delay: i32,
) {
    let clksel = if clock_input {
        RK3576_GMAC_CLK_SELECT_IO
    } else {
        RK3576_GMAC_CLK_SELECT_CRU
    };
    hook.write_grf(clksel | RK3576_GMAC_CLK_RMII_NOGATE);

    if phy_mode == PhyMode::Rmii {
        hook.write_grf(RK3576_GMAC_RMII_MODE);
        return;
    }

    hook.write_grf(RK3576_GMAC_RGMII_MODE | RK3576_GMAC_CLK_RGMII_DIV1);

    let (eff_tx, eff_rx) = match phy_mode {
        PhyMode::Rgmii => (tx_delay, rx_delay),
        PhyMode::RgmiiId => (0, 0),
        PhyMode::RgmiiRxId => (tx_delay, 0),
        PhyMode::RgmiiTxId => (0, rx_delay),
        PhyMode::Rmii => (0, 0),
    };

    let ioc_con = if hook.id == 1 {
        RK3576_VCCIO0_1_3_IOC_CON4
    } else {
        RK3576_VCCIO0_1_3_IOC_CON2
    };

    let enable_val = (if eff_tx > 0 {
        grf_bit(7)
    } else {
        grf_clr_bit(7)
    }) | (if eff_rx > 0 {
        grf_bit(15)
    } else {
        grf_clr_bit(15)
    });
    let delay_val = grf_field(6, 0, eff_tx.max(0) as u32) | grf_field(14, 8, eff_rx.max(0) as u32);

    // Program both m0 and m1 delay registers in php_grf per Linux dwmac-rk.
    php_grf.write::<u32>(ioc_con, enable_val);
    php_grf.write::<u32>(ioc_con + 4, enable_val);
    php_grf.write::<u32>(ioc_con, delay_val);
    php_grf.write::<u32>(ioc_con + 4, delay_val);
    debug!(
        "rk3576-gmac{}: GRF RGMII configured (mode={phy_mode:?}, clk_in={clock_input}, \
         tx_delay={eff_tx:#x}, rx_delay={eff_rx:#x})",
        hook.id
    );
}

fn apply_pinctrl(fdt: &Fdt, info: &FdtInfo<'_>) -> Result<(), OnProbeError> {
    let Some(pinctrl) = rdrive::get_one::<PinctrlDevice>() else {
        warn!(
            "[{}] PinctrlDevice missing; skip GMAC pinctrl",
            info.node.name()
        );
        return Ok(());
    };
    let mut pinctrl = pinctrl
        .lock()
        .map_err(|err| OnProbeError::other(format!("failed to lock PinctrlDevice: {err}")))?;
    pinctrl
        .apply_fdt_default_state(fdt, info.node.as_node())
        .map_err(|err| {
            OnProbeError::other(format!(
                "[{}] failed to apply GMAC pinctrl-0: {err}",
                info.node.name()
            ))
        })?;
    Ok(())
}

fn reset_external_phy(fdt: &Fdt, info: &FdtInfo<'_>) -> Result<(), OnProbeError> {
    let node = info.node.as_node();
    let Some(prop) = node.get_property("snps,reset-gpio") else {
        return Ok(());
    };
    let mut cells = prop.get_u32_iter();
    let (Some(phandle_raw), Some(pin)) = (cells.next(), cells.next()) else {
        return Err(OnProbeError::other("malformed snps,reset-gpio property"));
    };
    let gpio_node = fdt
        .get_by_phandle(Phandle::from(phandle_raw))
        .ok_or_else(|| OnProbeError::other("snps,reset-gpio controller not found"))?;
    let bank = gpio_bank_index(gpio_node.as_node())
        .ok_or_else(|| OnProbeError::other("snps,reset-gpio bank unknown"))?;
    let active_low = node.get_property("snps,reset-active-low").is_some()
        || cells.next().is_some_and(|flags| flags & 1 != 0);

    let (pre_us, assert_us, post_us) = match node.get_property("snps,reset-delays-us") {
        Some(delays) => {
            let mut it = delays.get_u32_iter();
            (
                it.next().unwrap_or(0),
                it.next().unwrap_or(20_000),
                it.next().unwrap_or(100_000),
            )
        }
        None => (0, 20_000, 100_000),
    };

    let pinctrl = rdrive::get_one::<PinctrlDevice>()
        .ok_or_else(|| OnProbeError::other("PinctrlDevice missing for PHY reset GPIO"))?;
    let mut pinctrl = pinctrl
        .lock()
        .map_err(|err| OnProbeError::other(format!("failed to lock PinctrlDevice: {err}")))?;

    let raw_pin = bank * 32 + pin;
    // Ensure pin is muxed as GPIO (function 0) and configured as output.
    pinctrl
        .apply_mux(&MuxSetting::new(
            GroupId::new(raw_pin),
            FunctionId::new(0),
            MuxValue::new(0),
        ))
        .map_err(|err| OnProbeError::other(format!("PHY reset GPIO mux failed: {err}")))?;
    let pin_id = PinId::new(raw_pin);
    pinctrl
        .apply_config(&ConfigSetting::pin(pin_id, PinConfig::OutputEnable(true)))
        .map_err(|err| OnProbeError::other(format!("PHY reset GPIO direction failed: {err}")))?;

    if pre_us > 0 {
        axklib::time::busy_wait(Duration::from_micros(u64::from(pre_us)));
    }
    let asserted_level = !active_low;
    pinctrl
        .apply_config(&ConfigSetting::pin(
            pin_id,
            PinConfig::OutputValue(asserted_level),
        ))
        .map_err(|err| OnProbeError::other(format!("PHY reset assert failed: {err}")))?;
    if assert_us > 0 {
        axklib::time::busy_wait(Duration::from_micros(u64::from(assert_us)));
    }
    pinctrl
        .apply_config(&ConfigSetting::pin(
            pin_id,
            PinConfig::OutputValue(!asserted_level),
        ))
        .map_err(|err| OnProbeError::other(format!("PHY reset deassert failed: {err}")))?;
    if post_us > 0 {
        axklib::time::busy_wait(Duration::from_micros(u64::from(post_us)));
    }
    debug!(
        "rk3576-gmac: toggled PHY reset GPIO{bank}_{pin} (active_low={active_low}, \
         delays=({pre_us}, {assert_us}, {post_us}) us)"
    );
    Ok(())
}

fn resolve_phy<'a>(
    fdt: &'a Fdt,
    info: &FdtInfo<'_>,
) -> Result<(u8, Option<NodeType<'a>>), OnProbeError> {
    if let Some(phandle) = prop_u32(info, "phy-handle").map(Phandle::from)
        && let Some(phy_node) = fdt.get_by_phandle(phandle)
    {
        let addr = phy_node
            .as_node()
            .get_property("reg")
            .and_then(|p| p.get_u32())
            .unwrap_or(1) as u8;
        return Ok((addr, Some(phy_node)));
    }
    Ok((1, None))
}

fn resolve_mac_address(fdt: &Fdt, info: &FdtInfo<'_>, mmio: &Mmio) -> [u8; 6] {
    for prop_name in ["local-mac-address", "mac-address"] {
        if let Some(prop) = info.node.as_node().get_property(prop_name)
            && prop.data.len() >= 6
        {
            let mut mac = [0u8; 6];
            mac.copy_from_slice(&prop.data[..6]);
            if is_valid_mac(mac) {
                return mac;
            }
        }
    }

    // Preserve valid MAC pre-programmed by bootloader if present.
    let (hi, lo) = (
        mmio.read::<u32>(GMAC_ADDR0_HIGH),
        mmio.read::<u32>(GMAC_ADDR0_LOW),
    );
    let hw_mac = [
        (lo & 0xff) as u8,
        ((lo >> 8) & 0xff) as u8,
        ((lo >> 16) & 0xff) as u8,
        ((lo >> 24) & 0xff) as u8,
        (hi & 0xff) as u8,
        ((hi >> 8) & 0xff) as u8,
    ];
    if is_valid_mac(hw_mac) {
        return hw_mac;
    }

    if let Some(mac) = derive_mac_from_otp(fdt) {
        return mac;
    }

    DEFAULT_MAC_ADDRESS
}

fn derive_mac_from_otp(fdt: &Fdt) -> Option<[u8; 6]> {
    let otp_node = fdt
        .find_compatible(&["rockchip,rk3576-otp"])
        .into_iter()
        .next()?;
    for clk in clock_lines(otp_node).ok()? {
        let _ = clk.enable();
    }
    let otp_mmio = map_node_mmio(otp_node, 0x400).ok()?;
    // RK3576 OTP `id@a` is 16 bytes at offset 0x0a..0x1a.
    let mut words = [0u32; 4];
    for (i, w) in words.iter_mut().enumerate() {
        *w = otp_mmio.read::<u32>(0x0c + i * 4);
    }
    if words == [0; 4] || words == [u32::MAX; 4] {
        return None;
    }
    let mut hash = 0x811c_9dc5u32;
    for b in words.into_iter().flat_map(u32::to_le_bytes) {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let bytes = hash.to_le_bytes();
    let mac = [
        0x4a, // locally-administered unicast prefix
        0xff, bytes[0], bytes[1], bytes[2], bytes[3],
    ];
    is_valid_mac(mac).then_some(mac)
}

fn parse_axi_config(fdt: &Fdt, info: &FdtInfo<'_>) -> AxiConfig {
    let mut axi = AxiConfig {
        mixed_burst: info
            .node
            .as_node()
            .get_property("snps,mixed-burst")
            .is_some(),
        ..AxiConfig::default()
    };
    let Some(phandle) = prop_u32(info, "snps,axi-config").map(Phandle::from) else {
        return axi;
    };
    let Some(node) = fdt.get_by_phandle(phandle) else {
        return axi;
    };
    let node = node.as_node();
    if let Some(wr) = node
        .get_property("snps,wr_osr_lmt")
        .and_then(|p| p.get_u32())
    {
        axi.wr_osr_lmt = wr as u8;
    }
    if let Some(rd) = node
        .get_property("snps,rd_osr_lmt")
        .and_then(|p| p.get_u32())
    {
        axi.rd_osr_lmt = rd as u8;
    }
    if let Some(blen_prop) = node.get_property("snps,blen") {
        let mut mask = 0u32;
        for b in blen_prop.get_u32_iter() {
            mask |= match b {
                4 => 1 << 1,
                8 => 1 << 2,
                16 => 1 << 3,
                32 => 1 << 4,
                64 => 1 << 5,
                128 => 1 << 6,
                256 => 1 << 7,
                _ => 0,
            };
        }
        if mask != 0 {
            axi.blen_mask = mask;
        }
    }
    axi
}

fn parse_phy_mode(info: &FdtInfo<'_>) -> PhyMode {
    let mode = info
        .node
        .as_node()
        .get_property("phy-mode")
        .and_then(|p| p.as_str());
    match mode {
        Some("rgmii") => PhyMode::Rgmii,
        Some("rgmii-id") => PhyMode::RgmiiId,
        Some("rgmii-rxid") => PhyMode::RgmiiRxId,
        Some("rgmii-txid") => PhyMode::RgmiiTxId,
        Some("rmii") => PhyMode::Rmii,
        _ => PhyMode::RgmiiRxId,
    }
}

fn parse_clock_input(info: &FdtInfo<'_>) -> bool {
    info.node
        .as_node()
        .get_property("clock_in_out")
        .and_then(|p| p.as_str())
        .is_some_and(|v| v == "input")
}

fn prop_u32(info: &FdtInfo<'_>, name: &str) -> Option<u32> {
    info.node.as_node().get_property(name)?.get_u32()
}

fn phandle_node<'a>(
    fdt: &'a Fdt,
    info: &FdtInfo<'_>,
    prop_name: &str,
) -> Result<NodeType<'a>, OnProbeError> {
    let phandle = prop_u32(info, prop_name)
        .map(Phandle::from)
        .ok_or_else(|| {
            OnProbeError::other(format!("[{}] missing {prop_name}", info.node.name()))
        })?;
    fdt.get_by_phandle(phandle).ok_or_else(|| {
        OnProbeError::other(format!(
            "[{}] {prop_name} phandle {phandle:?} not found",
            info.node.name()
        ))
    })
}

fn map_node_mmio(node: NodeType<'_>, default_size: usize) -> Result<Mmio, OnProbeError> {
    let reg = node
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| OnProbeError::other(format!("[{}] missing reg", node.name())))?;
    let size = reg.size.map(|s| s as usize).unwrap_or(default_size);
    axklib::mmio::ioremap((reg.address as usize).into(), size)
        .map_err(|err| OnProbeError::other(format!("[{}] ioremap failed: {err}", node.name())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grf_helpers_encode_write_masks() {
        assert_eq!(RK3576_GMAC_RGMII_MODE, 1 << 19);
        assert_eq!(RK3576_GMAC_RMII_MODE, (1 << 3) | (1 << 19));
        assert_eq!(RK3576_GMAC_CLK_SELECT_CRU, 1 << 23);
        assert_eq!(RK3576_GMAC_CLK_SELECT_IO, (1 << 7) | (1 << 23));
        assert_eq!(RK3576_GMAC_CLK_RGMII_DIV1, (1 << 22) | (1 << 21));
        assert_eq!(
            RK3576_GMAC_CLK_RGMII_DIV5,
            (1 << 22) | (1 << 21) | (1 << 6) | (1 << 5)
        );
        assert_eq!(
            RK3576_GMAC_CLK_RGMII_DIV50,
            (1 << 22) | (1 << 21) | (1 << 6)
        );
        assert_eq!(grf_field(6, 0, 0x20), (0x7f << 16) | 0x20);
    }
}
