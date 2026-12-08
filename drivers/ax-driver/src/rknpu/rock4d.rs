use alloc::format;
use core::time::Duration;

use axklib::{mmio::ioremap_raw, time::busy_wait};
use log::{info, warn};
use mmio_api::{MmioAddr, MmioRaw};
use rdrive::probe::{
    OnProbeError,
    fdt::{Fdt, FdtInfo, NodeType, Phandle, child_nodes, clock_lines, reset_lines},
};

use super::{NPU_CLOCK_NAME, NPU_SUPPLY};
use crate::soc::rockchip::polled_i2c::Rk3xI2c;

const FIXED_HZ: u64 = 800_000_000;
const BOOT_HZ: u64 = 198_000_000;
const PCLK_NPUTOP_ROOT: u32 = 239;

pub(super) fn configure_fixed_rate(info: &FdtInfo<'_>, boot_rate: u64) -> Result<(), OnProbeError> {
    let fdt = rdrive::fdt_ref().ok_or_else(|| OnProbeError::other("ROCK 4D FDT unavailable"))?;
    if !fdt
        .get_by_path("/")
        .is_some_and(|root| compatible(root, "radxa,rock-4d"))
    {
        return Ok(());
    }
    if boot_rate != BOOT_HZ {
        return Err(OnProbeError::other(format!(
            "ROCK 4D needs a {BOOT_HZ} Hz startup clock to prepare the NPU rail, got {boot_rate} \
             Hz"
        )));
    }
    let clock = info
        .find_clock_line_by_name(NPU_CLOCK_NAME)?
        .ok_or_else(|| OnProbeError::other("ROCK 4D NPU firmware clock missing"))?;
    let voltage = match prepare_working_point(fdt, info.node) {
        Ok(voltage) => voltage,
        Err(error) => {
            warn!("ROCK 4D NPU retaining {boot_rate} Hz: {error}");
            return Ok(());
        }
    };
    let request = clock.set_rate(FIXED_HZ);
    let actual = clock.rate()?;
    if actual == FIXED_HZ && request.is_ok() {
        info!("ROCK 4D NPU fixed clock: {actual} Hz, RK806 rail: {voltage} uV");
        return Ok(());
    }
    if actual != boot_rate {
        clock.set_rate(boot_rate)?;
        let restored = clock.rate()?;
        if restored != boot_rate {
            return Err(OnProbeError::other(format!(
                "ROCK 4D NPU clock rollback mismatch: requested {boot_rate} Hz, got {restored} Hz"
            )));
        }
    }
    warn!(
        "ROCK 4D NPU retaining {boot_rate} Hz after {FIXED_HZ} Hz request: {request:?}, read \
         {actual} Hz"
    );
    Ok(())
}

