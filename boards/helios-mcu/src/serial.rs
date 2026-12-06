//! A byte ring between a port's interrupt and the loop. A UART's hardware FIFOs are small (128 bytes on the
//! ESP32-P4): a loop that empties the receive FIFO once a frame loses what the host sends past that between two
//! passes, and one that fills the transmit FIFO once a frame sends at most a FIFO a frame. The port's interrupt
//! moves the bytes between the FIFOs and two rings instead, at the line's pace, and the loop reads and writes the
//! rings whenever it comes by.
//!
//! [`ByteRing`] has one producer and one consumer (an interrupt and the loop, or the loop and an interrupt): each
//! side moves only its own counter, so neither waits for the other or needs a lock.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};

/// A ring of `N` bytes (a power of two) with one producer and one consumer.
pub struct ByteRing<const N: usize> {
    buf: UnsafeCell<[u8; N]>,
    /// Bytes ever pushed (the producer's counter), wrapping.
    head: AtomicUsize,
    /// Bytes ever popped (the consumer's counter), wrapping.
    tail: AtomicUsize,
}

// SAFETY: the producer writes only the free part of `buf` and then publishes it through `head` (Release); the
// consumer reads only the filled part and frees it through `tail` (Release). Each side reads the other's counter
// with Acquire, so a byte is never read before it is written, nor written while it is read.
unsafe impl<const N: usize> Sync for ByteRing<N> {}

impl<const N: usize> Default for ByteRing<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> ByteRing<N> {
    const _POWER_OF_TWO: () = assert!(N.is_power_of_two(), "a ring of a power of two bytes");

