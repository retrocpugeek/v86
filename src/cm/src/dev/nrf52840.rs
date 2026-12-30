//! Nordic nRF52840 peripherals, as far as the vehicle tracker's firmware uses
//! them: CLOCK/POWER, GPIO, GPIOTE, UARTE, SPIM, TWIM, SAADC, RTC, NVMC, WDT,
//! RNG, TEMP, FICR and UICR; dev/nrf_radio.rs
//! has those of Bluetooth. Offsets are the Product Specification's. What is
//! on the pins comes from a `Pins` implementation (dev/t114.rs).

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::bus::{Bus, Device, Memory};
use crate::dev::nrf_radio::{self, Aether};

pub const CPU_HZ: u64 = 64_000_000;
pub const FLASH_SIZE: usize = 1 << 20;
pub const RAM_SIZE: usize = 256 << 10;
const NEVER: u64 = u64::MAX;

/// The board, as the chip's pins see it. P1.xx is 32 + xx.
pub trait Pins {
    /// The level at an input pin.
    fn input(&mut self, pin: usize, now: u64) -> bool;
    /// The levels the chip drives have changed (`None`: not driven).
    fn outputs(&mut self, levels: &[Option<bool>; 48], now: u64);
    /// An SPI transfer with this clock, data out and data in pin.
    fn spi(&mut self, pins: [usize; 3], tx: &[u8], now: u64) -> Vec<u8>;
    /// An I2C write then read; None if nothing acknowledges the address.
    fn i2c(&mut self, pins: [usize; 2], addr: u8, tx: &[u8], rx: usize, now: u64) -> Option<Vec<u8>>;
    fn uart_out(&mut self, pin: usize, baud: u32, data: &[u8], now: u64);
    /// The next byte due at a serial input, and when; taken if `take`.
    fn uart_in(&mut self, pin: usize, baud: u32, take: bool, now: u64) -> Option<(u64, u8)>;
    /// Millivolts at an analogue input pin.
    fn analogue(&mut self, pin: usize) -> u32;
    fn usb_power(&self) -> bool;
    fn celsius(&self) -> f32;
    fn update(&mut self, now: u64);
    fn next_event_ns(&self) -> u64;
}

pub type Board = Rc<RefCell<dyn Pins>>;

/// Registers that hold what's written, INTEN's set/clear pair and events.
pub(crate) struct Regs {
    r: Vec<u32>,
}

impl Regs {
    pub fn new() -> Regs { Regs { r: vec![0; 0x400] } }
    pub fn get(&self, off: u32) -> u32 { self.r[off as usize / 4] }
    pub fn set(&mut self, off: u32, v: u32) { self.r[off as usize / 4] = v; }
    pub fn event(&mut self, off: u32) { self.set(off, 1); }
    /// The usual write: INTENSET/INTENCLR and plain registers. Tasks aren't kept.
    pub fn write(&mut self, off: u32, v: u32) {
        match off {
            0x000..=0x0ff => {}
            0x304 => self.r[0x300 / 4] |= v,
            0x308 => self.r[0x300 / 4] &= !v,
            _ => self.set(off, v),
        }
    }
    pub fn read(&self, off: u32) -> u32 {
        match off {
            0x000..=0x0ff => 0,
            0x304 | 0x308 => self.get(0x300),
            _ => self.get(off),
        }
    }
    /// Any enabled event set (event n is at 0x100 + 4n and bit n of INTEN)
    pub fn irq(&self) -> bool {
        let en = self.get(0x300);
        en != 0 && (0..32).any(|n| en >> n & 1 != 0 && self.get(0x100 + n * 4) != 0)
    }
}

fn pin(psel: u32) -> usize { if psel >> 31 != 0 { usize::MAX } else { (psel & 0x3f) as usize } }

/// The chip's resets and how long its parts have run, for the host.
#[derive(Default)]
pub struct ChipState {
    pub watchdog_reset: bool,
    pub reset_reason: u32,
}

// ---- CLOCK and POWER ----

struct ClockPower {
    r: Regs,
    board: Board,
    chip: Rc<RefCell<ChipState>>,
    usb: bool,
    /// When the 32 MHz crystal is steady; NEVER while it's off
    crystal: Rc<Cell<u64>>,
    air: Aether,
    who: usize,
}

/// The crystal's start-up time
const CRYSTAL_NS: u64 = 360_000;

