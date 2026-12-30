//! The vehicle tracker's board on this computer, driven line by line on
//! standard input (tracker.rs says how) by the tracker's own tests:
//!
//!   t114run firmware.elf [--config page.bin@ADDR] [--from ADDR] [--phone controller.elf]
//!
//! and, here only,
//!
//!   save FILE            write the flash chip's contents

use std::io::{BufRead, Write};

use v86_cm::bus::Bus;
use v86_cm::dev::nrf52840;
use v86_cm::tracker::Tracker;

fn number(s: &str) -> u32 { s.strip_prefix("0x").map_or_else(|| s.parse(), |h| u32::from_str_radix(h, 16)).expect("a number") }

fn main() {
    let mut args = std::env::args().skip(1);
    let elf = args.next().expect("usage: t114run firmware.elf [--config page.bin@ADDR] [--from ADDR] [--phone controller.elf]");
    let blank = || Bus::new(nrf52840::FLASH_SIZE, 4, 1, 1, false);
    let load = |bus: &mut Bus, file: &str| v86_cm::elf::load(bus, &std::fs::read(file).expect("the firmware")).expect("the firmware");
    let (mut flash, mut phone) = (blank(), None);
    load(&mut flash, &elf);
    let mut vectors = 0x26000;
    while let Some(a) = args.next() {
        let v = args.next().expect("a value");
        match a.as_str() {
            "--config" => {
                let (file, at) = v.rsplit_once('@').expect("page.bin@ADDR");
                flash.load(number(at), &std::fs::read(file).expect("the configuration")).unwrap();
            }
            "--phone" => load(phone.insert(blank()), &v),
            "--from" => vectors = number(&v),
            _ => panic!("unknown option {a}"),
        }
    }
    let mut t = Tracker::new(flash.flash, vectors);
    if let Some(p) = phone {
        t.add_phone(p.flash);
    }
    t.profile = std::env::var_os("T114_PROFILE").map(|_| Default::default());
    for l in std::io::stdin().lock().lines() {
        let l = l.expect("input");
        match l.strip_prefix("save ") {
            Some(file) => {
                std::fs::write(file, &t.board.borrow().flash.data).expect("saving");
                println!("ok");
            }
            None => t.line(&l).unwrap_or_else(|e| panic!("{e}")),
        }
        while let Some(l) = t.next() {
            println!("{l}");
        }
        std::io::stdout().flush().unwrap();
        if t.stopped {
            std::process::exit(1);
        }
    }
    if let Some(h) = t.profile {
        let mut h: Vec<_> = h.into_iter().collect();
        h.sort_by_key(|x| std::cmp::Reverse(x.1));
        for (pc, n) in h.iter().take(12) {
            eprintln!("{n:8} {pc:#x}");
        }
        // What may be return addresses on the stack
        let sp = t.cpu.sp();
        let stack: Vec<String> = (0..80).map(|i| t.cpu.read(sp + 4 * i, 4)).filter(|v| v & 1 != 0 && (vectors..0xac000).contains(v)).map(|v| format!("{v:#x}")).collect();
        eprintln!("stack {}", stack.join(" "));
    }
}
