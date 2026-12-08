#![no_std]
#![no_main]

mod storage;

use core::{
    cell::RefCell,
    fmt::{self, Write},
};
use cortex_m::{
    asm,
    interrupt::{Mutex, free},
    peripheral::NVIC,
};
use cortex_m_rt::entry;
use nrf51_pac::{self as pac, interrupt};
use storage::Storage;
use wakeframe_alarm_panel::*;
use wakeframe_kernel::{Device, Fault, Mailbox, Port, State, journal};

const ROW: u32 = 1 << 13;
const COL: u32 = 1 << 4;
const BUTTON_A: usize = 17;
const BUTTON_B: usize = 26;
const CONTACT_PIN: usize = 2; // micro:bit edge P1, active low
const TX: usize = 24;
const RX: usize = 25;

static EVENTS: Mutex<RefCell<Mailbox<16>>> = Mutex::new(RefCell::new(Mailbox::new()));

struct Serial;
impl Write for Serial {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        // Foreground owns TX, the ISR accesses only RX.
        let uart = unsafe { &*pac::UART0::ptr() };
        for byte in text.bytes() {
            uart.events_txdrdy.reset();
            uart.txd.write(|w| unsafe { w.bits(byte.into()) });
            while uart.events_txdrdy.read().bits() == 0 {}
        }
        Ok(())
    }
}

struct Board {
    flash: Storage,
    gpio: pac::GPIO,
}

impl Device for Board {
    fn checkpoint(&mut self, key: u8, state: State) -> Result<(), Fault> {
        if key != ALARM_KEY {
            return Err(Fault::Storage);
        }
        journal::save(&mut self.flash, state)
    }

    fn output(&mut self, port: Port, value: u32) {
        match port {
            INDICATOR => {
                if value == 0 {
                    self.gpio.outclr.write(|w| unsafe { w.bits(ROW) });
                } else {
                    self.gpio.outset.write(|w| unsafe { w.bits(ROW) });
                }
                let _ = writeln!(Serial, "alarm={value}");
            }
            TELEMETRY => {
                let _ = writeln!(Serial, "health={value}");
            }
            _ => unreachable!("unknown installed port"),
        }
    }
}

#[entry]
fn main() -> ! {
    let p = pac::Peripherals::take().unwrap();
    let gpio = p.GPIO;
    gpio.outclr.write(|w| unsafe { w.bits(ROW | COL) });
    gpio.dirset.write(|w| unsafe { w.bits(ROW | COL) });
    for pin in [BUTTON_A, BUTTON_B, CONTACT_PIN, RX] {
        gpio.pin_cnf[pin].write(|w| w.dir().input().input().connect().pull().pullup());
    }
    gpio.outset.write(|w| unsafe { w.bits(1 << TX) });
    gpio.dirset.write(|w| unsafe { w.bits(1 << TX) });
    let uart = p.UART0;
    uart.pseltxd.write(|w| unsafe { w.bits(TX as u32) });
    uart.pselrxd.write(|w| unsafe { w.bits(RX as u32) });
    uart.baudrate.write(|w| w.baudrate().baud115200());
    uart.enable.write(|w| w.enable().enabled());
    uart.tasks_starttx.write(|w| unsafe { w.bits(1) });
    uart.tasks_startrx.write(|w| unsafe { w.bits(1) });
    uart.intenset.write(|w| w.rxdrdy().set());

    let mut board = Board {
        flash: Storage(p.NVMC),
        gpio,
    };
    let saved = journal::recover(&board.flash).unwrap_or_default();
    let mut agents = install(saved);
    let _ = writeln!(Serial, "wakeframe microbit-v1");
    let _ = writeln!(Serial, "restore={},{}", saved[0], saved[1]);
    free(|cs| EVENTS.borrow(cs).borrow_mut().push(BOOT.event(0)));

    // 16 MHz / 16 = 1 MHz; COMPARE0 clears the counter every 20 ms.
    let timer = p.TIMER0;
    timer.prescaler.write(|w| unsafe { w.bits(4) });
    timer.cc[0].write(|w| unsafe { w.bits(20_000) });
    timer.shorts.write(|w| w.compare0_clear().enabled());
    timer.intenset.write(|w| w.compare0().set());
    unsafe {
        NVIC::unmask(pac::Interrupt::TIMER0);
        NVIC::unmask(pac::Interrupt::UART0);
    }
    timer.tasks_start.write(|w| unsafe { w.bits(1) });

    let mut reported_drops = 0;
    loop {
        let (event, drops) = free(|cs| {
            let mut events = EVENTS.borrow(cs).borrow_mut();
            let event = events.pop();
            // A pending IRQ wakes WFI even while PRIMASK defers its handler.
            if event.is_none() {
                asm::dsb();
                asm::wfi();
            }
            (event, events.dropped)
        });
        if drops != reported_drops {
            let _ = writeln!(Serial, "mailbox.dropped={drops}");
            reported_drops = drops;
        }
        if let Some(event) = event {
            let _ = writeln!(Serial, "event={},{}", event.topic.0, event.value);
            for (id, agent) in agents.iter_mut().enumerate() {
                if let Err(fault) = agent.dispatch(event, &mut board) {
                    let _ = writeln!(Serial, "agent={id} fault={fault:?}");
                }
            }
        }
    }
}

#[interrupt]
fn UART0() {
    let uart = unsafe { &*pac::UART0::ptr() };
    if uart.events_rxdrdy.read().bits() != 0 {
        uart.events_rxdrdy.reset();
        let event = match uart.rxd.read().bits() as u8 {
            b'!' => CONTACT.event(1),
            b'c' => RESET.event(0),
            _ => return,
        };
        free(|cs| EVENTS.borrow(cs).borrow_mut().push(event));
    }
}

#[interrupt]
fn TIMER0() {
    static mut LAST: u32 = 0;
    static mut STABLE: u32 = 0;
    static mut TICKS: u8 = 0;
    let timer = unsafe { &*pac::TIMER0::ptr() };
    timer.events_compare[0].reset();
    let pins = unsafe { &*pac::GPIO::ptr() }.in_.read().bits();
    let pressed = !pins & ((1 << BUTTON_A) | (1 << BUTTON_B) | (1 << CONTACT_PIN));
    free(|cs| {
        let mut events = EVENTS.borrow(cs).borrow_mut();
        if pressed == *LAST {
            let edges = pressed & !*STABLE;
            *STABLE = pressed;
            if edges & ((1 << BUTTON_A) | (1 << CONTACT_PIN)) != 0 {
                events.push(CONTACT.event(1));
            } else if edges & (1 << BUTTON_B) != 0 {
                events.push(RESET.event(0));
            }
        }
        *LAST = pressed;
        *TICKS += 1;
        if *TICKS == 50 {
            *TICKS = 0;
            events.push(HEARTBEAT.event(0));
        }
    });
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    cortex_m::interrupt::disable();
    loop {
        asm::wfi();
    }
}