impl Device for ClockPower {
    fn update(&mut self, _now: u64) {
        self.usb = self.board.borrow().usb_power();
        self.r.event(if self.usb { 0x11c } else { 0x120 });
    }
    fn next_event_ns(&self) -> u64 { if self.usb != self.board.borrow().usb_power() { 0 } else { NEVER } }
    fn read(&mut self, off: u32, _size: u32, _now: u64) -> u32 {
        match off {
            0x400 => self.chip.borrow().reset_reason,
            0x438 => self.board.borrow().usb_power() as u32 * 3,
            _ => self.r.read(off),
        }
    }
    fn write(&mut self, off: u32, _size: u32, v: u32, now: u64) {
        match off {
            0x000 if v == 1 => {
                self.r.event(0x100);
                self.r.set(0x40c, 1 << 16 | 1);
                if self.crystal.get() == NEVER {
                    self.crystal.set(now + CRYSTAL_NS);
                }
            }
            0x004 if v == 1 => {
                self.r.set(0x40c, 0);
                let since = self.crystal.replace(NEVER);
                if since != NEVER {
                    self.air.borrow_mut().used[self.who].crystal += (now + CRYSTAL_NS).saturating_sub(since);
                }
            }
            0x008 if v == 1 => {
                self.r.event(0x104);
                let src = self.r.get(0x518);
                self.r.set(0x418, 1 << 16 | src & 3);
            }
            0x400 => self.chip.borrow_mut().reset_reason &= !v,
            _ => self.r.write(off, v),
        }
    }
    fn irq(&self) -> bool { self.r.irq() }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

// ---- GPIO (both ports) and GPIOTE ----

#[derive(Default)]
struct PinState {
    out: [u32; 2],
    dir: [u32; 2],
    cnf: Vec<u32>,
    levels: Vec<bool>,
    changed: bool,
}

impl PinState {
    /// DETECT: some pin is at the level its SENSE field waits for.
    fn detect(&self, board: &Board, now: u64) -> bool {
        self.cnf.iter().enumerate().any(|(p, c)| match c >> 16 & 3 {
            2 => board.borrow_mut().input(p, now),
            3 => !board.borrow_mut().input(p, now),
            _ => false,
        })
    }
}

struct Gpio {
    pins: Rc<RefCell<PinState>>,
    board: Board,
}

impl Gpio {
    fn drive(&self, now: u64) {
        let mut levels = [None; 48];
        let mut p = self.pins.borrow_mut();
        for (i, l) in levels.iter_mut().enumerate() {
            let (port, bit) = (i / 32, i % 32);
            // PIN_CNF's bit 0 and DIR are the same bit
            if p.dir[port] >> bit & 1 != 0 {
                *l = Some(p.out[port] >> bit & 1 != 0);
            }
        }
        p.changed = true;
        drop(p);
        self.board.borrow_mut().outputs(&levels, now);
    }
}

impl Device for Gpio {
    fn read(&mut self, off: u32, _size: u32, now: u64) -> u32 {
        let (port, off) = if off >= 0x800 { (1, off - 0x300) } else { (0, off) };
        let p = self.pins.borrow();
        match off {
            0x504 | 0x508 | 0x50c => p.out[port],
            0x514 | 0x518 | 0x51c => p.dir[port],
            0x510 => {
                let mut b = self.board.borrow_mut();
                (0..if port == 0 { 32 } else { 16 }).fold(0, |v, i| {
                    let level = if p.dir[port] >> i & 1 != 0 { p.out[port] >> i & 1 != 0 } else { b.input(port * 32 + i, now) };
                    v | (level as u32) << i
                })
            }
            0x700..=0x77f => p.cnf[port * 32 + (off as usize - 0x700) / 4],
            _ => 0,
        }
    }
    fn write(&mut self, off: u32, _size: u32, v: u32, now: u64) {
        // P1's registers are 0x300 above P0's: P0's PIN_CNF end at 0x77f
        let (port, off) = if off >= 0x800 { (1, off - 0x300) } else { (0, off) };
        {
            let mut p = self.pins.borrow_mut();
            match off {
                0x504 => p.out[port] = v,
                0x508 => p.out[port] |= v,
                0x50c => p.out[port] &= !v,
                0x514 => p.dir[port] = v,
                0x518 => p.dir[port] |= v,
                0x51c => p.dir[port] &= !v,
                0x700..=0x77f => {
                    let i = (off as usize - 0x700) / 4;
                    p.cnf[port * 32 + i] = v;
                    p.dir[port] = p.dir[port] & !(1 << i) | (v & 1) << i;
                }
                _ => return,
            }
        }
        self.drive(now);
    }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

struct Gpiote {
    r: Regs,
    pins: Rc<RefCell<PinState>>,
    board: Board,
    detect: bool,
}

impl Gpiote {
    fn look(&mut self, now: u64) {
        self.pins.borrow_mut().changed = false;
        for ch in 0..8 {
            let c = self.r.get(0x510 + ch * 4);
            if c & 3 != 1 {
                continue;
            }
            let p = (c >> 8 & 0x3f) as usize;
            let level = self.board.borrow_mut().input(p, now);
            let was = std::mem::replace(&mut self.pins.borrow_mut().levels[p], level);
            let polarity = c >> 16 & 3;
            if level != was && (polarity == 3 || polarity == if level { 1 } else { 2 }) {
                self.r.event(0x100 + ch * 4);
            }
        }
        let detect = self.pins.borrow().detect(&self.board, now);
        if detect && !self.detect {
            self.r.event(0x17c);
        }
        self.detect = detect;
    }
}

impl Device for Gpiote {
    fn read(&mut self, off: u32, _size: u32, _now: u64) -> u32 { self.r.read(off) }
    fn write(&mut self, off: u32, _size: u32, v: u32, now: u64) {
        self.r.write(off, v);
        if (0x510..0x530).contains(&off) && v & 3 == 1 {
            let p = (v >> 8 & 0x3f) as usize;
            let level = self.board.borrow_mut().input(p, now);
            self.pins.borrow_mut().levels[p] = level;
        }
    }
    fn update(&mut self, now: u64) {
        self.board.borrow_mut().update(now);
        self.look(now);
    }
    fn next_event_ns(&self) -> u64 { if self.pins.borrow().changed { 0 } else { self.board.borrow().next_event_ns() } }
    // (PORT is bit 31 of INTEN, and at 0x17c: event 31)
    fn irq(&self) -> bool { self.r.irq() }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

// ---- UARTE ----

struct Uarte {
    r: Regs,
    board: Board,
    rx: Option<(u32, u32)>, // pointer, bytes so far
    receiving: bool,
    fifo: Vec<u8>,
    start_tx: bool,
    tx_done: u64,
    pub lost: u64,
}

impl Uarte {
    fn new(board: Board) -> Uarte {
        Uarte { r: Regs::new(), board, rx: None, receiving: false, fifo: Vec::new(), start_tx: false, tx_done: NEVER, lost: 0 }
    }
    fn enabled(&self) -> bool { self.r.get(0x500) == 8 }
    fn baud(&self) -> u32 { (self.r.get(0x524) as u64 * 16_000_000 >> 32) as u32 }
    /// Bytes that can go straight to memory
    fn space(&self) -> usize {
        let max = self.r.get(0x538);
        let next = if self.r.get(0x200) & 1 << 5 != 0 { max } else { 0 };
        (self.rx.map_or(0, |(_, n)| max.saturating_sub(n)) + next) as usize
    }
    fn start_rx(&mut self) {
        self.rx = Some((self.r.get(0x534), 0));
        self.receiving = true;
        self.r.event(0x14c);
    }
}

impl Device for Uarte {
    fn read(&mut self, off: u32, _size: u32, _now: u64) -> u32 { self.r.read(off) }
    fn write(&mut self, off: u32, _size: u32, v: u32, _now: u64) {
        if self.enabled() && v == 1 {
            match off {
                0x000 => self.start_rx(),
                0x004 => {
                    self.rx = None;
                    self.receiving = false;
                    self.r.event(0x144);
                }
                0x008 => self.start_tx = true,
                0x00c => self.r.event(0x158),
                _ => {}
            }
        }
        self.r.write(off, v);
    }
    fn update(&mut self, now: u64) {
        if self.tx_done <= now {
            self.tx_done = NEVER;
            self.r.event(0x120);
        }
        if self.enabled() {
            let (p, baud) = (pin(self.r.get(0x514)), self.baud());
            loop {
                let next = self.board.borrow_mut().uart_in(p, baud, false, now);
                if !next.is_some_and(|(at, _)| at <= now) {
                    break;
                }
                let (_, b) = self.board.borrow_mut().uart_in(p, baud, true, now).unwrap();
                if self.fifo.len() < 6 + self.space() && self.receiving { self.fifo.push(b) } else { self.lost += 1 }
            }
        }
    }
    fn master(&mut self, mem: &mut Memory, now: u64) {
        if std::mem::take(&mut self.start_tx) {
            let (ptr, len) = (self.r.get(0x544), self.r.get(0x548) as usize);
            let data = mem.ram(ptr, len).map(|m| m.to_vec()).unwrap_or_default();
            assert!(data.len() == len, "UARTE: transmit buffer is not in RAM");
            let baud = self.baud();
            self.board.borrow_mut().uart_out(pin(self.r.get(0x50c)), baud, &data, now);
            self.r.set(0x54c, len as u32);
            self.r.event(0x150);
            self.tx_done = now + len as u64 * 10_000_000_000 / baud.max(1) as u64;
        }
        while let (Some((ptr, n)), false) = (self.rx, self.fifo.is_empty()) {
            let b = self.fifo.remove(0);
            mem.ram(ptr + n, 1).expect("UARTE: receive buffer is not in RAM")[0] = b;
            self.r.event(0x108);
            self.rx = Some((ptr, n + 1));
            if n + 1 >= self.r.get(0x538) {
                self.r.set(0x53c, n + 1);
                self.r.event(0x110);
                self.rx = None;
                if self.r.get(0x200) & 1 << 5 != 0 {
                    self.start_rx();
                }
            }
        }
    }
    fn next_event_ns(&self) -> u64 {
        let rx = if self.enabled() {
            self.board.borrow_mut().uart_in(pin(self.r.get(0x514)), self.baud(), false, 0).map_or(NEVER, |(at, _)| at)
        } else {
            NEVER
        };
        rx.min(self.tx_done)
    }
    fn irq(&self) -> bool { self.r.irq() }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

// ---- SPIM and TWIM (the same place, chosen by ENABLE) ----

struct Serial {
    r: Regs,
    board: Board,
    go: u32,
    done: Vec<(u64, u32)>,
}

impl Serial {
    fn new(board: Board) -> Serial { Serial { r: Regs::new(), board, go: 0, done: Vec::new() } }
    fn spi(&mut self, mem: &mut Memory, now: u64) {
        let (txp, txn, rxp, rxn) = (self.r.get(0x544), self.r.get(0x548) as usize, self.r.get(0x534), self.r.get(0x538) as usize);
        let n = txn.max(rxn);
        let mut tx = if txn > 0 { mem.ram(txp, txn).expect("SPIM: transmit buffer is not in RAM").to_vec() } else { Vec::new() };
        tx.resize(n, self.r.get(0x5c0) as u8);
        let pins = [pin(self.r.get(0x508)), pin(self.r.get(0x50c)), pin(self.r.get(0x510))];
        let rx = self.board.borrow_mut().spi(pins, &tx, now);
        if rxn > 0 {
            mem.ram(rxp, rxn).expect("SPIM: receive buffer is not in RAM").copy_from_slice(&rx[..rxn]);
        }
        self.r.set(0x53c, rxn as u32);
        self.r.set(0x54c, txn as u32);
        let hz = match self.r.get(0x524) {
            0x0200_0000 => 125_000,
            0x0400_0000 => 250_000,
            0x0800_0000 => 500_000,
            0x1000_0000 => 1_000_000,
            0x2000_0000 => 2_000_000,
            0x4000_0000 => 4_000_000,
            0x8000_0000 => 8_000_000,
            0x0a00_0000 => 16_000_000,
            0x1400_0000 => 32_000_000,
            f => panic!("SPIM: unknown frequency {f:#x}"),
        };
        let end = now + n as u64 * 8_000_000_000 / hz;
        self.r.event(0x14c);
        self.done = vec![(end, 0x110), (end, 0x118), (end, 0x120)];
    }
    fn twi(&mut self, mem: &mut Memory, start_rx: bool, now: u64) {
        let shorts = self.r.get(0x200);
        let (txp, txn, rxp, rxn) = (self.r.get(0x544), self.r.get(0x548) as usize, self.r.get(0x534), self.r.get(0x538) as usize);
        let tx = if start_rx { Vec::new() } else { mem.ram(txp, txn).expect("TWIM: transmit buffer is not in RAM").to_vec() };
        let read = start_rx || shorts & 1 << 7 != 0;
        let n = if read { rxn } else { 0 };
        let pins = [pin(self.r.get(0x508)), pin(self.r.get(0x50c))];
        let bits = (tx.len() + n + 2) as u64 * 9;
        let end = now + bits * 1_000_000_000 / if self.r.get(0x524) == 0x0640_0000 { 400_000 } else { 100_000 };
        match self.board.borrow_mut().i2c(pins, self.r.get(0x588) as u8, &tx, n, now) {
            Some(rx) => {
                if n > 0 {
                    mem.ram(rxp, n).expect("TWIM: receive buffer is not in RAM").copy_from_slice(&rx);
                }
                self.r.set(0x53c, n as u32);
                self.r.set(0x54c, tx.len() as u32);
                self.done = vec![(end, if read { 0x15c } else { 0x160 })];
                if shorts & if read { 1 << 12 } else { 1 << 9 } != 0 {
                    self.done.push((end, 0x104));
                }
            }
            None => {
                self.r.set(0x4c4, 2); // address not acknowledged
                self.done = vec![(now + 100_000, 0x124)];
            }
        }
    }
}

impl Device for Serial {
    fn read(&mut self, off: u32, _size: u32, _now: u64) -> u32 { self.r.read(off) }
    fn write(&mut self, off: u32, _size: u32, v: u32, now: u64) {
        if off < 0x100 && v == 1 && self.r.get(0x500) != 0 {
            if off == 0x14 {
                self.done = vec![(now + 10_000, 0x104)];
            } else {
                self.go = off + 1;
            }
        }
        if off == 0x4c4 {
            self.r.set(off, self.r.get(off) & !v);
            return;
        }
        self.r.write(off, v);
    }
    fn master(&mut self, mem: &mut Memory, now: u64) {
        let go = std::mem::take(&mut self.go);
        match (go, self.r.get(0x500)) {
            (0, _) => {}
            (0x11, 7) => self.spi(mem, now),
            (0x01, 6) => self.twi(mem, true, now),
            (0x09, 6) => self.twi(mem, false, now),
            (t, e) => eprintln!("nrf52840: serial task {:#x} with ENABLE {e}", t - 1),
        }
    }
    fn update(&mut self, now: u64) {
        let r = &mut self.r;
        self.done.retain(|&(at, e)| {
            if at <= now {
                r.event(e);
            }
            at > now
        });
    }
    fn next_event_ns(&self) -> u64 { self.done.iter().map(|d| d.0).min().unwrap_or(NEVER) }
    fn irq(&self) -> bool { self.r.irq() }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

// ---- SAADC (one shot at a time) ----

struct Saadc {
    r: Regs,
    board: Board,
    sample: bool,
}

const AIN: [usize; 8] = [2, 3, 4, 5, 28, 29, 30, 31];

impl Device for Saadc {
    fn read(&mut self, off: u32, _size: u32, _now: u64) -> u32 { self.r.read(off) }
    fn write(&mut self, off: u32, _size: u32, v: u32, _now: u64) {
        if v == 1 {
            match off {
                0x000 => self.r.event(0x100),
                0x004 => self.sample = true,
                0x008 => self.r.event(0x114),
                0x00c => self.r.event(0x110),
                _ => {}
            }
        }
        self.r.write(off, v);
    }
    fn master(&mut self, mem: &mut Memory, _now: u64) {
        if !std::mem::take(&mut self.sample) || self.r.get(0x500) == 0 {
            return;
        }
        let mut ptr = self.r.get(0x62c);
        let (mut n, bits) = (0, 8 + 2 * (self.r.get(0x5f0) & 3));
        for ch in 0..8 {
            let p = self.r.get(0x510 + ch * 16);
            if !(1..=8).contains(&p) {
                continue;
            }
            let cfg = self.r.get(0x518 + ch * 16);
            let gain = [1.0 / 6.0, 0.2, 0.25, 1.0 / 3.0, 0.5, 1.0, 2.0, 4.0][(cfg >> 8 & 7) as usize];
            let reference = if cfg >> 12 & 1 == 0 { 600.0 } else { 825.0 };
            let mv = self.board.borrow_mut().analogue(AIN[p as usize - 1]).min(3300) as f64;
            let full = (1u32 << bits) as f64;
            let v = (mv * gain / reference * full).round().min(full - 1.0) as i16;
            mem.ram(ptr, 2).expect("SAADC: result buffer is not in RAM").copy_from_slice(&v.to_le_bytes());
            ptr += 2;
            n += 1;
        }
        self.r.set(0x634, n);
        self.r.event(0x108);
        self.r.event(0x10c);
        if n >= self.r.get(0x630) {
            self.r.event(0x104);
        }
    }
    fn irq(&self) -> bool { self.r.irq() }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

// ---- RTC ----

pub(crate) struct Rtc {
    r: Regs,
    /// How fast its crystal runs, parts per million
    ppm: i64,
    running: bool,
    /// Ticks (of 32768 Hz) at which COUNTER was 0
    zero: u64,
    stopped_at: u32,
    seen: u64,
}

impl Rtc {
    pub fn new(ppm: i64) -> Rtc { Rtc { r: Regs::new(), ppm, running: false, zero: 0, stopped_at: 0, seen: 0 } }
    fn rate(&self) -> u128 { 32768 * (1_000_000 + self.ppm) as u128 }
    fn tick(&self, now: u64) -> u64 { (now as u128 * self.rate() / 1_000_000_000_000_000) as u64 }
    fn ns(&self, tick: u64) -> u64 { (tick as u128 * 1_000_000_000_000_000).div_ceil(self.rate()) as u64 }
    fn period(&self) -> u64 { (self.r.get(0x508) & 0xfff) as u64 + 1 }
    fn count(&self, now: u64) -> u64 { if self.running { (self.tick(now) - self.zero) / self.period() } else { self.stopped_at as u64 } }
    fn on(&self, event: u32) -> bool { (self.r.get(0x300) | self.r.get(0x340)) >> event & 1 != 0 }
    /// The next count after `seen` at which something happens
    fn next(&self) -> u64 {
        if self.on(0) {
            return self.seen + 1;
        }
        let after = |target: u64| self.seen + 1 + (target.wrapping_sub(self.seen + 1) & 0xff_ffff);
        (0..4).map(|i| after(self.r.get(0x540 + i * 4) as u64)).fold(after(0), u64::min)
    }
    /// What happens up to `now`: the COMPARE events that EVTEN passes on
    pub fn step(&mut self, now: u64) -> u32 {
        let mut passed = 0;
        while self.running {
            let n = self.next();
            if n > self.count(now) {
                break;
            }
            self.seen = n;
            if self.on(0) {
                self.r.event(0x100);
            }
            if n & 0xff_ffff == 0 {
                self.r.event(0x104);
            }
            for i in 0..4 {
                if self.r.get(0x540 + i * 4) as u64 == n & 0xff_ffff {
                    self.r.event(0x140 + i * 4);
                    passed |= self.r.get(0x340) >> (16 + i) & 1 << i;
                }
            }
        }
        passed
    }
}

impl Device for Rtc {
    fn read(&mut self, off: u32, _size: u32, now: u64) -> u32 {
        match off {
            0x344 | 0x348 => self.r.get(0x340),
            0x504 => self.count(now) as u32 & 0xff_ffff,
            _ => self.r.read(off),
        }
    }
    fn write(&mut self, off: u32, _size: u32, v: u32, now: u64) {
        match off {
            0x000 if v == 1 && !self.running => {
                self.zero = self.tick(now) - self.stopped_at as u64 * self.period();
                self.seen = self.stopped_at as u64;
                self.running = true;
            }
            0x004 if v == 1 => {
                self.stopped_at = self.count(now) as u32 & 0xff_ffff;
                self.running = false;
            }
            0x008 if v == 1 => {
                self.zero = self.tick(now);
                (self.stopped_at, self.seen) = (0, 0);
            }
            0x304 | 0x344 => {
                if v & 1 != 0 && !self.on(0) {
                    self.seen = self.count(now);
                }
                self.r.set(off - 4, self.r.get(off - 4) | v);
            }
            0x348 => self.r.set(0x340, self.r.get(0x340) & !v),
            0x540..=0x54c => {
                self.r.set(off, v & 0xff_ffff);
                self.seen = self.count(now);
            }
            _ => self.r.write(off, v),
        }
    }
    fn update(&mut self, now: u64) { self.step(now); }
    fn next_event_ns(&self) -> u64 { if self.running { self.ns(self.zero + self.next() * self.period()) } else { NEVER } }
    fn irq(&self) -> bool { self.r.irq() }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

// ---- NVMC, FICR and UICR ----

struct Nvmc {
    config: u32,
    enable: Rc<Cell<bool>>,
    erase: Option<u32>,
    /// A page being erased in slices, and the ms it has had
    partial: Option<(u32, u32)>,
    slice: u32,
    sliced: bool,
    uicr: Rc<RefCell<Vec<u32>>>,
}

impl Device for Nvmc {
    fn read(&mut self, off: u32, _size: u32, _now: u64) -> u32 {
        match off {
            0x400 | 0x408 => 1,
            0x504 => self.config,
            _ => 0,
        }
    }
    fn write(&mut self, off: u32, _size: u32, v: u32, _now: u64) {
        match off {
            0x504 => {
                self.config = v & 3;
                self.enable.set(self.config == 1);
            }
            0x508 if self.config == 2 => self.erase = Some(v),
            0x518 if self.config == 2 => {
                let had = self.partial.filter(|p| p.0 == v).map_or(0, |p| p.1);
                self.partial = Some((v, had + self.slice));
                self.sliced = true;
            }
            0x51c => self.slice = v & 0x7f,
            0x514 if self.config == 2 => self.uicr.borrow_mut().fill(!0),
            _ => {}
        }
    }
    fn master(&mut self, mem: &mut Memory, _now: u64) {
        if let Some((a, had)) = self.partial.filter(|_| std::mem::take(&mut self.sliced)) {
            mem.stall += self.slice as u64 * 1_000_000;
            if had >= 85 {
                self.partial = None;
                if let Some(page) = mem.flash.get_mut((a.wrapping_sub(mem.flash_base) & !0xfff) as usize..) {
                    page[..0x1000].fill(0xff);
                }
            } else if let Some(page) = mem.flash.get_mut((a.wrapping_sub(mem.flash_base) & !0xfff) as usize..) {
                // Neither the old data nor blank
                page[..0x1000].iter_mut().enumerate().for_each(|(i, b)| *b |= (i as u8).wrapping_mul(had as u8 | 1));
            }
        }
        if let Some(a) = self.erase.take() {
            let at = (a.wrapping_sub(mem.flash_base) & !0xfff) as usize;
            if let Some(page) = mem.flash.get_mut(at..at + 0x1000) {
                page.fill(0xff);
                mem.stall += 85_000_000;
            }
        }
    }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

struct Ficr {
    who: usize,
}
impl Device for Ficr {
    fn read(&mut self, off: u32, _size: u32, _now: u64) -> u32 {
        match off {
            0x10 => 0x1000,
            0x14 => 256,
            0x60 => 0x5a5a_0114,
            0x64 => 0x1234_5678,
            0xa0 => !0, // the device address is a random one
            0xa4 => [0x3344_5566, 0xc0de_f00d][self.who],
            0xa8 => [0x1122, 0xbeef][self.who],
            0x100 => 0x52840,
            0x130 => 8, // the chip's revision, for its errata
            0x134 => 3,
            _ => !0,
        }
    }
    fn write(&mut self, _off: u32, _size: u32, _v: u32, _now: u64) {}
    fn as_any(&mut self) -> &mut dyn Any { self }
}

struct Uicr {
    r: Rc<RefCell<Vec<u32>>>,
    enable: Rc<Cell<bool>>,
}
impl Device for Uicr {
    fn read(&mut self, off: u32, _size: u32, _now: u64) -> u32 { self.r.borrow()[off as usize / 4] }
    fn write(&mut self, off: u32, _size: u32, v: u32, _now: u64) {
        if self.enable.get() {
            self.r.borrow_mut()[off as usize / 4] &= v;
        }
    }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

// ---- WDT, RNG, TEMP ----

struct Wdt {
    r: Regs,
    board_reset: Rc<RefCell<ChipState>>,
    running: bool,
    due: u64,
    paused: Option<u64>,
}
impl Wdt {
    fn period(&self) -> u64 { (self.r.get(0x504) as u64 + 1) * 1_000_000_000 / 32768 }
}
impl Device for Wdt {
    fn read(&mut self, off: u32, _size: u32, _now: u64) -> u32 { if off == 0x400 { self.running as u32 } else { self.r.read(off) } }
    fn write(&mut self, off: u32, _size: u32, v: u32, now: u64) {
        match off {
            0x000 if v == 1 && !self.running => {
                self.running = true;
                self.due = now + self.period();
            }
            0x600..=0x61c if v == 0x6e52_4635 => self.due = now + self.period(),
            0x504..=0x50c if self.running => {} // locked once started
            _ => self.r.write(off, v),
        }
    }
    fn update(&mut self, now: u64) {
        if self.running && self.paused.is_none() && now >= self.due {
            self.due = NEVER;
            let mut c = self.board_reset.borrow_mut();
            c.watchdog_reset = true;
            c.reset_reason |= 2;
        }
    }
    fn next_event_ns(&self) -> u64 { if self.running && self.paused.is_none() { self.due } else { NEVER } }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

struct Rng {
    r: Regs,
    x: u32,
    running: bool,
}
impl Device for Rng {
    fn read(&mut self, off: u32, _size: u32, _now: u64) -> u32 {
        if off == 0x508 {
            self.x ^= self.x << 13;
            self.x ^= self.x >> 17;
            self.x ^= self.x << 5;
            return self.x & 0xff;
        }
        self.r.read(off)
    }
    fn write(&mut self, off: u32, _size: u32, v: u32, _now: u64) {
        self.r.write(off, v);
        match off {
            0x000 => self.running = true,
            0x004 => self.running = false,
            0x100 => {}
            _ => return,
        }
        if self.running {
            self.r.event(0x100); // the next value is always ready
            self.running = self.r.get(0x200) & 1 == 0;
        }
    }
    fn irq(&self) -> bool { self.r.irq() }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

struct Temp {
    r: Regs,
    board: Board,
}
impl Device for Temp {
    fn read(&mut self, off: u32, _size: u32, _now: u64) -> u32 { self.r.read(off) }
    fn write(&mut self, off: u32, _size: u32, v: u32, _now: u64) {
        self.r.write(off, v);
        if off == 0 && v == 1 {
            let c = (self.board.borrow().celsius() * 4.0).round() as i32;
            self.r.set(0x508, c as u32);
            self.r.event(0x100);
        }
    }
    fn irq(&self) -> bool { self.r.irq() }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

/// UICR, which outlives resets like the flash.
pub type Uicrs = Rc<RefCell<Vec<u32>>>;
pub fn blank_uicr() -> Uicrs { Rc::new(RefCell::new(vec![!0; 0x400])) }

/// The chip with nothing in its flash, wired to `board`. `who`: 0 or 1, its
/// place on the air. The second's clock crystals are a little faster.
pub fn chip(board: Board, uicr: Uicrs, air: Aether, who: usize, reset_reason: u32, seed: u32) -> (Bus, Rc<RefCell<ChipState>>) {
    let mut bus = Bus::new(FLASH_SIZE, RAM_SIZE, CPU_HZ, CPU_HZ, false);
    let state = Rc::new(RefCell::new(ChipState { watchdog_reset: false, reset_reason }));
    let pins = Rc::new(RefCell::new(PinState { cnf: vec![2; 48], levels: vec![false; 48], ..Default::default() }));
    let enable = Rc::new(Cell::new(false));
    let crystal = Rc::new(Cell::new(NEVER));
    bus.masters = true;
    bus.flash_program = Some(enable.clone());
    let k = 0x1000;
    bus.map(0x5000_0000, k, None, Box::new(Gpio { pins: pins.clone(), board: board.clone() }));
    bus.map(0x4000_0000, k, Some(0), Box::new(ClockPower { r: Regs::new(), board: board.clone(), chip: state.clone(), usb: false, crystal: crystal.clone(), air: air.clone(), who }));
    let ppm = [0, 35][who];
    nrf_radio::map(&mut bus, air, who, crystal, Rtc::new(ppm));
    bus.map(0x4000_2000, k, Some(2), Box::new(Uarte::new(board.clone())));
    for (base, irq) in [(0x4000_3000, 3), (0x4000_4000, 4), (0x4002_3000, 35), (0x4002_f000, 47)] {
        bus.map(base, k, Some(irq), Box::new(Serial::new(board.clone())));
    }
    bus.map(0x4000_6000, k, Some(6), Box::new(Gpiote { r: Regs::new(), pins, board: board.clone(), detect: false }));
    bus.map(0x4000_7000, k, Some(7), Box::new(Saadc { r: Regs::new(), board: board.clone(), sample: false }));
    for (base, irq) in [(0x4001_1000, 17), (0x4002_4000, 36)] {
        bus.map(base, k, Some(irq), Box::new(Rtc::new(ppm)));
    }
    bus.map(0x4000_c000, k, Some(12), Box::new(Temp { r: Regs::new(), board: board.clone() }));
    bus.map(0x4000_d000, k, Some(13), Box::new(Rng { r: Regs::new(), x: seed | 1, running: false }));
    bus.map(0x4001_0000, k, Some(16), Box::new(Wdt { r: Regs::new(), board_reset: state.clone(), running: false, due: NEVER, paused: None }));
    bus.map(0x4001_e000, k, None, Box::new(Nvmc { config: 0, enable: enable.clone(), erase: None, partial: None, sliced: false, slice: 10, uicr: uicr.clone() }));
    bus.map(0x4002_8000, k, Some(40), Box::new(Uarte::new(board)));
    bus.map(0x1000_0000, k, None, Box::new(Ficr { who }));
    bus.map(0x1000_1000, k, None, Box::new(Uicr { r: uicr, enable }));
    (bus, state)
}

/// The chip goes to sleep or wakes: the watchdog can be set to wait meanwhile.
pub fn sleep(bus: &mut Bus, asleep: bool, now: u64) {
    if let Some(w) = bus.device::<Wdt>(0x4001_0000) {
        if asleep && w.r.get(0x50c) & 1 == 0 {
            w.paused = Some(now);
        } else if let Some(since) = w.paused.take() {
            w.due = w.due.saturating_add(now - since);
        }
    }
}

/// Bytes the serial ports lost because the firmware was not receiving.
pub fn serial_lost(bus: &mut Bus) -> [u64; 2] {
    [0x4000_2000, 0x4002_8000].map(|b| bus.device::<Uarte>(b).map_or(0, |u| u.lost))
}