fn prepare_working_point(fdt: &Fdt, npu: NodeType<'_>) -> Result<u32, OnProbeError> {
    let table = referenced(fdt, npu, "operating-points-v2")?;
    let spec = otp_cell(fdt, table, "specification_serial_number")?;
    let calibration = otp_cell(fdt, table, "opp-info")?;
    let otp_node = spec
        .parent()
        .filter(|node| compatible(*node, "rockchip,rk3576-otp"))
        .ok_or_else(|| OnProbeError::other("ROCK 4D NPU specification cell lacks RK3576 OTP"))?;
    if calibration.parent().map(|parent| parent.id()) != Some(otp_node.id()) {
        return Err(OnProbeError::other(
            "ROCK 4D NPU OTP cells have different providers",
        ));
    }
    for clock in clock_lines(otp_node)? {
        clock.enable()?;
    }
    let otp = mmio(otp_node, 0x88)?;
    let [specification] = read_otp_cell(&otp, spec)?;
    // Rockchip's specification serial-number cell uses the low five bits.
    let specification = specification & 0x1f;
    let bin = match specification {
        0x0d => 1,
        0x0a => 2,
        0x13 => 3,
        _ => 0,
    };
    let calibration = read_otp_cell(&otp, calibration)?;
    let opp = child_nodes(table)
        .into_iter()
        .find(|node| {
            node.as_node()
                .get_property("opp-hz")
                .and_then(|prop| prop.get_u64())
                == Some(FIXED_HZ)
                && node
                    .as_node()
                    .get_property("opp-supported-hw")
                    .and_then(|prop| prop.get_u32_iter().next())
                    .is_some_and(|mask| mask & (1 << bin) != 0)
        })
        .ok_or_else(|| {
            OnProbeError::other(format!("NPU has no {FIXED_HZ} Hz OPP for RK3576 bin {bin}"))
        })?;
    let mut voltages = opp
        .as_node()
        .get_property("opp-microvolt")
        .ok_or_else(|| OnProbeError::other("NPU OPP voltage missing"))?
        .get_u32_iter();
    let voltage = voltages
        .next()
        .ok_or_else(|| OnProbeError::other("NPU OPP target voltage missing"))?;
    let maximum = voltages
        .nth(1)
        .ok_or_else(|| OnProbeError::other("NPU OPP maximum voltage missing"))?;
    let target = calibrated_voltage(voltage, maximum, calibration);

    let grf = mmio(referenced(fdt, table, "rockchip,grf")?, 0x14)?;
    enable_read_margin_clock(table)?;
    let rail = referenced(fdt, npu, NPU_SUPPLY)?;
    let actual = set_rail_voltage(fdt, rail, target, maximum)?;
    let margin = table
        .as_node()
        .get_property("volt-mem-read-margin")
        .ok_or_else(|| OnProbeError::other("NPU SRAM read-margin table missing"))?;
    let mut pairs = margin.get_u32_iter();
    let read_margin = core::iter::from_fn(|| Some((pairs.next()?, pairs.next()?)))
        .find_map(|(minimum, margin)| (actual >= minimum).then_some(margin))
        .filter(|&margin| (1..=4).contains(&margin))
        .ok_or_else(|| {
            OnProbeError::other("NPU SRAM read margin unavailable for the measured rail")
        })?;
    // RK3576 NPU GRF uses high-halfword write enables for the SRAM read margin.
    for (offset, mask) in [(0x08, 0x1c), (0x0c, 0x3c), (0x10, 0x1c)] {
        let value = read_margin << 2;
        grf.write::<u32>(offset, (mask << 16) | value);
        if grf.read::<u32>(offset) & mask != value {
            return Err(OnProbeError::other(
                "NPU SRAM read-margin readback mismatch",
            ));
        }
    }
    info!(
        "ROCK 4D NPU OTP specification {specification:#04x}, bin {bin}, SRAM read margin \
         {read_margin}"
    );
    Ok(actual)
}

fn enable_read_margin_clock(table: NodeType<'_>) -> Result<(), OnProbeError> {
    let mut cells = table
        .as_node()
        .get_property("rockchip,opp-clocks")
        .ok_or_else(|| OnProbeError::other("NPU OPP clocks missing"))?
        .get_u32_iter();
    let phandle = core::iter::from_fn(|| Some((cells.next()?, cells.next()?)))
        .find_map(|(phandle, id)| (id == PCLK_NPUTOP_ROOT).then_some(Phandle::from(phandle)))
        .ok_or_else(|| OnProbeError::other("NPU OPP peripheral clock missing"))?;
    let device = rdrive::fdt_phandle_to_device_id(phandle)
        .ok_or_else(|| OnProbeError::other("NPU OPP clock provider missing"))?;
    let clk = rdrive::get::<rdif_clk::Clk>(device)
        .map_err(|error| OnProbeError::other(format!("NPU OPP clock provider: {error}")))?;
    clk.lock()
        .map_err(|error| OnProbeError::other(format!("NPU OPP clock lock: {error}")))?
        .enable(rdif_clk::ClockId::from(PCLK_NPUTOP_ROOT as usize))
        .map_err(|error| OnProbeError::other(format!("NPU OPP peripheral clock: {error:?}")))
}

