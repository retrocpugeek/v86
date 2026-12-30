//! The vehicle tracker's board (dev/t114.rs) driven by lines of text, by
//! whatever plays the car, the radio network and the phone. Used by the
//! native runner (bin/t114run.rs) and the browser build (wasm.rs).
//!
//!   env NAME VALUE ...   set the surroundings (dev/t114.rs, Env)
//!   run MS               let time pass, then "ok ..." with the statistics
//!   serial HEX           send to the sync port
//!   cut                  power off and on again
//!   hci HEX              send to the phone's Bluetooth controller (UART, H4)
//!
//! `line` takes a line; `next` then gives the lines in answer, until there
//! are none. While running these are "serial HEX" for what the sync port
//! says, "hci HEX" for what the phone's controller says, "air ..." for each
//! Bluetooth packet if `env air_log 1` (dev/nrf_radio.rs, Air), "light MS R G
//! B" for each change of the status light if `env light_log 1`, "reset
//! CAUSE", and "tx MS HZ SF KHZ HEX" for each frame sent (MS:
//! when it ends). After "tx" it waits for a line per answer, "rx DELAY_MS HZ
//! SF KHZ HEX" from the frame's end, and "none" after the last. "stopped WHY"
//! is the end of the firmware.
//!
//! The phone is a second chip near the board, if there is firmware for one: a
//! Bluetooth controller on a serial port. The two take turns, each kept
//! within what the other can't yet have heard of.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use crate::bus::Bus;
use crate::cpu::{Cpu, Stop};
use crate::dev::nrf52840::{self, ChipState, Pins, Uicrs};
use crate::dev::nrf_radio::{Aether, Air, NOTICE};
use crate::dev::t114::{Env, Frame, T114};

const NEVER: u64 = u64::MAX;

/// The phone's side: a chip with nothing but a serial port.
struct Desk {
    input: VecDeque<(u64, u8)>,
    said: Vec<u8>,
}

const PHONE_BAUD: u32 = 250_000;

impl Pins for Desk {
    fn input(&mut self, _pin: usize, _now: u64) -> bool { false }
    fn outputs(&mut self, _levels: &[Option<bool>; 48], _now: u64) {}
    fn spi(&mut self, _pins: [usize; 3], tx: &[u8], _now: u64) -> Vec<u8> { vec![0xff; tx.len()] }
    fn i2c(&mut self, _pins: [usize; 2], _addr: u8, _tx: &[u8], _rx: usize, _now: u64) -> Option<Vec<u8>> { None }
    fn uart_out(&mut self, _pin: usize, baud: u32, data: &[u8], _now: u64) {
        assert!(baud.abs_diff(PHONE_BAUD) < 10_000, "the phone's serial speed is {baud}");
        self.said.extend(data);
    }
    fn uart_in(&mut self, _pin: usize, _baud: u32, take: bool, _now: u64) -> Option<(u64, u8)> {
        if take { self.input.pop_front() } else { self.input.front().copied() }
    }
    fn analogue(&mut self, _pin: usize) -> u32 { 0 }
    fn usb_power(&self) -> bool { true }
    fn celsius(&self) -> f32 { 25.0 }
    fn update(&mut self, _now: u64) {}
    fn next_event_ns(&self) -> u64 { NEVER }
}

struct Phone {
    cpu: Cpu,
    desk: Rc<RefCell<Desk>>,
    asleep: bool,
    // (its own resets are its end)
    _chip: Rc<RefCell<ChipState>>,
}

impl Phone {
    fn new(flash: Vec<u8>, air: Aether) -> Phone {
        let desk = Rc::new(RefCell::new(Desk { input: VecDeque::new(), said: Vec::new() }));
        let (mut bus, chip) = nrf52840::chip(desk.clone(), nrf52840::blank_uicr(), air, 1, 0, 0x1234_5679);
        bus.flash = flash;
        bus.log_unmapped = std::env::var_os("T114_UNMAPPED").is_some();
        let mut cpu = Cpu::new(bus);
        cpu.fpu = true;
        cpu.reset_at(0x26000);
        Phone { cpu, desk, asleep: false, _chip: chip }
    }

    /// When it next does something
    fn next(&self) -> u64 {
        let now = self.cpu.now_ns();
        if self.asleep { self.cpu.bus.next_event_ns().max(now) } else { now }
    }

