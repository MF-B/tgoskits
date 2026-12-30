use rdif_eth::TxChecksumOffload;

/// Normal TX/RX descriptor for DWMAC 4.x/5.x ring mode (16 bytes, little-endian).
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DmaDesc {
    pub des0: u32,
    pub des1: u32,
    pub des2: u32,
    pub des3: u32,
}

const _: () = assert!(size_of::<DmaDesc>() == 16);

// TX TDES2 read format
pub const TDES2_BUFFER1_SIZE_MASK: u32 = 0x3fff;
pub const TDES2_INTERRUPT_ON_COMPLETION: u32 = 1 << 31;

// TX TDES3 read/write-back format
pub const TDES3_PACKET_SIZE_MASK: u32 = 0x7fff;
pub const TDES3_ERROR_SUMMARY: u32 = 1 << 15;
pub const TDES3_CIC_SHIFT: u32 = 16;
pub const TDES3_CIC_MASK: u32 = 0x3 << TDES3_CIC_SHIFT;
pub const TDES3_CIC_DISABLED: u32 = 0;
pub const TDES3_CIC_IP_HEADER: u32 = 1 << TDES3_CIC_SHIFT;
pub const TDES3_CIC_IP_AND_PAYLOAD: u32 = 2 << TDES3_CIC_SHIFT;
pub const TDES3_CIC_FULL: u32 = 3 << TDES3_CIC_SHIFT;
pub const TDES3_LAST_DESCRIPTOR: u32 = 1 << 28;
pub const TDES3_FIRST_DESCRIPTOR: u32 = 1 << 29;
pub const TDES3_OWN: u32 = 1 << 31;

// RX RDES3 read format
pub const RDES3_BUFFER1_VALID_ADDR: u32 = 1 << 24;
pub const RDES3_INT_ON_COMPLETION_EN: u32 = 1 << 30;
pub const RDES3_OWN: u32 = 1 << 31;

// RX RDES3 write-back format
pub const RDES3_PACKET_SIZE_MASK: u32 = 0x7fff;
pub const RDES3_ERROR_SUMMARY: u32 = 1 << 15;
pub const RDES3_LAST_DESCRIPTOR: u32 = 1 << 28;
pub const RDES3_FIRST_DESCRIPTOR: u32 = 1 << 29;
pub const RDES3_CONTEXT_DESCRIPTOR: u32 = 1 << 30;

impl DmaDesc {
    pub const fn empty() -> Self {
        Self {
            des0: 0,
            des1: 0,
            des2: 0,
            des3: 0,
        }
    }

    pub fn new_tx_cpu(bus_addr: u64, len: usize, interrupt_on_completion: bool) -> Self {
        Self::new_tx_cpu_with_checksum(bus_addr, len, interrupt_on_completion, None)
    }

    pub fn new_tx_cpu_with_checksum(
        bus_addr: u64,
        len: usize,
        interrupt_on_completion: bool,
        checksum: Option<TxChecksumOffload>,
    ) -> Self {
        let len_u32 = (len as u32) & TDES2_BUFFER1_SIZE_MASK;
        let des2 = if interrupt_on_completion {
            len_u32 | TDES2_INTERRUPT_ON_COMPLETION
        } else {
            len_u32
        };
        let mut des3 = ((len as u32) & TDES3_PACKET_SIZE_MASK)
            | TDES3_FIRST_DESCRIPTOR
            | TDES3_LAST_DESCRIPTOR;
        if checksum.is_some() {
            des3 |= TDES3_CIC_FULL;
        }
        Self {
            des0: (bus_addr as u32).to_le(),
            des1: ((bus_addr >> 32) as u32).to_le(),
            des2: des2.to_le(),
            des3: des3.to_le(),
        }
    }

    pub const fn with_tx_ioc(mut self) -> Self {
        let raw = u32::from_le(self.des2) | TDES2_INTERRUPT_ON_COMPLETION;
        self.des2 = raw.to_le();
        self
    }

    pub const fn with_tx_own(mut self) -> Self {
        let raw = u32::from_le(self.des3) | TDES3_OWN;
        self.des3 = raw.to_le();
        self
    }

    pub fn new_rx_cpu(bus_addr: u64, enable_ioc: bool) -> Self {
        let mut des3 = RDES3_BUFFER1_VALID_ADDR;
        if enable_ioc {
            des3 |= RDES3_INT_ON_COMPLETION_EN;
        }
        Self {
            des0: (bus_addr as u32).to_le(),
            des1: ((bus_addr >> 32) as u32).to_le(),
            des2: 0,
            des3: des3.to_le(),
        }
    }

    pub const fn with_rx_own(mut self) -> Self {
        let raw = u32::from_le(self.des3) | RDES3_OWN;
        self.des3 = raw.to_le();
        self
    }

    pub const fn is_owned_by_hw(self) -> bool {
        u32::from_le(self.des3) & RDES3_OWN != 0
    }

    pub const fn tx_has_error(self) -> bool {
        u32::from_le(self.des3) & TDES3_ERROR_SUMMARY != 0
    }

    pub const fn rx_is_valid_frame(self) -> bool {
        const REQUIRED: u32 = RDES3_FIRST_DESCRIPTOR | RDES3_LAST_DESCRIPTOR;
        const FORBIDDEN: u32 = RDES3_CONTEXT_DESCRIPTOR | RDES3_ERROR_SUMMARY;
        let des3 = u32::from_le(self.des3);
        (des3 & (REQUIRED | FORBIDDEN)) == REQUIRED
    }

    pub const fn rx_frame_len(self) -> usize {
        (u32::from_le(self.des3) & RDES3_PACKET_SIZE_MASK) as usize
    }
}