    pub const fn new() -> Self {
        let () = Self::_POWER_OF_TWO;
        Self {
            buf: UnsafeCell::new([0; N]),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    /// The bytes waiting in the ring.
    pub fn len(&self) -> usize {
        self.head
            .load(Ordering::Acquire)
            .wrapping_sub(self.tail.load(Ordering::Acquire))
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The producer: puts what fits of `bytes` in the ring; gives the number put.
    pub fn push(&self, bytes: &[u8]) -> usize {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let n = bytes.len().min(N - head.wrapping_sub(tail));
        let buf = self.buf.get().cast::<u8>();
        for (i, &byte) in bytes[..n].iter().enumerate() {
            // SAFETY: the slot is in the free part, which only the producer touches (see the `Sync` impl).
            unsafe { buf.add(head.wrapping_add(i) & (N - 1)).write_volatile(byte) };
        }
        self.head.store(head.wrapping_add(n), Ordering::Release);
        n
    }

    /// The consumer: takes what fits in `out` from the ring; gives the number taken.
    pub fn pop(&self, out: &mut [u8]) -> usize {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let n = out.len().min(head.wrapping_sub(tail));
        let buf = self.buf.get().cast::<u8>().cast_const();
        for (i, slot) in out[..n].iter_mut().enumerate() {
            // SAFETY: the slot is in the filled part, which only the consumer touches (see the `Sync` impl).
            *slot = unsafe { buf.add(tail.wrapping_add(i) & (N - 1)).read_volatile() };
        }
        self.tail.store(tail.wrapping_add(n), Ordering::Release);
        n
    }
}

/// A UART's hardware FIFOs, as [`UartRings::pump`] moves bytes through them.
pub trait UartFifos {
    /// The bytes the receive FIFO counts now.
    fn rx_count(&self) -> usize;
    /// Whether a byte waits to be read that the count leaves out. The ESP32-P4 has one: its receive path ends in
    /// an async FIFO between the UART's clock and the bus, and the count is of the FIFO before it, so the last
    /// byte of a burst sits there uncounted until the next one comes (`boards/P4-UART.md`).
    fn rx_uncounted(&self) -> bool {
        false
    }
    /// Takes the oldest received byte. Called only when [`UartFifos::rx_count`] or
    /// [`UartFifos::rx_uncounted`] says one is there.
    fn rx_take(&mut self) -> u8;
    /// The bytes the transmit FIFO holds now.
    fn tx_queued(&self) -> usize;
    /// What the transmit FIFO holds when full.
    fn tx_capacity(&self) -> usize;
    /// Puts a byte in the transmit FIFO; called only when it has room.
    fn tx_put(&mut self, byte: u8);
}

/// A UART port's two rings, between its FIFOs and the loop: the port's interrupt and the loop both
/// [`UartRings::pump`] (never at once: [`UartRings::pump_locked`]), the loop reads the receive ring and writes the
/// transmit ring. The loop's own pump means a byte that raised no interrupt still comes within a pass.
pub struct UartRings<const RX: usize, const TX: usize> {
    rx: ByteRing<RX>,
    tx: ByteRing<TX>,
    /// Bytes read past the count ([`UartFifos::rx_uncounted`]): each one a byte the count alone would have
    /// left waiting.
    uncounted: AtomicUsize,
    /// Bytes that came with the receive ring full: gone.
    lost: AtomicUsize,
}

/// Counts one more. A load and a store, not an atomic add: pumps never run at once (the C3 has no atomic
/// read-modify-write).
fn bump(count: &AtomicUsize) {
    count.store(
        count.load(Ordering::Relaxed).wrapping_add(1),
        Ordering::Relaxed,
    );
}

/// What a port has moved, for its diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UartStats {
    pub uncounted: usize,
    pub lost: usize,
}

impl<const RX: usize, const TX: usize> Default for UartRings<RX, TX> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const RX: usize, const TX: usize> UartRings<RX, TX> {
    /// The most bytes one pump takes from the receive FIFO: past any FIFO's size, so a pump drains it, and
    /// bounded, so a FIFO that misreports cannot hold the pump.
    const RX_PER_PUMP: usize = 1024;

    pub const fn new() -> Self {
        Self {
            rx: ByteRing::new(),
            tx: ByteRing::new(),
            uncounted: AtomicUsize::new(0),
            lost: AtomicUsize::new(0),
        }
    }

    /// Moves what came from the receive FIFO to the receive ring, and what waits in the transmit ring to the
    /// transmit FIFO. Gives whether bytes still wait to go (the transmit FIFO's interrupt is wanted). Its callers
    /// must not run at once: an interrupt and the loop call [`UartRings::pump_locked`].
    pub fn pump(&self, fifos: &mut impl UartFifos) -> bool {
        let mut taken = 0;
        while taken < Self::RX_PER_PUMP {
            let counted = fifos.rx_count();
            let n = if counted > 0 {
                counted
            } else if fifos.rx_uncounted() {
                bump(&self.uncounted);
                1
            } else {
                break;
            };
            for _ in 0..n {
                let byte = fifos.rx_take();
                if self.rx.push(&[byte]) == 0 {
                    bump(&self.lost);
                }
            }
            taken += n;
        }
        const CHUNK: usize = 32;
        let mut chunk = [0u8; CHUNK];
        loop {
            let room = fifos.tx_capacity().saturating_sub(fifos.tx_queued());
            let n = self.tx.pop(&mut chunk[..room.min(CHUNK)]);
            for &byte in &chunk[..n] {
                fifos.tx_put(byte);
            }
            if n < CHUNK {
                break;
            }
        }
        !self.tx.is_empty()
    }

    /// [`UartRings::pump`] in a critical section, so an interrupt (on either core) and the loop never pump at once.
    pub fn pump_locked(&self, fifos: &mut impl UartFifos) -> bool {
        critical_section::with(|_| self.pump(fifos))
    }

    /// The loop: takes what came, up to `buf.len()` bytes.
    pub fn read(&self, buf: &mut [u8]) -> usize {
        self.rx.pop(buf)
    }

    /// The loop: puts what fits of `bytes` in the transmit ring.
    pub fn write(&self, bytes: &[u8]) -> usize {
        self.tx.push(bytes)
    }

    /// Whether everything written has left: the transmit ring and FIFO are empty.
    pub fn sent(&self, fifos: &impl UartFifos) -> bool {
        self.tx.is_empty() && fifos.tx_queued() == 0
    }

    pub fn stats(&self) -> UartStats {
        UartStats {
            uncounted: self.uncounted.load(Ordering::Relaxed),
            lost: self.lost.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_come_out_in_order_across_the_wrap_and_a_full_ring_takes_no_more() {
        let ring = ByteRing::<8>::new();
        let mut out = [0u8; 8];
        let mut next = 0u8;
        let mut expect = 0u8;
        for round in 0..50 {
            let chunk: [u8; 5] = core::array::from_fn(|i| next.wrapping_add(i as u8));
            let put = ring.push(&chunk);
            next = next.wrapping_add(put as u8);
            let take = 1 + round % 4;
            let n = ring.pop(&mut out[..take]);
            for &byte in &out[..n] {
                assert_eq!(byte, expect);
                expect = expect.wrapping_add(1);
            }
            assert!(ring.len() <= 8);
        }
        let room = 8 - ring.len();
        assert_eq!(ring.push(&[0; 16]), room, "only what fits");
        assert_eq!(ring.len(), 8);
        assert_eq!(ring.push(&[1]), 0, "a full ring takes nothing");
    }

    /// FIFOs as the ESP32-P4's: the oldest byte waits in a one-byte async FIFO the count leaves out.
    #[derive(Default)]
    struct P4Fifos {
        counted: std::collections::VecDeque<u8>,
        uncounted: Option<u8>,
        tx: std::vec::Vec<u8>,
    }

    impl P4Fifos {
        fn arrive(&mut self, bytes: &[u8]) {
            self.counted.extend(bytes);
            self.refill();
        }
        fn refill(&mut self) {
            if self.uncounted.is_none() {
                self.uncounted = self.counted.pop_front();
            }
        }
    }

    impl UartFifos for P4Fifos {
        fn rx_count(&self) -> usize {
            self.counted.len()
        }
        fn rx_uncounted(&self) -> bool {
            self.uncounted.is_some()
        }
        fn rx_take(&mut self) -> u8 {
            let byte = self.uncounted.take().expect("a byte");
            self.refill();
            byte
        }
        fn tx_queued(&self) -> usize {
            self.tx.len()
        }
        fn tx_capacity(&self) -> usize {
            128
        }
        fn tx_put(&mut self, byte: u8) {
            self.tx.push(byte);
        }
    }

    #[test]
    fn a_pump_takes_the_byte_the_count_leaves_out_and_fills_the_transmit_fifo() {
        let rings = UartRings::<64, 256>::new();
        let mut fifos = P4Fifos::default();
        fifos.arrive(b"frame\0");
        assert_eq!(fifos.rx_count(), 5, "the count leaves the last byte out");
        rings.pump(&mut fifos);
        let mut out = [0u8; 16];
        let n = rings.read(&mut out);
        assert_eq!(&out[..n], b"frame\0", "the delimiter came too");
        assert_eq!(rings.stats().uncounted, 1);

        assert_eq!(rings.write(&[7; 200]), 200);
        assert!(rings.pump(&mut fifos), "more waits than the FIFO takes");
        assert_eq!(fifos.tx.len(), 128);
        assert!(!rings.sent(&fifos));
        fifos.tx.clear();
        assert!(!rings.pump(&mut fifos), "the rest went");
        assert_eq!(fifos.tx.len(), 72);
        fifos.tx.clear();
        assert!(rings.sent(&fifos));

        fifos.arrive(&[1; 100]);
        rings.pump(&mut fifos);
        assert_eq!(
            rings.stats().lost,
            100 - 64,
            "past the ring's room is lost, and counted"
        );
    }
}