fn set_rail_voltage(
    fdt: &Fdt,
    rail: NodeType<'_>,
    target: u32,
    maximum: u32,
) -> Result<u32, OnProbeError> {
    const RK806_CHIP_NAME: u8 = 0x5a;
    const RK806_POWER_EN0: u8 = 0x00;
    const RK806_BUCK2_ON_VSEL: u8 = 0x1b;
    const RK806_BUCK2_CONTROL: u8 = 0x64;
    const STEP_UV: u32 = 6_250;
    const BASE_UV: u32 = 500_000;

    if rail.name() != "DCDC_REG2"
        || rail
            .as_node()
            .get_property("regulator-name")
            .and_then(|prop| prop.as_str())
            != Some("vdd_npu_s0")
    {
        return Err(OnProbeError::other(
            "ROCK 4D NPU supply is not the RK806 NPU buck",
        ));
    }
    let minimum = property_u32(rail, "regulator-min-microvolt")?;
    let maximum = maximum.min(property_u32(rail, "regulator-max-microvolt")?);
    let selector = target
        .checked_sub(BASE_UV)
        .ok_or_else(|| OnProbeError::other("NPU target voltage below RK806 range"))?
        .div_ceil(STEP_UV);
    let nominal = BASE_UV + selector * STEP_UV;
    if selector > 159 || !(minimum..=maximum).contains(&nominal) {
        return Err(OnProbeError::other(
            "NPU target voltage outside the validated RK806 range",
        ));
    }

    let pmic = rail
        .parent()
        .and_then(|node| node.parent())
        .filter(|node| compatible(*node, "rockchip,rk806"))
        .ok_or_else(|| OnProbeError::other("ROCK 4D PMIC unavailable"))?;
    let address = property_u32(pmic, "reg")?;
    let controller = pmic
        .parent()
        .filter(|node| compatible(*node, "rockchip,rk3576-i2c"))
        .ok_or_else(|| OnProbeError::other("ROCK 4D PMIC I2C controller unavailable"))?;
    if address != 0x23 || controller.path() != "/i2c@2ac40000" {
        return Err(OnProbeError::other(
            "ROCK 4D RK806 is not on the NPU board's dedicated I2C1",
        ));
    }
    let clocks = clock_lines(controller)?;
    for clock in &clocks {
        clock.enable()?;
    }
    let input_hz = clocks
        .iter()
        .find(|clock| clock.name() == Some("i2c"))
        .ok_or_else(|| OnProbeError::other("ROCK 4D PMIC I2C clock unavailable"))?
        .rate()?;
    for reset in reset_lines(controller)? {
        reset.deassert()?;
    }
    let pinctrl = rdrive::get_one::<rdif_pinctrl::PinctrlDevice>()
        .ok_or_else(|| OnProbeError::other("ROCK 4D I2C pinctrl missing"))?;
    pinctrl
        .try_lock()
        .map_err(|_| OnProbeError::other("ROCK 4D I2C pinctrl busy"))?
        .apply_fdt_default_state(fdt, controller.as_node())
        .map_err(|error| OnProbeError::other(format!("ROCK 4D I2C pinctrl: {error:?}")))?;
    // This boot-time probe owns the dedicated I2C1; other buses use their own drivers.
    let mut i2c = Rk3xI2c::new(mmio(controller, 0x220)?, input_hz, 100_000, 1000, 300)
        .map_err(|error| OnProbeError::other(format!("ROCK 4D PMIC I2C setup: {error:?}")))?;
    let address = address as u8;
    let mut id = [0; 2];
    i2c.read_regs(address, RK806_CHIP_NAME, &mut id)
        .map_err(|error| OnProbeError::other(format!("ROCK 4D RK806 identification: {error:?}")))?;
    if id[0] != 0x80 || id[1] >> 4 != 6 {
        return Err(OnProbeError::other("ROCK 4D RK806 identity mismatch"));
    }
    let read = |i2c: &mut Rk3xI2c, reg| {
        let mut byte = [0];
        i2c.read_regs(address, reg, &mut byte).map_err(|error| {
            OnProbeError::other(format!("ROCK 4D RK806 register {reg:#04x}: {error:?}"))
        })?;
        Ok::<u8, OnProbeError>(byte[0])
    };
    let enabled = read(&mut i2c, RK806_POWER_EN0)? & (1 << 1) != 0;
    let control = read(&mut i2c, RK806_BUCK2_CONTROL)?;
    if !enabled || control & 0xf0 != 0 {
        return Err(OnProbeError::other(
            "ROCK 4D NPU rail is off or controlled by RK806 DVS",
        ));
    }
    let original = read(&mut i2c, RK806_BUCK2_ON_VSEL)?;
    let before = BASE_UV + u32::from(original) * STEP_UV;
    if !(minimum..=maximum).contains(&before) {
        return Err(OnProbeError::other(format!(
            "ROCK 4D NPU boot rail {before} uV outside OPP limits"
        )));
    }
    if original < selector as u8 {
        i2c.write_regs(address, RK806_BUCK2_ON_VSEL, &[selector as u8])
            .map_err(|error| {
                OnProbeError::other(format!("ROCK 4D RK806 NPU voltage write: {error:?}"))
            })?;
        // Allow the boot rail to settle before programming SRAM timing or the clock.
        busy_wait(Duration::from_millis(2));
    }
    let actual = BASE_UV + u32::from(read(&mut i2c, RK806_BUCK2_ON_VSEL)?) * STEP_UV;
    if !(nominal..=maximum).contains(&actual) {
        return Err(OnProbeError::other(format!(
            "ROCK 4D NPU rail readback mismatch: {actual} uV"
        )));
    }
    info!("ROCK 4D NPU RK806 selector: {before} uV -> {actual} uV");
    Ok(actual)
}

