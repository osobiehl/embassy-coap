#![no_std]
#![no_main]

extern crate alloc;
use core::ptr::addr_of_mut;
use defmt::*;
use defmt_rtt as _; // global logger
use embassy_executor::Spawner;
use embassy_stm32::crc::{self, Crc};
use embassy_stm32::pac;
use embassy_stm32::usart::Config as UartConfig;
use embassy_stm32::usart::Uart;
use embassy_stm32::usb::Driver;
use embassy_stm32::{
    bind_interrupts,
    peripherals,
    rng, usart, usb, Config,
};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::Duration;
use embassy_usb::class::cdc_acm::{CdcAcmClass, State};
use embassy_usb::{Builder, Config as UsbConfig};
use ibus_redirect::{ibus_half_duplex_task, CarrierSenseBackoffCaluator};
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{Ipv4Packet, Ipv4Repr, UdpPacket};
use usb_setup::{usb_read_task, usb_write_task, usb_task, StmUsbDriver};

use panic_probe as _;
use static_cell::StaticCell;

bind_interrupts!(struct Irqs {
    OTG_FS => usb::InterruptHandler<peripherals::USB_OTG_FS>;
    RNG => rng::InterruptHandler<peripherals::RNG>;
    LPUART1 => usart::InterruptHandler<peripherals::LPUART1>;
});

use embassy_sync::channel::{self};

const MAX_MESSAGES_CHANNEL: usize = 15;

use alloc::vec::Vec;
pub type MessageChannel = channel::Channel<NoopRawMutex, Vec<u8>, MAX_MESSAGES_CHANNEL>;
pub type ChannelSender = channel::Sender<'static, NoopRawMutex, Vec<u8>, MAX_MESSAGES_CHANNEL>;
pub type ChannelReceiver = channel::Receiver<'static, NoopRawMutex, Vec<u8>, MAX_MESSAGES_CHANNEL>;

use embedded_alloc::LlffHeap as Heap;
mod ibus_redirect;
mod ipv4_packet_reconstructor;
mod usb_setup;

#[global_allocator]
static HEAP: Heap = Heap::empty();

pub const MTU: usize = 1514;

use core::mem::MaybeUninit;
const HEAP_SIZE: usize = 100_000;
static mut HEAP_MEM: [MaybeUninit<u8>; HEAP_SIZE] = [MaybeUninit::uninit(); HEAP_SIZE];

pub struct CarrierSenseTimer {
    _pin: peripherals::PB6,
}

impl CarrierSenseTimer {
    // HSI = 16 MHz, baud = 500 kbaud
    // Ticks per bit = 16_000_000 / 500_000 = 32
    // Number of inactive bits to consider line idle = 12
    // (1 stop bit + 11 idle bits minimum, matching C++ reference)
    // ARR = 32 * 12 = 384
    const CARRIER_SENSE_ARR: u16 = 384;

