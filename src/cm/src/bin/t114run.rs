//! The vehicle tracker's board (dev/t114.rs), driven line by line on standard
//! input by whatever plays the car, the radio network and the phone:
//!
//!   t114run firmware.elf [--config page.bin@ADDR] [--from ADDR]
//!
//!   env NAME VALUE ...   set the surroundings (dev/t114.rs, Env)
//!   run MS               let time pass, then "ok ..." with the statistics
//!   serial HEX           send to the sync port
//!   cut                  power off and on again
//!   save FILE            write the flash chip's contents
//!
//! While running it prints "serial HEX" for what the sync port says, "reset
//! CAUSE", and "tx MS HZ SF KHZ HEX" for each frame sent (MS: when it ends).
//! It then waits for a line per answer, "rx DELAY_MS HZ SF KHZ HEX" from the
//! frame's end, and "none" after the last.

use std::cell::RefCell;
use std::io::{BufRead, Write};
use std::rc::Rc;

use v86_cm::bus::Bus;
use v86_cm::cpu::{Cpu, Stop};
use v86_cm::dev::nrf52840::{self, ChipState, Uicrs};
use v86_cm::dev::t114::{Env, Frame, T114};

struct Machine {
    cpu: Cpu,
    board: Rc<RefCell<T114>>,
    chip: Rc<RefCell<ChipState>>,
    uicr: Uicrs,
    vectors: u32,
    slept: u64,
    resets: u32,
    /// T114_PROFILE=1: how often each place was seen, every 20,000 instructions or sleep
    profile: Option<std::collections::HashMap<u32, u64>>,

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

impl Machine {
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

    fn run(&mut self, end: u64, input: &mut dyn Iterator<Item = String>) {
        self.board.borrow_mut().stop_at = end;
        while self.cpu.now_ns() < end {
            let stop = self.cpu.run(20_000);
            if let Some(h) = &mut self.profile {
                *h.entry(self.cpu.pc).or_default() += 1;
            }
            self.deliver(input);
            if std::mem::take(&mut self.chip.borrow_mut().watchdog_reset) {
                println!("reset watchdog pc={:#x} lr={:#x}", self.cpu.pc, self.cpu.reg(14));
                self.restart(2);
                continue;
            }
            match stop {
                Stop::Budget => {}
                Stop::Idle => {
                    let before = self.cpu.now_ns();
                    nrf52840::sleep(&mut self.cpu.bus, true, before);
                    self.cpu.skip_idle();
                    let now = self.cpu.now_ns();
                    nrf52840::sleep(&mut self.cpu.bus, false, now);
                    self.slept += now - before;
                }
                Stop::Reset => {
                    println!("reset software lr={:#x} pc={:#x}", self.cpu.reg(14), self.cpu.pc);
                    self.resets += 1;
                    if self.resets > 20 {
                        println!("stopped: it only restarts");
                        std::process::exit(1);
                    }
                    self.restart(4);
                }
                s => {
                    println!("stopped {s:?} pc={:#x} lr={:#x}", self.cpu.pc, self.cpu.reg(14));
                    std::process::exit(1);
                }
            }
        }
        self.board.borrow_mut().stop_at = u64::MAX;
    }

