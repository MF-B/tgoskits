use log::{debug, info};

use crate::{PhyMode, Result, mdio::MdioBus};

const MII_BMCR: u8 = 0x00;
const MII_BMSR: u8 = 0x01;
const MII_PHYSID1: u8 = 0x02;
const MII_PHYSID2: u8 = 0x03;
const MII_ADVERTISE: u8 = 0x04;
const MII_LPA: u8 = 0x05;
const MII_CTRL1000: u8 = 0x09;
const MII_STAT1000: u8 = 0x0a;

const BMCR_ANENABLE: u16 = 1 << 12;
const BMCR_ANRESTART: u16 = 1 << 9;
const BMCR_FULLDPLX: u16 = 1 << 8;
const BMCR_SPEED100: u16 = 1 << 13;
const BMCR_SPEED1000: u16 = 1 << 6;

const BMSR_LSTATUS: u16 = 1 << 2;
const BMSR_ANEGCOMPLETE: u16 = 1 << 5;

const ADVERTISE_10FULL: u16 = 1 << 6;
const ADVERTISE_100HALF: u16 = 1 << 7;
const ADVERTISE_100FULL: u16 = 1 << 8;

const ADVERTISE_1000HALF: u16 = 1 << 8;
const ADVERTISE_1000FULL: u16 = 1 << 9;
const LPA_1000HALF: u16 = 1 << 10;
const LPA_1000FULL: u16 = 1 << 11;

// Realtek RTL8211F specifics (Linux drivers/net/phy/realtek/realtek_main.c)
const RTL_OUI_ID1: u16 = 0x001c;
const RTL_PAGE_SELECT: u8 = 0x1f;
const RTL8211F_RGMII_PAGE: u16 = 0xd08;
const RTL8211F_TXCR: u8 = 0x11;
const RTL8211F_TX_DELAY: u16 = 1 << 8;
const RTL8211F_RXCR: u8 = 0x15;
const RTL8211F_RX_DELAY: u16 = 1 << 3;
const RTL8211F_PHYSR_PAGE: u16 = 0xa43;
const RTL8211F_PHYSR: u8 = 0x1a;
const RTL_PHYSR_DUPLEX: u16 = 1 << 3;
const RTL_PHYSR_SPEED_LOW_MASK: u16 = 0x3 << 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PhyLinkState {
    pub up: bool,
    pub speed_mbps: u32,
    pub full_duplex: bool,
}

