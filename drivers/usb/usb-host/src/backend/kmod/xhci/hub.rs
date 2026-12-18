//! xHCI Root Hub 实现
//!
//! 实现 xHCI 控制器的 Root Hub 功能，遵循 xHCI 规范第 4.19 章。

use alloc::{vec, vec::Vec};
use core::time::Duration;

use ::xhci::registers::operational::PortStatusAndControlRegister;
use futures::{FutureExt, future::BoxFuture};
use usb_if::{err::USBError, host::hub::Speed};

use super::reg::{MemMapper, PortStatusRegisters};
use crate::{
    KernelOp,
    backend::kmod::hub::{HubInfo, HubOp, PortChangeInfo, PortEvent},
};

// A late reset completion can arrive in another scan. Keep its retry budget
// until the port is enabled, disconnected, or reports a new connection.
#[derive(Clone, Copy, Default)]
struct RootPort {
    probed: bool,
    reset_attempts: usize,
}

const DEBOUNCE: Duration = Duration::from_millis(100);
const RESET_RECOVERY: Duration = Duration::from_millis(10);
const RESET_DELAYS: [Duration; 3] = [
    DEBOUNCE,
    Duration::from_millis(20),
    Duration::from_millis(40),
];

/// The IRQ handler reports `Event::PortChange`. Only the hub owns enumeration state.
pub struct XhciRootHub {
    portsc: PortStatusRegisters<MemMapper>,
    runtime: &'static dyn KernelOp,
    ports: Vec<RootPort>,
}

impl HubOp for XhciRootHub {
    fn changed_ports(&mut self) -> BoxFuture<'_, Result<Vec<PortEvent>, USBError>> {
        async {
            let mut events = Vec::new();
            for index in 0..self.ports.len() {
                self.handle_port_change(index, &mut events);
            }
            events.sort_by_key(|event| matches!(event, PortEvent::Connected(_)));
            Ok(events)
        }
        .boxed()
    }

    fn init(&mut self, info: HubInfo) -> BoxFuture<'_, Result<HubInfo, USBError>> {
        async {
            let mut info = info;
            info.speed = Speed::SuperSpeedPlus;
            debug!("Resetting all ports of xHCI Root Hub");

            for idx in 0..self.portsc.len() {
                self.portsc.update_volatile_at(idx, |portsc| {
                    if !portsc.port_power() {
                        trace!("Powering on port {}", idx + 1);
                        portsc.set_port_power();
                    }
                });
            }

            for idx in 0..self.portsc.len() {
                self.portsc.update_volatile_at(idx, |portsc| {
                    portsc.set_0_port_enabled_disabled();
                    portsc.set_port_reset();
                });
            }

            Ok(info)
        }
        .boxed()
    }

    fn slot_id(&self) -> u8 {
        0
    }
}

impl XhciRootHub {
    pub(super) fn new(
        portsc: PortStatusRegisters<MemMapper>,
        runtime: &'static dyn KernelOp,
    ) -> Self {
        Self {
            ports: vec![RootPort::default(); portsc.len()],
            portsc,
            runtime,
        }
    }

    fn handle_port_change(&mut self, index: usize, events: &mut Vec<PortEvent>) {
        // MaxPorts is an 8-bit field and xHCI numbers root ports from one.
        let port_id = (index + 1) as u8;
        let mut status = self.portsc.read_volatile_at(index);
        // CSC can cover an unplug and a reconnect between two scans.
        if !status.current_connect_status() || status.connect_status_change() {
            if self.ports[index].probed {
                events.push(PortEvent::Disconnected { port_id });
            }
            self.ports[index] = RootPort::default();
        }
        // A timed-out reset may have completed between scans.
        if self.ports[index].reset_attempts > 0
            && status.port_reset_change()
            && status.port_enabled_disabled()
            && !status.port_reset()
            && !status.warm_port_reset()
        {
            self.runtime.delay(RESET_RECOVERY);
            status = self.portsc.read_volatile_at(index);
            if status.connect_status_change() {
                self.ports[index].reset_attempts = 0;
            }
        }
        if !self.ports[index].probed && Self::needs_usb2_reset(status) {
            status = self.recover_usb2_port(index, status);
        }
        if status.port_reset() || status.warm_port_reset() {
            return;
        }
        self.ack_port_changes(index, status);
        if status.current_connect_status()
            && status.port_enabled_disabled()
            && !self.ports[index].probed
        {
            self.ports[index] = RootPort {
                probed: true,
                reset_attempts: 0,
            };
            events.push(PortEvent::Connected(PortChangeInfo {
                root_port_id: port_id,
                port_id,
                port_speed: Speed::from_xhci_portsc(status.port_speed()),
            }));
        }
    }

