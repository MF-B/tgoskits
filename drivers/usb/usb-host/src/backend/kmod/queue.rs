use alloc::{collections::BTreeMap, sync::Arc};
use core::{
    cell::UnsafeCell,
    hint::spin_loop,
    pin::Pin,
    sync::atomic::{AtomicU8, AtomicUsize, Ordering},
    task::{Context, Poll},
};

use futures::task::AtomicWaker;

use crate::BusAddr;

static FINISHED_QUEUE_LOG_BUDGET: AtomicUsize = AtomicUsize::new(128);

fn take_queue_log_budget() -> bool {
    FINISHED_QUEUE_LOG_BUDGET
        .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
            left.checked_sub(1)
        })
        .is_ok()
}

pub struct Finished<C> {
    inner: Arc<FinishedInner<C>>,
}

impl<C> Clone for Finished<C> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

pub struct FinishedInner<C> {
    data: BTreeMap<BusAddr, Arc<FinishedData<C>>>,
}

// Command waiter lifetime is independent of publication of the event.
const FREE: u8 = 0;
const WAITING: u8 = 1;
const ABANDONED: u8 = 2;

const SLOT_EMPTY: u8 = 0;
const SLOT_WRITING: u8 = 1;
const SLOT_READY: u8 = 2;
const SLOT_READING: u8 = 3;

pub struct FinishedData<C> {
    owner: AtomicU8,
    state: AtomicU8,
    waker: AtomicWaker,
    data: UnsafeCell<Option<C>>,
}

impl<C> FinishedData<C> {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(SLOT_EMPTY),
            owner: AtomicU8::new(FREE),
            waker: AtomicWaker::new(),
            data: UnsafeCell::new(None),
        }
    }
}

unsafe impl<C: Send> Send for FinishedData<C> {}
unsafe impl<C: Send> Sync for FinishedData<C> {}

unsafe impl<C: Send> Send for FinishedInner<C> {}
unsafe impl<C: Send> Sync for FinishedInner<C> {}

impl<C> FinishedInner<C> {
    fn clear_finished(&self, addr: BusAddr) {
        if let Some(data) = self.data.get(&addr) {
            data.clear();
        }
    }
}

impl<C> Finished<C> {
    pub fn new(addrs: impl Iterator<Item = BusAddr>) -> Self {
        let mut data = BTreeMap::new();

        for addr in addrs {
            data.insert(addr, Arc::new(FinishedData::new()));
        }
        Self {
            inner: Arc::new(FinishedInner { data }),
        }
    }

    pub fn clear_finished(&self, addr: BusAddr) {
        self.inner.clear_finished(addr);
    }

    pub(crate) fn same_queue(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn set_finished(&self, addr: BusAddr, value: C) {
        if !self.try_set_finished(addr, value) && take_queue_log_budget() {
            warn!(
                "usb queue: completion address {:#x} is not registered",
                addr.raw()
            );
        }
    }

    pub fn try_set_finished(&self, addr: BusAddr, value: C) -> bool {
        if let Some(slot) = self.inner.data.get(&addr) {
            slot.set_finished(value);
            true
        } else {
            false
        }
    }

    pub fn get_finished(&self, addr: BusAddr) -> Option<C> {
        self.waiter(addr).get_finished()
    }

    fn waiter(&self, addr: BusAddr) -> &FinishedData<C> {
        let slot = self.inner.data.get(&addr).unwrap();
        if slot.owner.load(Ordering::Acquire) != FREE {
            panic!("waiter called after take_waiter");
        }

        slot
    }

    pub fn register_cx(&self, addr: BusAddr, cx: &mut core::task::Context<'_>) {
        self.waiter(addr).register(cx.waker());
    }

    pub fn try_take_waiter(&self, addr: BusAddr) -> Option<TWaiter<C>> {
        let slot = self.inner.data.get(&addr)?;
        match slot
            .owner
            .compare_exchange(FREE, WAITING, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {}
            Err(ABANDONED) => {
                // Dropping a pending future does not cancel the controller's
                // command. Drain its own completion before reusing this TRB.
                slot.owner
                    .compare_exchange(ABANDONED, WAITING, Ordering::AcqRel, Ordering::Acquire)
                    .ok()?;
                if slot.get_finished().is_none() {
                    slot.owner.store(ABANDONED, Ordering::Release);
                    return None;
                }
            }
            Err(_) => return None,
        }
        Some(TWaiter {
            finished: slot.clone(),
            done: false,
        })
    }
}

pub struct TWaiter<C> {
    finished: Arc<FinishedData<C>>,
    done: bool,
}

impl<C> Drop for TWaiter<C> {
    fn drop(&mut self) {
        self.finished.waker.take();
        self.finished
            .owner
            .store(if self.done { FREE } else { ABANDONED }, Ordering::Release);
    }
}

impl<C> Future for TWaiter<C> {
    type Output = C;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let completion = this.finished.get_finished().or_else(|| {
            this.finished.register(cx.waker());
            this.finished.get_finished()
        });
        match completion {
            Some(res) => {
                this.done = true;
                Poll::Ready(res)
            }
            None => Poll::Pending,
        }
    }
}

