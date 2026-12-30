//! The vehicle tracker's board (dev/t114.rs) driven by lines of text, by
//! whatever plays the car, the radio network and the phone. Used by the
//! native runner (bin/t114run.rs) and the browser build (wasm.rs).
//!
//!   env NAME VALUE ...   set the surroundings (dev/t114.rs, Env)
//!   run MS               let time pass, then "ok ..." with the statistics
//!   serial HEX           send to the sync port
//!   cut                  power off and on again
//!
//! `line` takes a line; `next` then gives the lines in answer, until there
//! are none. While running these are "serial HEX" for what the sync port
//! says, "reset CAUSE", and "tx MS HZ SF KHZ HEX" for each frame sent (MS:
//! when it ends). After "tx" it waits for a line per answer, "rx DELAY_MS HZ
//! SF KHZ HEX" from the frame's end, and "none" after the last. "stopped WHY"
//! is the end of the firmware.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use crate::bus::Bus;
use crate::cpu::{Cpu, Stop};
use crate::dev::nrf52840::{self, ChipState, Uicrs};
use crate::dev::t114::{Env, Frame, T114};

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
}

fn build(board: &Rc<RefCell<T114>>, uicr: &Uicrs, flash: Vec<u8>, reason: u32, vectors: u32, now: u64) -> (Cpu, Rc<RefCell<ChipState>>) {
    let (mut bus, chip): (Bus, _) = nrf52840::chip(board.clone(), uicr.clone(), reason, now as u32 ^ 0x9e37_79b9);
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
        let (cpu, chip) = build(&board, &uicr, flash, 0, vectors, 0);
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
        }
    }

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
                    set(&mut b.env, name, number(value)?)?;
                }
                b.changed = true;
            }
            "serial" => self.board.borrow_mut().say(&unhex(w.get(1).unwrap_or(&""))?, now),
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
        (self.cpu, self.chip) = build(&self.board, &self.uicr, flash, reason, self.vectors, now);
    }

    fn cut(&mut self) {
        let now = self.cpu.now_ns();
        let (data, env, used) = {
            let mut b = self.board.borrow_mut();
            (b.cut(now), b.env.clone(), b.usage(now))
        };
        let mut b = T114::new(data, env);
        b.used = used;
        self.board = Rc::new(RefCell::new(b));
        self.restart(0);
    }

    /// Runs until there is something to tell, or `end`.
    fn run(&mut self, end: u64) {
        self.board.borrow_mut().stop_at = end;
        while self.out.is_empty() && self.cpu.now_ns() < end {
            let stop = self.cpu.run(20_000);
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
                // (What it has just said or sent is told before it sleeps on)
                Stop::Idle if !self.out.is_empty() => {}
                Stop::Idle => {
                    let before = self.cpu.now_ns();
                    nrf52840::sleep(&mut self.cpu.bus, true, before);
                    self.cpu.skip_idle();
                    let now = self.cpu.now_ns();
                    nrf52840::sleep(&mut self.cpu.bus, false, now);
                    self.slept += now - before;
                }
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
        let lost = nrf52840::serial_lost(&mut self.cpu.bus);
        self.out.push_back(format!(
            "ok ms={} awake={} gnss={} receive={} transmit={} lost={},{}",
            now / 1_000_000,
            (now - self.slept) / 1_000_000,
            u.gnss / 1_000_000,
            u.receive / 1_000_000,
            u.transmit / 1_000_000,
            lost[0],
            lost[1]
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
        _ => return Err(format!("env: no {name}")),
    }
    Ok(())
}