    fn ack_port_changes(&mut self, index: usize, mut status: PortStatusAndControlRegister) {
        if status.connect_status_change()
            || status.port_reset_change()
            || status.port_enabled_disabled_change()
            || status.warm_port_reset_change()
            || status.port_link_state_change()
            || status.over_current_change()
            || status.port_config_error_change()
        {
            // Only acknowledge RW1C bits from this snapshot. Writing PED=1 disables the port.
            status.set_0_port_enabled_disabled();
            status.clear_port_link_state_write_strobe();
            self.portsc.write_volatile_at(index, status);
        }
    }

    fn needs_usb2_reset(status: PortStatusAndControlRegister) -> bool {
        status.current_connect_status()
            && !status.port_enabled_disabled()
            && !status.port_reset()
            && !status.warm_port_reset()
            && matches!(status.port_speed(), 1..=3)
    }

    fn recover_usb2_port(
        &mut self,
        index: usize,
        mut port: PortStatusAndControlRegister,
    ) -> PortStatusAndControlRegister {
        // A failed reset can leave CCS=1, PED=0 without another CSC interrupt.
        // Retry here, but never let a bouncing device monopolize this scan.
        for _ in 0..RESET_DELAYS.len() {
            let Some(&delay) = RESET_DELAYS.get(self.ports[index].reset_attempts) else {
                break;
            };
            self.ack_port_changes(index, port);
            self.runtime.delay(delay);
            port = self.portsc.read_volatile_at(index);
            if !Self::needs_usb2_reset(port) {
                break;
            }
            if !port.connect_status_change() {
                self.ports[index].reset_attempts += 1;
                port = self.reset_usb2_port(index, port);
            }
            if !Self::needs_usb2_reset(port) {
                break;
            }
            if port.connect_status_change() {
                // A replacement device needs a full debounce, even when it
                // appeared during the previous device's 10 ms recovery time.
                self.ports[index].reset_attempts = 0;
            }
        }
        port
    }