fn calibrated_voltage(base: u32, maximum: u32, data: [u8; 6]) -> u32 {
    let minimum_mhz = u64::from(u16::from_le_bytes([data[0], data[1]]));
    let maximum_mhz = u64::from(u16::from_le_bytes([data[2], data[3]]));
    if (minimum_mhz..=maximum_mhz).contains(&(FIXED_HZ / 1_000_000)) {
        base.saturating_add(u32::from(data[4]) * 1000).min(maximum)
    } else {
        base
    }
}

fn read_otp_cell<const SIZE: usize>(
    otp: &MmioRaw,
    cell: NodeType<'_>,
) -> Result<[u8; SIZE], OnProbeError> {
    let reg = cell
        .as_node()
        .get_property("reg")
        .filter(|prop| prop.data.len() == 8)
        .ok_or_else(|| OnProbeError::other("Invalid RK3576 OTP cell layout"))?;
    let mut reg = reg.get_u32_iter();
    let (Some(offset), Some(length)) = (reg.next(), reg.next()) else {
        return Err(OnProbeError::other("Invalid RK3576 OTP cell reg"));
    };
    let offset = offset as usize;
    if length as usize != SIZE || offset.checked_add(SIZE).is_none_or(|end| end > 0x100) {
        return Err(OnProbeError::other(
            "RK3576 OTP cell outside non-secure read window",
        ));
    }
    let mut value = [0; SIZE];
    let end = offset + SIZE;
    for word in (offset & !3..end).step_by(4) {
        let address = 0x1c0 + (word / 4) as u32;
        otp.write::<u32>(0x84, 2);
        otp.write::<u32>(0x04, (address << 16) | (1 << 8));
        otp.write::<u32>(0x08, 1);
        let mut ready = false;
        for _ in 0..10_000 {
            if otp.read::<u32>(0x84) & 2 != 0 {
                ready = true;
                break;
            }
            busy_wait(Duration::from_micros(1));
        }
        if !ready {
            return Err(OnProbeError::other("RK3576 OTP read timed out"));
        }
        let bytes = otp.read::<u32>(0x20).to_le_bytes();
        otp.write::<u32>(0x84, 2);
        let start = word.max(offset);
        let stop = (word + 4).min(end);
        value[start - offset..stop - offset].copy_from_slice(&bytes[start - word..stop - word]);
    }
    Ok(value)
}

fn otp_cell<'a>(
    fdt: &'a Fdt,
    table: NodeType<'_>,
    name: &str,
) -> Result<NodeType<'a>, OnProbeError> {
    let index = table
        .as_node()
        .get_property("nvmem-cell-names")
        .and_then(|prop| prop.as_str_iter().position(|value| value == name))
        .ok_or_else(|| OnProbeError::other(format!("NPU OTP cell {name} missing")))?;
    table
        .as_node()
        .get_property("nvmem-cells")
        .and_then(|prop| prop.get_u32_iter().nth(index))
        .and_then(|phandle| fdt.get_by_phandle(Phandle::from(phandle)))
        .ok_or_else(|| OnProbeError::other(format!("NPU OTP cell {name} reference missing")))
}

fn compatible(node: NodeType<'_>, name: &str) -> bool {
    node.as_node().compatibles().any(|value| value == name)
}

fn property_u32(node: NodeType<'_>, name: &str) -> Result<u32, OnProbeError> {
    node.as_node()
        .get_property(name)
        .and_then(|prop| prop.get_u32())
        .ok_or_else(|| OnProbeError::other(format!("{} has no valid {name}", node.name())))
}

fn referenced<'a>(
    fdt: &'a Fdt,
    node: NodeType<'_>,
    name: &str,
) -> Result<NodeType<'a>, OnProbeError> {
    fdt.get_by_phandle(Phandle::from(property_u32(node, name)?))
        .ok_or_else(|| {
            OnProbeError::other(format!("{} has an unknown {name} reference", node.name()))
        })
}

fn mmio(node: NodeType<'_>, minimum: u64) -> Result<MmioRaw, OnProbeError> {
    let reg = node
        .regs()
        .into_iter()
        .next()
        .filter(|reg| reg.address.is_multiple_of(4) && reg.size.is_some_and(|size| size >= minimum))
        .ok_or_else(|| {
            OnProbeError::other(format!("{} has an invalid MMIO resource", node.name()))
        })?;
    ioremap_raw(MmioAddr::from(reg.address), minimum as usize)
        .map_err(|error| OnProbeError::other(format!("{} MMIO mapping: {error:?}", node.name())))
}