    fn deliver(&mut self, input: &mut dyn Iterator<Item = String>) {
        let (said, sent) = {
            let mut b = self.board.borrow_mut();
            (std::mem::take(&mut b.said), std::mem::take(&mut b.sent))
        };
        if !said.is_empty() {
            println!("serial {}", hex(&said));
        }
        for f in sent {
            println!("tx {} {} {} {} {}", f.end / 1_000_000, f.hz, f.sf, f.khz, hex(&f.data));
            std::io::stdout().flush().unwrap();
            loop {
                let l = input.next().expect("an answer to tx");
                let w: Vec<&str> = l.split_whitespace().collect();
                if w[0] == "none" {
                    break;
                }
                assert!(w[0] == "rx" && w.len() == 6, "unexpected answer: {l}");
                let start = f.end + (w[1].parse::<f64>().unwrap() * 1e6) as u64;
                self.board.borrow_mut().transmit(Frame {
                    start,
                    end: start,
                    hz: w[2].parse().unwrap(),
                    sf: w[3].parse().unwrap(),
                    khz: w[4].parse().unwrap(),
                    inverted: true,
                    data: unhex(w[5]),
                });
            }
        }
    }
}

fn hex(b: &[u8]) -> String { b.iter().map(|b| format!("{b:02x}")).collect() }
fn unhex(s: &str) -> Vec<u8> { (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex")).collect() }
fn number(s: &str) -> u32 { s.strip_prefix("0x").map_or_else(|| s.parse(), |h| u32::from_str_radix(h, 16)).expect("a number") }

fn set(e: &mut Env, name: &str, v: f64) {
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
        _ => panic!("env: no {name}"),
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let elf = args.next().expect("usage: t114run firmware.elf [--config page.bin@ADDR] [--from ADDR]");
    let mut flash = Bus::new(nrf52840::FLASH_SIZE, 4, 1, 1, false);
    v86_cm::elf::load(&mut flash, &std::fs::read(elf).expect("the firmware")).expect("the firmware");
    let mut vectors = 0x26000;
    while let Some(a) = args.next() {
        let v = args.next().expect("a value");
        match a.as_str() {
            "--config" => {
                let (file, at) = v.rsplit_once('@').expect("page.bin@ADDR");
                flash.load(number(at), &std::fs::read(file).expect("the configuration")).unwrap();
            }
            "--from" => vectors = number(&v),
            _ => panic!("unknown option {a}"),
        }
    }
    let board = Rc::new(RefCell::new(T114::new(vec![0xff; 16 << 20], Env::default())));
    let uicr = nrf52840::blank_uicr();
    let (cpu, chip) = build(&board, &uicr, flash.flash, 0, vectors, 0);
    let mut m = Machine { cpu, board, chip, uicr, vectors, slept: 0, resets: 0, profile: std::env::var_os("T114_PROFILE").map(|_| Default::default()) };
    let stdin = std::io::stdin();
    let mut input = stdin.lock().lines().map(|l| l.expect("input"));
    while let Some(l) = input.next() {
        let w: Vec<&str> = l.split_whitespace().collect();
        match w.first().copied() {
            Some("env") => {
                let mut b = m.board.borrow_mut();
                for p in w[1..].chunks(2) {
                    set(&mut b.env, p[0], p[1].parse().expect("a number"));
                }
                b.changed = true;
            }
            Some("serial") => {
                let now = m.cpu.now_ns();
                m.board.borrow_mut().say(&unhex(w[1]), now);
            }
            Some("cut") => m.cut(),
            Some("save") => std::fs::write(w[1], &m.board.borrow().flash.data).expect("saving"),
            Some("run") => {
                let end = m.cpu.now_ns() + (w[1].parse::<f64>().expect("milliseconds") * 1e6) as u64;
                m.run(end, &mut input);
            }
            None => continue,
            Some(c) => panic!("unknown command {c}"),
        }
        let now = m.cpu.now_ns();
        let u = m.board.borrow().usage(now);
        let lost = nrf52840::serial_lost(&mut m.cpu.bus);
        println!(
            "ok ms={} awake={} gnss={} receive={} transmit={} lost={},{}",
            now / 1_000_000,
            (now - m.slept) / 1_000_000,
            u.gnss / 1_000_000,
            u.receive / 1_000_000,
            u.transmit / 1_000_000,
            lost[0],
            lost[1]
        );
        std::io::stdout().flush().unwrap();
    }    if let Some(h) = m.profile {
        let mut h: Vec<_> = h.into_iter().collect();
        h.sort_by_key(|x| std::cmp::Reverse(x.1));
        for (pc, n) in h.iter().take(12) {
            eprintln!("{n:8} {pc:#x}");
        }
        // What may be return addresses on the stack
        let sp = m.cpu.sp();
        let stack: Vec<String> = (0..80).map(|i| m.cpu.read(sp + 4 * i, 4)).filter(|v| v & 1 != 0 && (vectors..0xac000).contains(v)).map(|v| format!("{v:#x}")).collect();
        eprintln!("stack {}", stack.join(" "));
    }
}