impl Default for PhyLinkState {
    fn default() -> Self {
        Self {
            up: false,
            speed_mbps: 1000,
            full_duplex: true,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PhyInfo {
    pub id: u32,
    pub is_realtek: bool,
}

pub fn init_phy(mdio: MdioBus, phy_addr: u8, phy_mode: PhyMode) -> Result<PhyInfo> {
    let id1 = mdio.read(phy_addr, MII_PHYSID1)?;
    let id2 = mdio.read(phy_addr, MII_PHYSID2)?;
    let id = (u32::from(id1) << 16) | u32::from(id2);
    let is_realtek = id1 == RTL_OUI_ID1;

    info!("dwmac4: PHY@{phy_addr} id={id:#010x} (realtek={is_realtek}, mode={phy_mode:?})");

    if is_realtek {
        configure_rtl8211f_rgmii_delay(mdio, phy_addr, phy_mode)?;
    }

    // Ensure auto-negotiation is enabled with 10/100/1000 advertised.
    let bmcr = mdio.read(phy_addr, MII_BMCR)?;
    if bmcr & BMCR_ANENABLE == 0 {
        mdio.write(phy_addr, MII_BMCR, bmcr | BMCR_ANENABLE | BMCR_ANRESTART)?;
    }

    Ok(PhyInfo { id, is_realtek })
}

fn configure_rtl8211f_rgmii_delay(mdio: MdioBus, phy_addr: u8, phy_mode: PhyMode) -> Result<()> {
    let (tx_dly, rx_dly) = match phy_mode {
        PhyMode::Rgmii => (0, 0),
        PhyMode::RgmiiRxId => (0, RTL8211F_RX_DELAY),
        PhyMode::RgmiiTxId => (RTL8211F_TX_DELAY, 0),
        PhyMode::RgmiiId => (RTL8211F_TX_DELAY, RTL8211F_RX_DELAY),
        PhyMode::Rmii => return Ok(()),
    };

    mdio.write(phy_addr, RTL_PAGE_SELECT, RTL8211F_RGMII_PAGE)?;
    let txcr = mdio.read(phy_addr, RTL8211F_TXCR)?;
    let new_txcr = (txcr & !RTL8211F_TX_DELAY) | tx_dly;
    if new_txcr != txcr {
        mdio.write(phy_addr, RTL8211F_TXCR, new_txcr)?;
    }

    let rxcr = mdio.read(phy_addr, RTL8211F_RXCR)?;
    let new_rxcr = (rxcr & !RTL8211F_RX_DELAY) | rx_dly;
    if new_rxcr != rxcr {
        mdio.write(phy_addr, RTL8211F_RXCR, new_rxcr)?;
    }
    mdio.write(phy_addr, RTL_PAGE_SELECT, 0)?;

    debug!(
        "dwmac4: RTL8211F delays configured txcr={new_txcr:#06x} rxcr={new_rxcr:#06x} \
         (mode={phy_mode:?})"
    );
    Ok(())
}

pub fn read_link_state(mdio: MdioBus, phy_addr: u8, is_realtek: bool) -> Result<PhyLinkState> {
    // BMSR link status bit is latched-low; read twice to observe live link state.
    let _ = mdio.read(phy_addr, MII_BMSR)?;
    let bmsr = mdio.read(phy_addr, MII_BMSR)?;
    if bmsr == 0xffff || (bmsr & BMSR_LSTATUS == 0) {
        return Ok(PhyLinkState {
            up: false,
            speed_mbps: 1000,
            full_duplex: true,
        });
    }

    if is_realtek {
        mdio.write(phy_addr, RTL_PAGE_SELECT, RTL8211F_PHYSR_PAGE)?;
        let physr = mdio.read(phy_addr, RTL8211F_PHYSR)?;
        mdio.write(phy_addr, RTL_PAGE_SELECT, 0)?;
        let (speed_mbps, valid) = match physr & RTL_PHYSR_SPEED_LOW_MASK {
            0x0000 => (10, true),
            0x0010 => (100, true),
            0x0020 => (1000, true),
            _ => (0, false),
        };
        if valid {
            return Ok(PhyLinkState {
                up: true,
                speed_mbps,
                full_duplex: physr & RTL_PHYSR_DUPLEX != 0,
            });
        }
    }

    let bmcr = mdio.read(phy_addr, MII_BMCR)?;
    if bmcr & BMCR_ANENABLE != 0 && bmsr & BMSR_ANEGCOMPLETE != 0 {
        let ctrl1000 = mdio.read(phy_addr, MII_CTRL1000)?;
        let stat1000 = mdio.read(phy_addr, MII_STAT1000)?;
        if (ctrl1000 & ADVERTISE_1000FULL != 0) && (stat1000 & LPA_1000FULL != 0) {
            return Ok(PhyLinkState {
                up: true,
                speed_mbps: 1000,
                full_duplex: true,
            });
        }
        if (ctrl1000 & ADVERTISE_1000HALF != 0) && (stat1000 & LPA_1000HALF != 0) {
            return Ok(PhyLinkState {
                up: true,
                speed_mbps: 1000,
                full_duplex: false,
            });
        }
        let common = mdio.read(phy_addr, MII_ADVERTISE)? & mdio.read(phy_addr, MII_LPA)?;
        if common & ADVERTISE_100FULL != 0 {
            return Ok(PhyLinkState {
                up: true,
                speed_mbps: 100,
                full_duplex: true,
            });
        }
        if common & ADVERTISE_100HALF != 0 {
            return Ok(PhyLinkState {
                up: true,
                speed_mbps: 100,
                full_duplex: false,
            });
        }
        if common & ADVERTISE_10FULL != 0 {
            return Ok(PhyLinkState {
                up: true,
                speed_mbps: 10,
                full_duplex: true,
            });
        }
        return Ok(PhyLinkState {
            up: true,
            speed_mbps: 10,
            full_duplex: false,
        });
    }

    let speed_mbps = if bmcr & BMCR_SPEED1000 != 0 {
        1000
    } else if bmcr & BMCR_SPEED100 != 0 {
        100
    } else {
        10
    };
    Ok(PhyLinkState {
        up: true,
        speed_mbps,
        full_duplex: bmcr & BMCR_FULLDPLX != 0,
    })
}