    /// Runs once, no further than `until`. Returns why it can't go on.
    fn run(&mut self, until: u64) -> Option<Stop> {
        if std::mem::take(&mut self.asleep) {
            self.cpu.skip_idle();
        }
        match self.cpu.run(turn(self.cpu.now_ns(), until)) {
            Stop::Budget => {}
            Stop::Idle => self.asleep = true,
            s => return Some(s),
        }
        None
    }

    fn say(&mut self, data: &[u8], now: u64) {
        let mut d = self.desk.borrow_mut();
        let mut at = d.input.back().map_or(now, |b| b.0.max(now));
        for b in data {
            at += 10_000_000_000 / PHONE_BAUD as u64;
            d.input.push_back((at, *b));
        }
    }
}

/// Instructions that take from `now` to `until`
fn turn(now: u64, until: u64) -> u64 { (until.saturating_sub(now) * 1000 / (1_000_000_000_000 / nrf52840::CPU_HZ) + 1).min(20_000) }

pub struct Tracker {
    pub cpu: Cpu,
    pub board: Rc<RefCell<T114>>,
    /// How often each place was seen, every 20,000 instructions or sleep, if wanted
    pub profile: Option<HashMap<u32, u64>>,
    pub stopped: bool,
    chip: Rc<RefCell<ChipState>>,
    uicr: Uicrs,
    vectors: u32,
    slept: u64,
    resets: u32,
    out: VecDeque<String>,
    /// The frames whose answers are awaited; the first has been told
    sent: VecDeque<Frame>,
    /// Running until then
    end: Option<u64>,
    air: Aether,
    phone: Option<Phone>,
    /// The processor waits for its next event
    asleep: bool,
}

fn build(board: &Rc<RefCell<T114>>, uicr: &Uicrs, air: &Aether, flash: Vec<u8>, reason: u32, vectors: u32, now: u64) -> (Cpu, Rc<RefCell<ChipState>>) {
    let (mut bus, chip): (Bus, _) = nrf52840::chip(board.clone(), uicr.clone(), air.clone(), 0, reason, now as u32 ^ 0x9e37_79b9);
    bus.flash = flash;
    bus.log_unmapped = std::env::var_os("T114_UNMAPPED").is_some();
    let mut cpu = Cpu::new(bus);
    cpu.fpu = true;
    cpu.warp_ns = now;
    cpu.reset_at(vectors);
    (cpu, chip)
}

impl Tracker {
    /// `flash`: the processor's (1 MiB); `vectors`: where the firmware begins.
    pub fn new(flash: Vec<u8>, vectors: u32) -> Tracker {
        let board = Rc::new(RefCell::new(T114::new(vec![0xff; 16 << 20], Env::default())));
        let uicr = nrf52840::blank_uicr();
        let air = Air::new();
        let (cpu, chip) = build(&board, &uicr, &air, flash, 0, vectors, 0);
        Tracker {
            cpu,
            board,
            profile: None,
            stopped: false,
            chip,
            uicr,
            vectors,
            slept: 0,
            resets: 0,
            out: VecDeque::new(),
            sent: VecDeque::new(),
            end: None,
            air,
            phone: None,
            asleep: false,
        }
    }

    /// Bring a phone near: the firmware of its Bluetooth controller.
    pub fn add_phone(&mut self, flash: Vec<u8>) { self.phone = Some(Phone::new(flash, self.air.clone())); }