    fn reset_usb2_port(
        &mut self,
        index: usize,
        mut port: PortStatusAndControlRegister,
    ) -> PortStatusAndControlRegister {
        debug!(
            "xHCI port {} USB2 reset, speed={}",
            index + 1,
            port.port_speed()
        );
        port.set_0_port_enabled_disabled();
        port.clear_port_link_state_write_strobe();
        port.set_port_reset();
        self.portsc.write_volatile_at(index, port);
        for _ in 0..40 {
            self.runtime.delay(Duration::from_millis(5));
            port = self.portsc.read_volatile_at(index);
            if !port.current_connect_status() || !port.port_reset() {
                break;
            }
        }
        if port.port_reset() {
            warn!("xHCI port {} reset timed out", index + 1);
        } else if port.port_enabled_disabled() {
            self.runtime.delay(RESET_RECOVERY);
            port = self.portsc.read_volatile_at(index);
        }
        debug!(
            "xHCI port {} after reset: connected={} enabled={} speed={}",
            index + 1,
            port.current_connect_status(),
            port.port_enabled_disabled(),
            port.port_speed()
        );
        port
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::cell::{Cell, RefCell};

    use super::*;

    const CCS: u32 = 1;
    const PED: u32 = 1 << 1;
    const RESET: u32 = 1 << 4;
    const POWER: u32 = 1 << 9;
    const HIGH_SPEED: u32 = 3 << 10;
    const CSC: u32 = 1 << 17;
    const PRC: u32 = 1 << 21;

    struct NoDelay;

    impl KernelOp for NoDelay {
        fn delay(&self, _: Duration) {}
    }

    fn scan(hub: &mut XhciRootHub) -> Vec<PortEvent> {
        hub.changed_ports().now_or_never().unwrap().unwrap()
    }

    std::thread_local! {
        static REGISTER: Cell<[u32; 4]> = const { Cell::new([0; 4]) };
        static STEPS: RefCell<alloc::collections::VecDeque<(u64, u32)>> = const {
            RefCell::new(alloc::collections::VecDeque::new())
        };
    }

    struct ScriptedPort;

    impl KernelOp for ScriptedPort {
        fn delay(&self, duration: Duration) {
            let (ms, status) =
                STEPS.with_borrow_mut(|steps| steps.pop_front().expect("extra delay"));
            assert_eq!(duration, Duration::from_millis(ms));
            if ms == 5 {
                assert_ne!(REGISTER.get()[0] & RESET, 0);
            }
            REGISTER.set([status, 0, 0, 0]);
        }
    }

    fn scripted_hub() -> XhciRootHub {
        let base = REGISTER.with(|register| register.as_ptr() as usize);
        // SAFETY: The aligned thread-local block outlives this synchronous scan.
        // Delay callbacks update the simulated port only between MMIO accesses.
        let portsc = unsafe { PortStatusRegisters::new(base, 1, MemMapper) };
        XhciRootHub::new(portsc, &ScriptedPort)
    }

    fn scripted_scan(hub: &mut XhciRootHub, initial: u32, steps: &[(u64, u32)]) -> Vec<PortEvent> {
        REGISTER.set([initial, 0, 0, 0]);
        STEPS.with_borrow_mut(|queue| *queue = steps.iter().copied().collect());
        let events = scan(hub);
        STEPS.with_borrow(|steps| assert!(steps.is_empty(), "unconsumed delays: {steps:?}"));
        events
    }

    #[test]
    fn reconnect_during_reset_recovery_debounces_the_new_device() {
        let disabled = POWER | CCS | HIGH_SPEED;
        let online = disabled | PED;
        let events = scripted_scan(
            &mut scripted_hub(),
            disabled | CSC,
            &[
                (100, disabled),
                (5, online | PRC),
                (10, disabled | CSC),
                (100, disabled),
                (5, online | PRC),
                (10, online),
            ],
        );
        assert!(matches!(events.as_slice(), [PortEvent::Connected(_)]));
    }

    #[test]
    fn disabled_after_reset_retries_without_csc_and_stops_at_budget() {
        let disabled = POWER | CCS | HIGH_SPEED;
        let failed = disabled | PRC;
        let mut hub = scripted_hub();
        let events = scripted_scan(
            &mut hub,
            disabled | CSC,
            &[
                (100, disabled),
                (5, failed),
                (20, disabled),
                (5, failed),
                (40, disabled),
                (5, failed),
            ],
        );
        assert!(events.is_empty());
        assert!(scripted_scan(&mut hub, disabled, &[]).is_empty());
        let events = scripted_scan(
            &mut hub,
            disabled | CSC,
            &[
                (100, disabled),
                (5, failed),
                (20, disabled),
                (5, disabled | PED | PRC),
                (10, disabled | PED),
            ],
        );
        assert!(matches!(events.as_slice(), [PortEvent::Connected(_)]));
    }

    #[test]
    fn all_root_disconnects_precede_the_first_connection() {
        let mut registers = [0_u32; 8];
        let base = registers.as_mut_ptr() as usize;
        // SAFETY: Both aligned register blocks live through the last scan.
        let portsc = unsafe { PortStatusRegisters::new(base, 2, MemMapper) };
        let mut hub = XhciRootHub::new(portsc, &NoDelay);
        registers[4] = POWER | HIGH_SPEED | CCS | PED;
        assert_eq!(scan(&mut hub).len(), 1);
        registers[0] = POWER | HIGH_SPEED | CCS | PED | CSC;
        registers[4] = POWER | CSC;
        assert!(matches!(
            scan(&mut hub).as_slice(),
            [
                PortEvent::Disconnected { port_id: 2 },
                PortEvent::Connected(PortChangeInfo { port_id: 1, .. }),
            ]
        ));
        assert_eq!(registers[0], POWER | HIGH_SPEED | CCS | CSC);
        assert_eq!(registers[4], POWER | CSC);
    }

    #[test]
    fn root_port_replaces_a_device_after_coalesced_changes() {
        let mut register = [0_u32; 4];
        let base = register.as_mut_ptr() as usize;
        // SAFETY: The aligned port block outlives the hub. Only change the
        // simulated hardware state between scans, outside volatile accesses.
        let portsc = unsafe { PortStatusRegisters::new(base, 1, MemMapper) };
        let mut hub = XhciRootHub::new(portsc, &NoDelay);
        let online = POWER | HIGH_SPEED | CCS | PED;
        register[0] = online | PRC;
        assert!(matches!(
            scan(&mut hub).as_slice(),
            [PortEvent::Connected(_)]
        ));
        assert_eq!(register[0], (online & !PED) | PRC);
        // RAM records the write, so supply the post-RW1C state for the next scan.
        register[0] = online;
        assert!(scan(&mut hub).is_empty());
        register[0] = online | CSC;
        assert!(matches!(
            scan(&mut hub).as_slice(),
            [
                PortEvent::Disconnected { port_id: 1 },
                PortEvent::Connected(PortChangeInfo { port_id: 1, .. })
            ]
        ));
        register[0] = POWER | CSC;
        assert!(matches!(
            scan(&mut hub).as_slice(),
            [PortEvent::Disconnected { port_id: 1 }]
        ));
        register[0] = POWER;
        assert!(scan(&mut hub).is_empty());
        assert_eq!(register[0], POWER);
    }

    #[test]
    fn reset_only_disabled_usb2_ports_and_wait_for_enable() {
        let mut register = [0_u32; 4];
        let base = register.as_mut_ptr() as usize;
        // SAFETY: One aligned block stays live and is accessed only between scans.
        let portsc = unsafe { PortStatusRegisters::new(base, 1, MemMapper) };
        let mut hub = XhciRootHub::new(portsc, &NoDelay);
        for speed in [0, 4, 5] {
            register[0] = POWER | CCS | CSC | (speed << 10);
            assert!(scan(&mut hub).is_empty());
            assert_eq!(register[0] & RESET, 0, "unexpected reset at speed {speed}");
        }
        let mut hub = scripted_hub();
        let disabled = POWER | CCS | (1 << 10);
        let mut stuck = vec![(100, disabled)];
        stuck.extend([(5, disabled | RESET); 40]);
        assert!(scripted_scan(&mut hub, disabled | CSC, &stuck).is_empty());
        assert_ne!(REGISTER.get()[0] & RESET, 0);
        // Late completion without PED or CSC must use the remaining budget.
        let online = POWER | CCS | HIGH_SPEED | PED | PRC;
        assert!(matches!(
            scripted_scan(
                &mut hub,
                disabled | PRC,
                &[(20, disabled), (5, online), (10, online)]
            )
            .as_slice(),
            [PortEvent::Connected(PortChangeInfo {
                port_id: 1,
                port_speed: Speed::High,
                ..
            })]
        ));
        assert_eq!(REGISTER.get()[0], POWER | CCS | HIGH_SPEED | PRC);

        let mut hub = scripted_hub();
        assert!(scripted_scan(&mut hub, disabled | CSC, &stuck).is_empty());
        assert!(scripted_scan(&mut hub, online, &[(10, POWER | CSC)]).is_empty());
        assert!(scripted_scan(&mut hub, POWER, &[]).is_empty());
    }
}