impl<C> FinishedData<C> {
    pub fn register(&self, waker: &core::task::Waker) {
        self.waker.register(waker);
    }

    fn clear(&self) {
        loop {
            match self.state.load(Ordering::Acquire) {
                SLOT_EMPTY => return,
                SLOT_READY => {
                    if self
                        .state
                        .compare_exchange(
                            SLOT_READY,
                            SLOT_READING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        unsafe {
                            (*self.data.get()).take();
                        }
                        self.state.store(SLOT_EMPTY, Ordering::Release);
                        return;
                    }
                }
                SLOT_WRITING | SLOT_READING => spin_loop(),
                _ => {
                    self.state.store(SLOT_EMPTY, Ordering::Release);
                    return;
                }
            }
        }
    }

    pub fn set_finished(&self, value: C) {
        if self
            .state
            .compare_exchange(
                SLOT_EMPTY,
                SLOT_WRITING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            if take_queue_log_budget() {
                warn!("usb queue: dropping duplicate completion for busy slot");
            }
            return;
        }

        unsafe {
            *self.data.get() = Some(value);
        }
        self.state.store(SLOT_READY, Ordering::Release);
        self.waker.wake();
    }

    pub fn get_finished(&self) -> Option<C> {
        if self
            .state
            .compare_exchange(
                SLOT_READY,
                SLOT_READING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return None;
        }
        let value = unsafe { (*self.data.get()).take() };
        self.state.store(SLOT_EMPTY, Ordering::Release);
        value
    }
}

#[cfg(test)]
mod waiter_tests {
    use core::task::Waker;

    use super::*;

    #[test]
    fn command_slot_survives_repeated_wraparound() {
        let addr: BusAddr = 0x1000u64.into();
        let queue = Finished::new(core::iter::once(addr));
        let mut cx = Context::from_waker(Waker::noop());
        for seq in 0..1024 {
            let mut waiter = queue.try_take_waiter(addr).unwrap();
            assert!(Pin::new(&mut waiter).poll(&mut cx).is_pending());
            queue.set_finished(addr, seq);
            assert_eq!(Pin::new(&mut waiter).poll(&mut cx), Poll::Ready(seq));
        }
    }

    #[test]
    fn command_slot_waits_for_abandoned_completion() {
        let addr: BusAddr = 0x2000u64.into();
        let queue = Finished::new(core::iter::once(addr));
        let mut cx = Context::from_waker(Waker::noop());
        let mut old = queue.try_take_waiter(addr).unwrap();
        assert!(Pin::new(&mut old).poll(&mut cx).is_pending());
        assert!(queue.try_take_waiter(addr).is_none());
        drop(old);
        assert!(queue.try_take_waiter(addr).is_none());
        queue.set_finished(addr, 17);
        let mut new = queue.try_take_waiter(addr).unwrap();
        assert!(Pin::new(&mut new).poll(&mut cx).is_pending());
        queue.set_finished(addr, 42);
        assert_eq!(Pin::new(&mut new).poll(&mut cx), Poll::Ready(42));
    }
}