    pub fn line(&mut self, l: &str) -> Result<(), String> {
        let w: Vec<&str> = l.split_whitespace().collect();
        let Some(&command) = w.first() else { return Ok(()) };
        if let Some(f) = self.sent.front() {
            match (command, w.len()) {
                ("none", 1) => {
                    self.sent.pop_front();
                    self.tell();
                }
                ("rx", 6) => {
                    let start = f.end + (number::<f64>(w[1])? * 1e6) as u64;
                    let f = Frame { start, end: start, hz: number(w[2])?, sf: number(w[3])?, khz: number(w[4])?, inverted: true, data: unhex(w[5])? };
                    self.board.borrow_mut().transmit(f);
                }
                _ => return Err(format!("unexpected answer: {l}")),
            }
            return Ok(());
        }
        if self.stopped || self.end.is_some() {
            return Err(format!("not now: {l}"));
        }
        let now = self.cpu.now_ns();
        match command {
            "env" => {
                let mut b = self.board.borrow_mut();
                for p in w[1..].chunks(2) {
                    let [name, value] = p else { return Err(format!("env: no value for {}", p[0])) };
                    let v = number(value)?;
                    let mut air = self.air.borrow_mut();
                    match *name {
                        "phone_rssi" => air.rssi = v,
                        "air_loss" => air.loss = v,
                        "light_log" => b.light_log = (v != 0.0).then(Vec::new),
                        "air_log" => air.log = (v != 0.0).then(Vec::new),
                        _ => set(&mut b.env, name, v)?,
                    }
                }
                b.changed = true;
            }
            "serial" => self.board.borrow_mut().say(&unhex(w.get(1).unwrap_or(&""))?, now),
            "hci" => self.phone.as_mut().ok_or("there is no phone")?.say(&unhex(w.get(1).unwrap_or(&""))?, now),
            "cut" => self.cut(),
            "run" => {
                let ms: f64 = number(w.get(1).unwrap_or(&""))?;
                self.end = Some(now + (ms * 1e6) as u64);
                return Ok(());
            }
            _ => return Err(format!("unknown command {command}")),
        }
        self.done();
        Ok(())
    }

    /// The next line in answer, running as far as it takes. None: it's the host's turn.
    pub fn next(&mut self) -> Option<String> {
        loop {
            if let Some(l) = self.out.pop_front() {
                return Some(l);
            }
            if !self.sent.is_empty() || self.stopped {
                return None;
            }
            let end = self.end?;
            self.run(end);
        }
    }

    fn restart(&mut self, reason: u32) {
        let now = self.cpu.now_ns();
        let flash = std::mem::take(&mut self.cpu.bus.flash);
        (self.cpu, self.chip) = build(&self.board, &self.uicr, &self.air, flash, reason, self.vectors, now);
        self.asleep = false;
    }

    fn cut(&mut self) {
        let now = self.cpu.now_ns();
        let (data, env, used) = {
            let mut b = self.board.borrow_mut();
            (b.cut(now), b.env.clone(), b.usage(now))
        };
        let mut b = T114::new(data, env);
        b.used = used;
        b.light_log = self.board.borrow().light_log.is_some().then(Vec::new);
        self.board = Rc::new(RefCell::new(b));
        self.restart(0);
    }

    /// Runs until there is something to tell, or `end`.
    fn run(&mut self, end: u64) {
        self.board.borrow_mut().stop_at = end;
        while self.out.is_empty() && self.cpu.now_ns() < end {
            let mut budget = 20_000;
            if let Some(p) = &mut self.phone {
                // Whichever is behind goes on, no further than is safe (and it
                // stops when it sends a packet)
                let now = self.cpu.now_ns();
                let next = if self.asleep { self.cpu.bus.next_event_ns().max(now) } else { now };
                if p.next() < next {
                    if let Some(s) = p.run(next.saturating_add(NOTICE)) {
                        self.out.push_back(format!("stopped the phone: {s:?} pc={:#x} lr={:#x}", p.cpu.pc, p.cpu.reg(14)));
                        self.stopped = true;
                    }
                    self.take();
                    continue;
                }
                budget = turn(now, p.next().saturating_add(NOTICE));
            }
            if std::mem::take(&mut self.asleep) {
                let before = self.cpu.now_ns();
                nrf52840::sleep(&mut self.cpu.bus, true, before);
                self.cpu.skip_idle();
                let now = self.cpu.now_ns();
                nrf52840::sleep(&mut self.cpu.bus, false, now);
                self.slept += now - before;
            }
            let stop = self.cpu.run(budget);
            if let Some(h) = &mut self.profile {
                *h.entry(self.cpu.pc).or_default() += 1;
            }
            self.take();
            if std::mem::take(&mut self.chip.borrow_mut().watchdog_reset) {
                self.out.push_back(format!("reset watchdog pc={:#x} lr={:#x}", self.cpu.pc, self.cpu.reg(14)));
                self.restart(2);
                continue;
            }
            match stop {
                Stop::Budget => {}
                Stop::Idle => self.asleep = true,
                Stop::Reset => {
                    self.out.push_back(format!("reset software lr={:#x} pc={:#x}", self.cpu.reg(14), self.cpu.pc));
                    self.resets += 1;
                    if self.resets > 20 {
                        self.out.push_back("stopped it only restarts".into());
                        self.stopped = true;
                    }
                    self.restart(4);
                }
                s => {
                    self.out.push_back(format!("stopped {s:?} pc={:#x} lr={:#x}", self.cpu.pc, self.cpu.reg(14)));
                    self.stopped = true;
                }
            }
        }
        if self.out.is_empty() {
            self.board.borrow_mut().stop_at = u64::MAX;
            self.end = None;
            self.done();
        }
    }
    fn take(&mut self) {
        let (said, sent) = {
            let mut b = self.board.borrow_mut();
            (std::mem::take(&mut b.said), std::mem::take(&mut b.sent))
        };
        if !said.is_empty() {
            self.out.push_back(format!("serial {}", hex(&said)));
        }
        if let Some(l) = &mut self.board.borrow_mut().light_log {
            self.out.extend(l.drain(..).map(|l| format!("light {l}")));
        }
        if let Some(p) = &mut self.phone {
            let said = std::mem::take(&mut p.desk.borrow_mut().said);
            if !said.is_empty() {
                self.out.push_back(format!("hci {}", hex(&said)));
            }
        }
        if let Some(l) = &mut self.air.borrow_mut().log {
            self.out.extend(l.drain(..).map(|l| format!("air {l}")));
        }
        if !sent.is_empty() {
            let waiting = !self.sent.is_empty();
            self.sent.extend(sent);
            if !waiting {
                self.tell();
            }
        }
    }

