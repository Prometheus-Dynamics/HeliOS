# ESP32-P4 UART: the receive FIFO's count leaves a byte out

**Rule:** on the ESP32-P4, read a UART's receive FIFO while `UART_STATUS.rxfifo_cnt != 0` **or** the receive
async FIFO is not empty (`UART_AFIFO_STATUS.rx_afifo_empty` clear). Reading by the count alone leaves the last byte
of every burst unread until the next byte arrives.

## Why

The P4's UART receive path has an asynchronous FIFO (the "APB RX AFIFO") between the receive FIFO, which runs on
the UART's own clock, and the register the CPU reads. `rxfifo_cnt` counts the receive FIFO only. A byte that has
moved on into the async FIFO is not counted: when the count reads 0, one byte can still be waiting there. A read
loop that stops at a count of 0 leaves that byte behind. The next byte to arrive makes the count 1, and the read
that follows returns the old byte. The stream runs a byte late.

esp-hal 1.2.3 reads the same way (`uart/low_level`: `rx_fifo_count` is `rxfifo_cnt`, and `read_buffered` reads that
many bytes), so every esp-hal user on a P4 has the same blind spot. The ESP32's own FIFO-count erratum is handled
there; this one is not.

## How it showed

The P4 board's Orion link on UART0, dev.1141. Measured from the host through Orion on the bench, 2026-12-05:

- A call alone took 0.3–2.5 s (median 2013 ms). Calls back to back took exactly 2011 ms each. The C3 on the same
  host path answered in 26–42 ms.
- Send call A, then call B 300, 600 or 900 ms later: A finished 14–17 ms after B was sent, every time. A frame's
  last byte (its delimiter) waited for the host's next bytes. With nothing else to send, those came with the next
  heartbeat, 2 s on.
- The board itself answered at once. Its heap and loop were steady throughout.

## The fix here

- `helios-mcu/src/serial.rs`: `UartFifos::rx_uncounted` is the async FIFO's "not empty", and `UartRings::pump`
  drains while the count or that bit says a byte is there. It counts the bytes it found that way, and the journal
  reports the count with the link's health lines.
- `esp32-p4-wifi6-poe-eth/src/board.rs`: UART0's interrupt (receive FIFO full, receive idle timeout, transmit FIFO
  empty) pumps into two 8 KiB rings, and the loop pumps on every read and write too, so a byte that raised no
  interrupt still arrives within a pass.
- `helios-mcu/src/orion.rs`: the test `a_p4_uart_read_by_its_count_alone_holds_each_call_until_the_host_sends_again`
  models the async FIFO. Read by the count alone, every call waits for the host's next frame. Through the pump,
  every call answers within the loop's next pass.

This would make a short upstream report for esp-hal: the P4's `rx_fifo_count` and `read_buffered`, with the rule
above.