    pub fn new(pin: peripherals::PB6) -> Self {
        // --- Configure PB6 as AF1 (LPTIM1_IN1) ---
        // GPIOB clock should already be enabled by embassy init
        let gpio = pac::GPIOB;
        // Set pin 6 to alternate function mode
        gpio.moder().modify(|w| w.set_moder(6, pac::gpio::vals::Moder::ALTERNATE));
        // Set AF1 (LPTIM1_IN1) in AFR low register for pin 6
        gpio.afr(0).modify(|w| w.set_afr(6, 1));
        // No pull-up/pull-down
        gpio.pupdr().modify(|w| w.set_pupdr(6, pac::gpio::vals::Pupdr::FLOATING));
        // Push-pull output type (for AF mode)
        gpio.otyper().modify(|w| w.set_ot(6, pac::gpio::vals::Ot::PUSH_PULL));
        // Low speed is fine for carrier sense input
        gpio.ospeedr().modify(|w| w.set_ospeedr(6, pac::gpio::vals::Ospeedr::LOW_SPEED));

        // --- Enable LPTIM1 peripheral clock ---
        pac::RCC.apb3enr().modify(|w| w.set_lptim1en(true));
        cortex_m::asm::delay(16); // brief delay for clock to stabilize

        let lptim = pac::LPTIM1;

        // --- Ensure LPTIM1 is disabled before configuring ---
        lptim.cr().write(|w| w.set_enable(false));
        cortex_m::asm::delay(16);

        // --- Configure LPTIM1 CFGR ---
        // - Prescaler: /1 (no division, running at HSI = 16 MHz)
        // - Trigger: falling edge on source 0 (GPIO/IN1 = PB6)
        // - Timeout mode: enabled (retriggerable - each trigger resets counter)
        // - Preload: end of period (matching C++ reference)
        lptim.cfgr().write(|w| {
            w.set_presc(pac::lptim::vals::Presc::DIV1);
            w.set_trigen(pac::lptim::vals::Trigen::FALLING_EDGE);
            w.set_trigsel(0); // trigger source 0 = GPIO (LPTIM1_IN1)
            w.set_timout(true); // timeout/retriggerable mode
            w.set_preload(true); // update at end of period
        });

        // --- Configure CFGR2: input source selection ---
        // IN1SEL = 0 (GPIO pin), explicitly set to match C++ HAL_LPTIM_Init
        lptim.cfgr2().write(|w| {
            w.set_insel(0, 0); // IN1SEL = 0 (GPIO)
            w.set_insel(1, 0); // IN2SEL = 0 (GPIO)
        });

        // --- Configure CCMR: enable channel 1 in output compare mode ---
        // The C++ code calls HAL_LPTIM_OC_ConfigChannel which sets CC1E.
        // On STM32U5 LPTIM v2, this may be required for proper operation.
        lptim.ccmr(0).modify(|w| {
            w.set_ccsel(0, pac::lptim::vals::Ccsel::OUTPUT_COMPARE);
            w.set_cce(0, true); // enable channel 1
        });

        // --- Enable LPTIM1 ---
        lptim.cr().write(|w| w.set_enable(true));
        cortex_m::asm::delay(100); // wait for enable to take effect

        // --- Set ARR (auto-reload period = carrier sense timeout) ---
        lptim.icr().write(|w| w.set_arrokcf(true)); // clear ARROK flag first
        lptim.arr().write(|w| w.set_arr(Self::CARRIER_SENSE_ARR));
        // Wait for ARR write to be acknowledged
        while !lptim.isr().read().arrok() {}
        lptim.icr().write(|w| w.set_arrokcf(true));

        // --- Set CCR1 = 0 (matching C++ HAL_LPTIM_OnePulse_Start) ---
        lptim.ccr(0).write(|w| w.set_ccr(0));

        // --- Start in single mode (matching C++ HAL_LPTIM_OnePulse_Start) ---
        // With TIMOUT enabled, after reaching ARR the counter resets to 0 and
        // waits for the next trigger. This effectively gives retriggerable
        // one-shot behavior without software intervention.
        lptim.cr().modify(|w| w.set_sngstrt(true));

        // Diagnostic: read back register values to verify configuration
        info!("LPTIM1 carrier sense initialized (ARR={})", Self::CARRIER_SENSE_ARR);
        info!("  CFGR=0x{:08x}", lptim.cfgr().read().0);
        info!("  CFGR2=0x{:08x}", lptim.cfgr2().read().0);
        info!("  CCMR=0x{:08x}", lptim.ccmr(0).read().0);
        info!("  CR=0x{:08x}", lptim.cr().read().0);
        info!("  ARR={}", lptim.arr().read().arr());

        Self { _pin: pin }
    }

    /// Returns true if the internal bus is idle.
    ///
    /// In timeout mode: CNT == 0 means the counter timed out (reached ARR)
    /// and is waiting for the next trigger edge. This indicates no bus activity
    /// for at least ARR ticks (~24 µs at 16 MHz).
    pub fn line_idle(&self) -> bool {
        let lptim = pac::LPTIM1;
        // LPTIM CNT must be read twice for consistency (async clock domains)
        let cnt = loop {
            let a = lptim.cnt().read().cnt();
            let b = lptim.cnt().read().cnt();
            if a == b {
                break a;
            }
        };
        if cnt != 0 {
            info!("carrier sense: line busy (cnt={})", cnt);
        }
        cnt == 0
    }
}

pub fn log_packet(receive_ipv4_packet: &[u8], msg: &str) {
    match Ipv4Packet::new_checked(&receive_ipv4_packet) {
        Ok(packet) => {
            let Ok(repr) = Ipv4Repr::parse(&packet, &ChecksumCapabilities::default()) else {
                debug!("packet log: not a packet");
                return;
            };

            debug!("{}", msg);
            debug!("packet repr: {:?}", repr);
            if let Ok(udp) = UdpPacket::new_checked(packet.payload()) {
                udp.src_port();
                udp.dst_port();
                info!(
                    "udp packet: src: {:?}, dst: {:?}",
                    udp.src_port(),
                    udp.dst_port()
                )
            } else {
                warn!("packet is not udp packet: {:?}", repr);
            }
        }

        Err(e) => warn!("packet parse failed: {:?}", e),
    }
}