    fn tell(&mut self) {
        if let Some(f) = self.sent.front() {
            self.out.push_back(format!("tx {} {} {} {} {}", f.end / 1_000_000, f.hz, f.sf, f.khz, hex(&f.data)));
        }
    }

    fn done(&mut self) {
        let now = self.cpu.now_ns();
        let u = self.board.borrow().usage(now);
        let ble = self.air.borrow().used[0];
        let lost = nrf52840::serial_lost(&mut self.cpu.bus);
        self.out.push_back(format!(
            "ok ms={} awake={} gnss={} receive={} transmit={} lost={},{} ble={},{},{}",
            now / 1_000_000,
            (now - self.slept) / 1_000_000,
            u.gnss / 1_000_000,
            u.receive / 1_000_000,
            u.transmit / 1_000_000,
            lost[0],
            lost[1],
            ble.receive / 1000,
            ble.transmit / 1000,
            ble.crystal / 1000
        ));
    }
}

fn hex(b: &[u8]) -> String { b.iter().map(|b| format!("{b:02x}")).collect() }
fn unhex(s: &str) -> Result<Vec<u8>, String> {
    let digits: Option<Vec<u8>> = s.chars().map(|c| c.to_digit(16).map(|d| d as u8)).collect();
    match digits {
        Some(d) if d.len() % 2 == 0 => Ok(d.chunks(2).map(|p| p[0] << 4 | p[1]).collect()),
        _ => Err(format!("not hexadecimal: {s}")),
    }
}
fn number<T: std::str::FromStr>(s: &str) -> Result<T, String> { s.parse().map_err(|_| format!("not a number: {s}")) }

fn set(e: &mut Env, name: &str, v: f64) -> Result<(), String> {
    match name {
        "utc" => e.utc = v as u64,
        "lat" => e.lat = v,
        "lon" => e.lon = v,
        "altitude" => e.altitude = v,
        "kmh" => e.kmh = v,
        "heading" => e.heading = v,
        "fix_after" => e.fix_after = v,
        "hdop" => e.hdop = v,
        "shake" => e.shake = v,
        "gx" => e.gravity[0] = v,
        "gy" => e.gravity[1] = v,
        "gz" => e.gravity[2] = v,
        "vehicle_mv" => e.vehicle_mv = v,
        "ignition_mv" => e.ignition_mv = v,
        "cell_mv" => e.cell_mv = v,
        "usb" => e.usb = v != 0.0,
        "celsius" => e.celsius = v,
        "button" => e.button = v != 0.0,
        "button2" => e.button2 = v != 0.0,
        "cable" => e.cable = v != 0.0,
        _ => return Err(format!("env: no {name}")),
    }
    Ok(())
}
