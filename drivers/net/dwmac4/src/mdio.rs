use crate::{
    Error, Result,
    regs::{GMAC_MDIO_ADDR, GMAC_MDIO_DATA, Regs},
};

const MII_ADDR_GBUSY: u32 = 1 << 0;
const MII_GMAC4_WRITE: u32 = 1 << 2;
const MII_GMAC4_READ: u32 = 3 << 2;
const MII_DATA_MASK: u32 = 0xffff;
const MII_PA_SHIFT: u32 = 21;
const MII_REG_SHIFT: u32 = 16;
const MII_CR_SHIFT: u32 = 8;

const MDIO_POLL_LIMIT: usize = 100_000;

/// Select the DWMAC `GMII_Address` CSR clock divider code (`CR`) from `clk_csr_i` Hz.
pub const fn csr_clock_range(csr_clk_hz: u32) -> u32 {
    if csr_clk_hz >= 500_000_000 {
        0x7 // clk_csr_i / 324
    } else if csr_clk_hz >= 300_000_000 {
        0x6 // clk_csr_i / 204
    } else if csr_clk_hz >= 250_000_000 {
        0x5 // clk_csr_i / 124
    } else if csr_clk_hz >= 150_000_000 {
        0x4 // clk_csr_i / 102
    } else if csr_clk_hz >= 100_000_000 {
        0x1 // clk_csr_i / 62
    } else if csr_clk_hz >= 60_000_000 {
        0x0 // clk_csr_i / 42
    } else if csr_clk_hz >= 35_000_000 {
        0x3 // clk_csr_i / 26
    } else {
        0x2 // clk_csr_i / 16
    }
}

#[derive(Clone, Copy)]
pub struct MdioBus {
    regs: Regs,
    csr_cr: u32,
}

impl MdioBus {
    pub const fn new(regs: Regs, csr_clk_hz: u32) -> Self {
        Self {
            regs,
            csr_cr: csr_clock_range(csr_clk_hz),
        }
    }

    fn wait_idle(self) -> Result<()> {
        for _ in 0..MDIO_POLL_LIMIT {
            if self.regs.read(GMAC_MDIO_ADDR) & MII_ADDR_GBUSY == 0 {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(Error::MdioTimeout)
    }

    pub fn read(self, phy_addr: u8, reg: u8) -> Result<u16> {
        self.wait_idle()?;
        let addr = (u32::from(phy_addr & 0x1f) << MII_PA_SHIFT)
            | (u32::from(reg & 0x1f) << MII_REG_SHIFT)
            | (self.csr_cr << MII_CR_SHIFT)
            | MII_GMAC4_READ
            | MII_ADDR_GBUSY;
        self.regs.write(GMAC_MDIO_DATA, 0);
        self.regs.write(GMAC_MDIO_ADDR, addr);
        self.wait_idle()?;
        Ok((self.regs.read(GMAC_MDIO_DATA) & MII_DATA_MASK) as u16)
    }

    pub fn write(self, phy_addr: u8, reg: u8, value: u16) -> Result<()> {
        self.wait_idle()?;
        let addr = (u32::from(phy_addr & 0x1f) << MII_PA_SHIFT)
            | (u32::from(reg & 0x1f) << MII_REG_SHIFT)
            | (self.csr_cr << MII_CR_SHIFT)
            | MII_GMAC4_WRITE
            | MII_ADDR_GBUSY;
        self.regs.write(GMAC_MDIO_DATA, u32::from(value));
        self.regs.write(GMAC_MDIO_ADDR, addr);
        self.wait_idle()
    }
}
