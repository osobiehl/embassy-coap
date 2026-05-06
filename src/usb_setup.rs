extern crate alloc;
use alloc::vec;
use alloc::vec::Vec;
use defmt::*;
use defmt_rtt as _; // global logger
use embassy_stm32::crc::Crc;
use embassy_stm32::peripherals;
use embassy_usb::class::cdc_acm::{Receiver, Sender};
use embassy_usb::UsbDevice;
use serial_line_ip::{Decoder, Encoder};

use panic_probe as _;

use crate::{ChannelReceiver, ChannelSender, MTU};

pub type StmUsbDriver<'a> = embassy_stm32::usb::Driver<'a, peripherals::USB_OTG_FS>;

#[embassy_executor::task]
pub async fn usb_task(mut device: UsbDevice<'static, StmUsbDriver<'static>>) -> ! {
    device.run().await
}

/// Reads from USB CDC ACM, SLIP-decodes the incoming data, appends CRC, and
/// sends the resulting IP packets to the internal bus channel.
#[embassy_executor::task]
pub async fn usb_read_task(
    mut rx: Receiver<'static, StmUsbDriver<'static>>,
    send_to_uart: ChannelSender,
    mut crc: Crc<'static>,
) -> ! {
    let mut read_buf = [0u8; 64];
    let mut slip_decode_buf = [0u8; 2000];
    let mut next_packet: Vec<u8> = vec![];
    let mut slip_decoder = Decoder::new();

    info!("USB CDC read task started, waiting for host to open port...");

    loop {
        // Wait until host opens the serial port (asserts DTR)
        rx.wait_connection().await;
        info!("USB CDC connected (read), starting packet reception");

        loop {
            let n = match rx.read_packet(&mut read_buf).await {
                Ok(n) => n,
                Err(e) => {
                    warn!("USB read disconnected: {:?}", e);
                    slip_decoder = Decoder::new();
                    next_packet.clear();
                    break;
                }
            };

            if n == 0 {
                continue;
            }
            info!("read {} bytes from USB", n);

            // Feed received bytes through SLIP decoder
            let mut offset = 0;
            while offset < n {
                match slip_decoder.decode(&read_buf[offset..n], &mut slip_decode_buf) {
                    Ok((bytes_processed, output_slice, is_end_of_packet)) => {
                        offset += bytes_processed;

                        if next_packet.len() + output_slice.len() > MTU {
                            warn!("packet too large ({}+{} > {}), discarding",
                                next_packet.len(), output_slice.len(), MTU);
                            next_packet.clear();
                            slip_decoder = Decoder::new();
                            break;
                        }
                        next_packet.extend_from_slice(output_slice);

                        if is_end_of_packet {
                            if !next_packet.is_empty() {
                                // Append CRC16 for internal bus integrity
                                let crc_val = crc.feed_bytes(&next_packet) as u16;
                                crc.reset();
                                next_packet.extend_from_slice(crc_val.to_le_bytes().as_ref());

                                debug!(
                                    "SLIP decoded packet ({} bytes), sending to ibus",
                                    next_packet.len()
                                );
                                send_to_uart.send(core::mem::take(&mut next_packet)).await;
                            }
                            slip_decoder = Decoder::new();
                        }
                    }
                    Err(e) => {
                        warn!("SLIP decode error: {:?}", Debug2Format(&e));
                        slip_decoder = Decoder::new();
                        next_packet.clear();
                        break;
                    }
                }
            }
        }
    }
}

/// Receives IP packets from the internal bus (with CRC appended), strips the CRC,
/// SLIP-encodes, and writes to USB CDC ACM.
#[embassy_executor::task]
pub async fn usb_write_task(
    mut tx: Sender<'static, StmUsbDriver<'static>>,
    receive_from_uart: ChannelReceiver,
) -> ! {
    let mut encode_buf = [0u8; 2000];

    info!("USB CDC write task started, waiting for host to open port...");

    loop {
        tx.wait_connection().await;
        info!("USB CDC connected (write)");

        loop {
            let packet = receive_from_uart.receive().await;

            // Strip the 2-byte CRC appended by the internal bus
            if packet.len() < 3 {
                warn!("packet too short to contain IP data + CRC");
                continue;
            }
            let ip_data = &packet[..packet.len() - 2];

            // SLIP-encode the IP packet
            let mut encoder = Encoder::new();
            let bytes_written = match encoder.encode(ip_data, &mut encode_buf) {
                Ok(t) => t.written,
                Err(e) => {
                    warn!("SLIP encode error: {:?}", Debug2Format(&e));
                    continue;
                }
            };
            let finish_bytes = match encoder.finish(&mut encode_buf[bytes_written..]) {
                Ok(b) => b.written,
                Err(e) => {
                    warn!("SLIP finish error: {:?}", Debug2Format(&e));
                    continue;
                }
            };
            let total = bytes_written + finish_bytes;

            // Send in chunks of max_packet_size (64 bytes)
            let mut sent = 0;
            while sent < total {
                let chunk_end = core::cmp::min(sent + 64, total);
                if let Err(e) = tx.write_packet(&encode_buf[sent..chunk_end]).await {
                    warn!("USB write error: {:?}", e);
                    break;
                }
                sent = chunk_end;
            }
            debug!("SLIP encoded {} bytes sent to USB", total);
        }
    }
}