macro_rules! create_static_channel {
    () => {{
        static IBUS_CHANNEL: StaticCell<MessageChannel> = StaticCell::new();
        let ibus_channel = IBUS_CHANNEL.init_with(MessageChannel::new);
        let send_to_ibus_channel = ibus_channel.sender();
        let receive_from_ibus_channel = ibus_channel.receiver();
        (send_to_ibus_channel, receive_from_ibus_channel)
    }};
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    info!("Hello World!");
    info!("initializing heap");
    unsafe { HEAP.init(addr_of_mut!(HEAP_MEM) as usize, HEAP_SIZE) };
    info!("heap initialized");

    let mut config = Config::default();
    {
        use embassy_stm32::rcc::*;
        config.rcc.hsi = true;
        config.rcc.pll1 = Some(Pll {
            source: PllSource::HSI, // 16 MHz
            prediv: PllPreDiv::DIV1,
            mul: PllMul::MUL10,
            divp: None,
            divq: None,
            divr: Some(PllDiv::DIV1), // 160 MHz
        });
        config.rcc.sys = Sysclk::PLL1_R;
        config.rcc.voltage_range = VoltageScale::RANGE1;
        config.rcc.hsi48 = Some(Hsi48Config {
            sync_from_usb: true,
        }); // needed for USB
        config.rcc.mux.iclksel = mux::Iclksel::HSI48; // USB uses ICLK
        config.rcc.mux.lptim1sel = mux::Lptimsel::HSI; // LPTIM1 clocked from HSI (16 MHz)
    }

    let peripherals_instance = embassy_stm32::init(config);
    let mut config = UartConfig::default();
    config.baudrate = 500_000;

    let timer = CarrierSenseTimer::new(peripherals_instance.PB6);

    let uart = Uart::new(
        peripherals_instance.LPUART1,
        peripherals_instance.PA3,
        peripherals_instance.PA2,
        Irqs,
        peripherals_instance.GPDMA1_CH4,
        peripherals_instance.GPDMA1_CH5,
        config,
    )
    .expect("could not initialize UART");

    let (uart_sender_component, uart_receiver_component) = uart.split();

    // Create the USB driver
    static EP_OUT_BUFFER: StaticCell<[u8; 256]> = StaticCell::new();
    let ep_out_buffer = EP_OUT_BUFFER.init_with(|| [0u8; 256]);

    let mut config = embassy_stm32::usb::Config::default();
    config.vbus_detection = false;
    let driver: StmUsbDriver = Driver::new_fs(
        peripherals_instance.USB_OTG_FS,
        Irqs,
        peripherals_instance.PA12,
        peripherals_instance.PA11,
        ep_out_buffer,
        config,
    );

    let mut config = UsbConfig::new(0xc0de, 0xcafe);
    config.manufacturer = Some("Mad Joe");
    config.product = Some("IBUS adapter V2");
    config.serial_number = Some("12345678");
    config.max_power = 100;
    config.max_packet_size_0 = 64;

    // Create embassy-usb DeviceBuilder using the driver and config.
    static CONFIG_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static BOS_DESC: StaticCell<[u8; 256]> = StaticCell::new();
    static CONTROL_BUF: StaticCell<[u8; 128]> = StaticCell::new();
    let mut builder = Builder::new(
        driver,
        config,
        &mut CONFIG_DESC.init([0; 256])[..],
        &mut BOS_DESC.init([0; 256])[..],
        &mut [], // no msos descriptors
        &mut CONTROL_BUF.init([0; 128])[..],
    );

    // Channels for communication between USB and UART tasks
    let (send_to_uart_task, receive_from_usb_channel) = create_static_channel!();
    let (send_to_usb_task, receive_from_uart_channel) = create_static_channel!();

    // Create CDC ACM class
    static STATE: StaticCell<State> = StaticCell::new();
    let class = CdcAcmClass::new(&mut builder, STATE.init(State::new()), 64);

    // Build the USB device
    let usb = builder.build();

    unwrap!(spawner.spawn(usb_task(usb)));

    let (sender, receiver) = class.split();

    // CRC for internal bus packet integrity
    let crc = Crc::new(
        peripherals_instance.CRC,
        unwrap!(crc::Config::new(
            crc::InputReverseConfig::Byte,
            true,
            crc::PolySize::Width16,
            0x0000_0000,
            0x1021,
        )),
    );

    // USB read task: reads from USB CDC, SLIP-decodes, adds CRC, sends to UART
    unwrap!(spawner.spawn(usb_read_task(receiver, send_to_uart_task, crc)));

    // USB write task: receives IP packets from UART, SLIP-encodes, writes to USB CDC
    unwrap!(spawner.spawn(usb_write_task(sender, receive_from_uart_channel)));

    let rng = embassy_stm32::rng::Rng::new(peripherals_instance.RNG, Irqs);
    let backoff_calculator =
        CarrierSenseBackoffCaluator::new(5, Duration::from_micros(1300), 512, rng);

    unwrap!(spawner.spawn(ibus_half_duplex_task(
        uart_sender_component,
        receive_from_usb_channel,
        uart_receiver_component,
        ipv4_packet_reconstructor::Ipv4PacketParser::new(send_to_usb_task),
        timer,
        backoff_calculator
    )));
}
