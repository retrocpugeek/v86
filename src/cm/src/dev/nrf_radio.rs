//! The nRF52840's 2.4 GHz side, as far as a Bluetooth LE controller uses it:
//! RADIO, TIMER0, RTC0, PPI, ECB and CCM/AAR. They work as one here, since
//! PPI joins them at exact times; each has its own mapping (`Part`).
//!
//! Chips that share an `Air` hear each other. A packet is put on the air when
//! its sender starts it, at least 24 us before a receiver knows of it, so
//! chips that run in turns of less than that see the right order.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::aes::Aes;
use crate::bus::{Bus, Device, Memory};
use crate::dev::nrf52840::{Regs, Rtc};

const NEVER: u64 = u64::MAX;
const US: u64 = 1000;
/// Before a receiver can know of a packet
pub const NOTICE: u64 = 24 * US;

/// How long a chip's radio has been on, ns.
#[derive(Clone, Copy, Default)]
pub struct RadioUse {
    pub receive: u64,
    pub transmit: u64,
    pub crystal: u64,
}

#[derive(Clone)]
struct Packet {
    from: usize,
    start: u64,
    /// The end of the access address, and of everything
    address: u64,
    end: u64,
    mhz: u32,
    mode: u32,
    access: u32,
    /// CRC start and whitening
    code: (u32, u32),
    /// Header byte, then the payload
    s0: u8,
    data: Vec<u8>,
    spoilt: bool,
    lost: bool,
}

/// What the chips' antennas share.
#[derive(Default)]
pub struct Air {
    packets: Vec<Packet>,
    /// The strength at which they hear each other (dBm); below -95, not at all
    pub rssi: f64,
    /// The share of packets lost, 0 to 1
    pub loss: f64,
    dice: u32,
    pub used: [RadioUse; 2],
    /// Everything sent, if wanted: "FROM US MHZ ACCESS HEADER DATA"
    pub log: Option<Vec<String>>,
}

pub type Aether = Rc<RefCell<Air>>;

impl Air {
    pub fn new() -> Aether { Rc::new(RefCell::new(Air { rssi: -60.0, dice: 0x2545_f491, ..Default::default() })) }

    fn chance(&mut self) -> f64 {
        self.dice ^= self.dice << 13;
        self.dice ^= self.dice >> 17;
        self.dice ^= self.dice << 5;
        self.dice as f64 / u32::MAX as f64
    }

    fn send(&mut self, mut p: Packet) {
        p.lost = self.loss > 0.0 && self.chance() < self.loss;
        if let Some(l) = &mut self.log {
            let data: String = p.data.iter().map(|b| format!("{b:02x}")).collect();
            l.push(format!("{} {} {} {:08x} {:02x} {data}", p.from, p.start / US, 2400 + p.mhz, p.access, p.s0));
        }
        self.packets.retain(|o| o.end + 2_000 * US > p.start);
        for o in &mut self.packets {
            if o.mhz == p.mhz && o.end > p.start && o.start < p.end {
                o.spoilt = true;
                p.spoilt = true;
            }
        }
        self.packets.push(p);
    }

    /// `who` stops sending before its packet has ended.
    fn cut(&mut self, who: usize, now: u64) {
        for p in self.packets.iter_mut().filter(|p| p.from == who && p.end > now) {
            p.spoilt = true;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    Disabled = 0,
    RxRampUp = 1,
    RxIdle = 2,
    Rx = 3,
    RxDisable = 4,
    TxRampUp = 9,
    TxIdle = 10,
    Tx = 11,
    TxDisable = 12,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Due {
    Ready,
    Address,
    Bits,
    Device,
    End,
    Disabled,
}

pub struct Core {
    who: usize,
    air: Aether,
    pub(crate) radio: Regs,
    timer: Regs,
    ppi: Regs,
    ecb: Regs,
    crypt: Regs,
    rtc: Rtc,
    state: State,
    since: u64,
    listening: u64,
    due: Vec<(u64, Due)>,
    got: Option<Packet>,
    /// TIMER0: when COUNTER was 0, if it runs, or where it stopped
    zero: Option<u64>,
    count: u32,
    seen: u64,
    /// Register writes to do, by part
    writes: Vec<(Part, u32, u32)>,
    /// When the crystal oscillator is steady (NEVER: it's off)
    crystal: Rc<Cell<u64>>,
    warned: bool,
}

const RADIO: u32 = 0x4000_1000;
const TIMER0: u32 = 0x4000_8000;
const RTC0: u32 = 0x4000_b000;
const ECB: u32 = 0x4000_e000;
const CRYPT: u32 = 0x4000_f000;
const PPI: u32 = 0x4001_f000;

/// PPI's fixed channels
const FIXED: [(u32, u32); 12] = [
    (TIMER0 + 0x140, RADIO),         // 20: COMPARE0, TXEN
    (TIMER0 + 0x140, RADIO + 4),     // 21: COMPARE0, RXEN
    (TIMER0 + 0x144, RADIO + 0x10),  // 22: COMPARE1, DISABLE
    (RADIO + 0x128, CRYPT),          // 23: BCMATCH, AAR START
    (RADIO + 0x100, CRYPT),          // 24: READY, CCM KSGEN
    (RADIO + 0x104, CRYPT + 4),      // 25: ADDRESS, CCM CRYPT
    (RADIO + 0x104, TIMER0 + 0x44),  // 26: ADDRESS, CAPTURE1
    (RADIO + 0x10c, TIMER0 + 0x48),  // 27: END, CAPTURE2
    (RTC0 + 0x140, RADIO),           // 28: COMPARE0, TXEN
    (RTC0 + 0x140, RADIO + 4),       // 29: COMPARE0, RXEN
    (RTC0 + 0x140, TIMER0 + 0xc),    // 30: COMPARE0, CLEAR
    (RTC0 + 0x140, TIMER0),          // 31: COMPARE0, START
];

impl Core {
    fn bit_ns(&self) -> u64 { if self.radio.get(0x510) == 4 { 500 } else { 1000 } }
    fn two(&self) -> bool { self.radio.get(0x510) == 4 }

    /// The packet being, or next to be, received
    fn incoming(&self) -> Option<Packet> {
        let air = self.air.borrow();
        if self.state != State::Rx || self.got.is_some() || air.rssi < -95.0 {
            return None;
        }
        let access = self.radio.get(0x524) << 24 | self.radio.get(0x51c) >> 8;
        air.packets
            .iter()
            .filter(|p| {
                p.from != self.who
                    && !p.lost
                    && p.mhz == self.radio.get(0x508)
                    && p.mode == self.radio.get(0x510)
                    && p.access == access
                    // (Half of the preamble will do)
                    && self.listening <= p.start + 4 * self.bit_ns()
            })
            .min_by_key(|p| p.address)
            .cloned()
    }
    fn hears_at(&self, p: &Packet) -> u64 { p.address + if self.two() { 2 } else { 6 } * US }

    fn ticks(&self, now: u64) -> u64 {
        match self.zero {
            Some(z) => (now.saturating_sub(z)) * 16 / 1000 >> self.timer.get(0x510).min(9),
            None => self.count as u64,
        }
    }
    fn compare_at(&self, i: u32) -> Option<u64> {
        let (cc, z) = (self.timer.get(0x540 + i * 4) as u64, self.zero?);
        (cc > self.seen).then(|| z + ((cc << self.timer.get(0x510).min(9)) * 1000).div_ceil(16))
    }

    pub fn next(&self) -> u64 {
        let mut t = self.rtc.next_event_ns();
        for i in 0..6 {
            t = t.min(self.compare_at(i).unwrap_or(NEVER));
        }
        for d in &self.due {
            t = t.min(d.0);
        }
        if let Some(p) = self.incoming() {
            t = t.min(self.hears_at(&p));
        }
        t
    }

    fn advance(&mut self, mem: &mut Memory, now: u64) {
        loop {
            let t = self.next();
            if t > now {
                break;
            }
            if self.rtc.next_event_ns() <= t {
                let events = self.rtc.step(t);
                for i in 0..4 {
                    if events >> i & 1 != 0 {
                        self.fire(RTC0 + 0x140 + i * 4, mem, t);
                    }
                }
                continue;
            }
            if let Some(i) = (0..6).find(|&i| self.compare_at(i).is_some_and(|c| c <= t)) {
                // (All that compare at this count)
                let cc = self.timer.get(0x540 + i * 4);
                let same: Vec<u32> = (0..6).filter(|j| self.timer.get(0x540 + j * 4) == cc).collect();
                self.seen = cc as u64;
                for j in same {
                    self.timer.event(0x140 + j * 4);
                    self.fire(TIMER0 + 0x140 + j * 4, mem, t);
                }
                continue;
            }
            if let Some(i) = self.due.iter().position(|d| d.0 <= t) {
                let (_, what) = self.due.remove(i);
                self.radio_due(what, mem, t);
                continue;
            }
            if let Some(p) = self.incoming() {
                self.hear(p, mem, t);
            }
        }
    }

    /// An event has happened: what PPI does about it.
    fn fire(&mut self, event: u32, mem: &mut Memory, t: u64) {
        let on = self.ppi.get(0x500);
        for ch in 0..32 {
            if on >> ch & 1 == 0 {
                continue;
            }
            let (e, task, fork) = match ch {
                0..=19 => (self.ppi.get(0x510 + ch * 8), self.ppi.get(0x514 + ch * 8), self.ppi.get(0x910 + ch * 4)),
                _ => (FIXED[ch as usize - 20].0, FIXED[ch as usize - 20].1, self.ppi.get(0x910 + ch * 4)),
            };
            if e == event {
                self.task(task, mem, t);
                if fork != 0 {
                    self.task(fork, mem, t);
                }
            }
        }
    }

    fn task(&mut self, at: u32, mem: &mut Memory, t: u64) {
        match (at & !0xfff, at & 0xfff) {
            (RADIO, off) => self.radio_task(off, mem, t),
            (TIMER0, 0) if self.zero.is_none() => {
                let gone = ((self.count as u64) << self.timer.get(0x510).min(9)) * 1000 / 16;
                self.zero = Some(t - gone.min(t));
                self.seen = self.count as u64;
            }
            (TIMER0, 0) => {}
            (TIMER0, 4 | 0x10) => {
                self.count = self.ticks(t) as u32;
                self.zero = None;
            }
            (TIMER0, 0xc) => {
                self.count = 0;
                self.seen = 0;
                if self.zero.is_some() {
                    self.zero = Some(t);
                }
            }
            (TIMER0, off @ 0x40..=0x54) => {
                let n = self.ticks(t);
                self.timer.set(0x540 + off - 0x40, n as u32);
                self.seen = self.seen.max(n);
            }
            (CRYPT, off) => self.crypt_task(off, mem),
            _ => eprintln!("nrf_radio: PPI task {at:#x} is not modelled"),
        }
    }

    // ---- RADIO ----

    fn enter(&mut self, s: State, t: u64) {
        let mut air = self.air.borrow_mut();
        let on = t.saturating_sub(self.since);
        match self.state {
            State::RxRampUp | State::RxIdle | State::Rx => air.used[self.who].receive += on,
            State::TxRampUp | State::TxIdle | State::Tx => air.used[self.who].transmit += on,
            _ => {}
        }
        (self.state, self.since) = (s, t);
    }

    fn event(&mut self, off: u32, mem: &mut Memory, t: u64) {
        self.radio.event(off);
        self.fire(RADIO + off, mem, t);
        let shorts = self.radio.get(0x200);
        let on = |b: u32| shorts >> b & 1 != 0;
        match off {
            0x100 if on(0) => self.radio_task(8, mem, t),
            0x104 => {
                if on(4) {
                    self.radio_task(0x14, mem, t);
                }
            }
            0x10c if on(1) => self.radio_task(0x10, mem, t),
            0x10c if on(5) => self.radio_task(8, mem, t),
            0x110 if on(2) => self.radio_task(0, mem, t),
            0x110 if on(3) => self.radio_task(4, mem, t),
            _ => {}
        }
    }

    fn radio_task(&mut self, off: u32, mem: &mut Memory, t: u64) {
        let ramp = if self.radio.get(0x650) & 1 != 0 { 40 } else { 140 } * US;
        match (off, self.state) {
            (0, State::Disabled | State::RxIdle | State::TxIdle) | (4, State::Disabled | State::RxIdle | State::TxIdle) => {
                if t < self.crystal.get() && !std::mem::replace(&mut self.warned, true) {
                    eprintln!("nrf_radio: the radio of chip {} starts without a steady crystal ({} us)", self.who, t / US);
                }
                self.enter(if off == 0 { State::TxRampUp } else { State::RxRampUp }, t);
                self.due = vec![(t + ramp, Due::Ready)];
            }
            (8, State::TxIdle) => self.transmit(mem, t),
            (8, State::RxIdle) => {
                self.enter(State::Rx, t);
                self.listening = t;
                self.got = None;
            }
            (0xc, State::Rx | State::Tx) => {
                self.due.clear();
                self.got = None;
                self.air.borrow_mut().cut(self.who, t);
                self.enter(if self.state == State::Rx { State::RxIdle } else { State::TxIdle }, t);
            }
            (0x10, s) => {
                let (next, us) = match s {
                    State::TxRampUp | State::TxIdle | State::Tx => (State::TxDisable, if self.two() { 4 } else { 6 }),
                    State::RxRampUp | State::RxIdle | State::Rx => (State::RxDisable, if self.two() { 0 } else { 1 }),
                    State::Disabled => return self.event(0x110, mem, t),
                    _ => return,
                };
                if s == State::Tx {
                    self.air.borrow_mut().cut(self.who, t);
                }
                self.got = None;
                self.enter(next, t);
                self.due = vec![(t + us * US, Due::Disabled)];
            }
            (0x14, _) => {
                self.radio.set(0x548, -self.air.borrow().rssi as u32 & 0x7f);
                self.radio.event(0x11c);
            }
            (0x18 | 0x1c | 0x20, _) => {}
            (0..=0x20, s) => eprintln!("nrf_radio: chip {} task {off:#x} while {s:?} ({} us)", self.who, t / US),
            _ => {}
        }
    }

    /// Bytes before the payload in memory: S0, LENGTH and perhaps S1
    fn head(&self) -> usize {
        let c = self.radio.get(0x514);
        assert!(c & 0x10f == 0x108, "RADIO: the packet format {c:#x} is not Bluetooth's");
        2 + (c >> 20 & 1) as usize
    }

    fn transmit(&mut self, mem: &mut Memory, t: u64) {
        let (at, head) = (self.radio.get(0x504), self.head());
        let h = mem.ram(at, head).expect("RADIO: the packet is not in RAM").to_vec();
        let n = (h[1] as usize).min(self.radio.get(0x518) as usize & 0xff);
        let data = mem.ram(at + head as u32, n).expect("RADIO: the packet is not in RAM").to_vec();
        let bit = self.bit_ns();
        let start = t + if self.two() { 5 } else { 6 } * US;
        let address = start + if self.two() { 48 } else { 40 } * bit;
        let end = address + (16 + 24 + 8 * n as u64) * bit;
        self.enter(State::Tx, t);
        self.due = vec![(address - if self.two() { 5 } else { 7 } * US, Due::Address), (end - if self.two() { 4 } else { 6 } * US, Due::End)];
        let p = Packet {
            from: self.who,
            start,
            address,
            end,
            mhz: self.radio.get(0x508),
            mode: self.radio.get(0x510),
            access: self.radio.get(0x524) << 24 | self.radio.get(0x51c) >> 8,
            code: (self.radio.get(0x53c) & 0xff_ffff, self.radio.get(0x554) & 0x3f),
            s0: h[0],
            data,
            spoilt: t < self.crystal.get(),
            lost: false,
        };
        self.air.borrow_mut().send(p);
        mem.pause = true;
    }

    fn hear(&mut self, p: Packet, mem: &mut Memory, t: u64) {
        let (at, head, bit) = (self.radio.get(0x504), self.head(), self.bit_ns());
        let n = p.data.len().min(self.radio.get(0x518) as usize & 0xff);
        let m = mem.ram(at, head + n).expect("RADIO: the receive buffer is not in RAM");
        m[0] = p.s0;
        m[1] = p.data.len() as u8;
        if head == 3 {
            m[2] = 0;
        }
        m[head..].copy_from_slice(&p.data[..n]);
        self.due.push((p.end + if self.two() { 1 } else { 4 } * US, Due::End));
        if self.radio.get(0x200) >> 6 & 1 != 0 {
            self.due.push((t + self.radio.get(0x560) as u64 * bit, Due::Bits));
        }
        if self.wanted(&p) {
            self.due.push((t + 64 * bit, Due::Device));
        }
        self.got = Some(p);
        self.event(0x104, mem, t);
    }

    /// The device address match
    fn wanted(&self, p: &Packet) -> bool {
        let c = self.radio.get(0x640);
        p.data.len() >= 6
            && (0..8).any(|i| {
                let a = [self.radio.get(0x600 + i * 4).to_le_bytes(), self.radio.get(0x620 + i * 4).to_le_bytes()].concat();
                c >> i & 1 != 0 && a[..6] == p.data[..6] && c >> (8 + i) & 1 == (p.s0 >> 6 & 1) as u32
            })
    }

    fn radio_due(&mut self, what: Due, mem: &mut Memory, t: u64) {
        match what {
            Due::Ready => {
                let tx = self.state == State::TxRampUp;
                self.enter(if tx { State::TxIdle } else { State::RxIdle }, t);
                self.radio.event(if tx { 0x154 } else { 0x158 });
                self.event(0x100, mem, t);
            }
            Due::Address => self.event(0x104, mem, t),
            Due::Bits => self.event(0x128, mem, t),
            Due::Device => self.radio.event(0x114),
            Due::End => {
                self.radio.event(0x108);
                if self.state == State::Tx {
                    self.enter(State::TxIdle, t);
                } else {
                    let p = self.got.take().unwrap();
                    // (It may have been spoilt since)
                    let spoilt = self.air.borrow().packets.iter().any(|o| o.from == p.from && o.start == p.start && o.spoilt);
                    let good = !spoilt && p.code == (self.radio.get(0x53c) & 0xff_ffff, self.radio.get(0x554) & 0x3f);
                    self.radio.set(0x400, good as u32);
                    self.radio.event(if good { 0x130 } else { 0x134 });
                    self.enter(State::RxIdle, t);
                }
                self.event(0x10c, mem, t);
            }
            Due::Disabled => {
                self.enter(State::Disabled, t);
                self.event(0x110, mem, t);
            }
        }
    }

    /// A new bit count for BCMATCH, while a packet is coming in
    fn recount(&mut self, now: u64) {
        if let (Some(p), true) = (&self.got, self.radio.get(0x200) >> 6 & 1 != 0) {
            let at = self.hears_at(p) + self.radio.get(0x560) as u64 * self.bit_ns();
            self.due.retain(|d| d.1 != Due::Bits);
            if at > now {
                self.due.push((at, Due::Bits));
            }
        }
    }

    // ---- CCM and AAR: the same registers, chosen by ENABLE ----

    fn crypt_task(&mut self, off: u32, mem: &mut Memory) {
        match (off, self.crypt.get(0x500)) {
            (0, 2) => {
                self.crypt.event(0x100);
                if self.crypt.get(0x200) & 1 != 0 {
                    self.ccm(mem);
                }
            }
            (4, 2) => self.ccm(mem),
            (0, 3) => self.resolve(mem),
            _ => {}
        }
    }

    fn ccm(&mut self, mem: &mut Memory) {
        let (mode, cnf, from, to) = (self.crypt.get(0x504), self.crypt.get(0x508), self.crypt.get(0x50c), self.crypt.get(0x510));
        let c = mem.ram(cnf, 33).expect("CCM: the key is not in RAM").to_vec();
        let h = mem.ram(from, 3).expect("CCM: the input is not in RAM").to_vec();
        let n = h[1] as usize;
        let mut data = mem.ram(from + 3, n).expect("CCM: the input is not in RAM").to_vec();
        let mut nonce = [0; 13];
        nonce[..5].copy_from_slice(&c[16..21]);
        nonce[4] = nonce[4] & 0x7f | (c[24] & 1) << 7;
        nonce[5..].copy_from_slice(&c[25..33]);
        let aes = Aes::new(c[..16].try_into().unwrap());
        let decrypt = mode & 1 != 0;
        let mut good = true;
        if n > 0 {
            if decrypt {
                let mic = data.split_off(n.saturating_sub(4));
                aes.ctr(&nonce, &mut data);
                good = mic == aes.mic(&nonce, h[0] & 0xe3, &data);
            } else {
                let mic = aes.mic(&nonce, h[0] & 0xe3, &data);
                aes.ctr(&nonce, &mut data);
                data.extend(mic);
            }
        }
        let out = mem.ram(to, 3 + data.len()).expect("CCM: the output is not in RAM");
        out[..3].copy_from_slice(&[h[0], data.len() as u8, h[2]]);
        out[3..].copy_from_slice(&data);
        self.crypt.set(0x400, good as u32);
        self.crypt.event(0x104);
    }

    fn resolve(&mut self, mem: &mut Memory) {
        let (n, keys, at) = (self.crypt.get(0x504) & 0x1f, self.crypt.get(0x508), self.crypt.get(0x510));
        let a = mem.ram(at + 3, 6).expect("AAR: the address is not in RAM").to_vec();
        let mut found = None;
        if a[5] >> 6 == 1 {
            let mut block = [0; 16];
            block[13..].copy_from_slice(&[a[5], a[4], a[3]]);
            for i in 0..n {
                let k = mem.ram(keys + i * 16, 16).expect("AAR: the keys are not in RAM");
                let h = Aes::new((&*k).try_into().unwrap()).encrypt(&block);
                if [h[15], h[14], h[13]] == a[..3] {
                    found = Some(i);
                    break;
                }
            }
        }
        self.crypt.set(0x400, found.unwrap_or(0));
        self.crypt.event(if found.is_some() { 0x104 } else { 0x108 });
        self.crypt.event(0x100);
    }

    // ---- registers ----

    fn apply(&mut self, part: Part, off: u32, v: u32, mem: &mut Memory, now: u64) {
        let task = off < 0x100 && v & 1 != 0;
        match part {
            Part::Radio if task => self.radio_task(off, mem, now),
            Part::Timer if task => self.task(TIMER0 + off, mem, now),
            Part::Crypt if task => self.crypt_task(off, mem),
            Part::Radio => {
                if off == 0xffc && v & 1 == 0 {
                    self.enter(State::Disabled, now);
                    self.radio = Regs::new();
                    self.due.clear();
                    self.got = None;
                }
                self.radio.write(off, v);
                if off == 0x560 {
                    self.recount(now);
                }
            }
            Part::Timer => {
                self.timer.write(off, v);
                if (0x540..0x558).contains(&off) {
                    self.seen = self.seen.max(self.ticks(now));
                }
            }
            Part::Rtc => self.rtc.write(off, 4, v, now),
            Part::Ppi => {
                let on = self.ppi.get(0x500);
                match off {
                    0x504 => self.ppi.set(0x500, on | v),
                    0x508 => self.ppi.set(0x500, on & !v),
                    _ => self.ppi.write(off, v),
                }
            }
            Part::Ecb if task => {
                if off == 0 {
                    let m = mem.ram(self.ecb.get(0x504), 48).expect("ECB: the data is not in RAM");
                    let out = Aes::new(m[..16].try_into().unwrap()).encrypt(m[16..32].try_into().unwrap());
                    m[32..].copy_from_slice(&out);
                    self.ecb.event(0x100);
                }
            }
            Part::Ecb => self.ecb.write(off, v),
            Part::Crypt => self.crypt.write(off, v),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Part {
    Radio,
    Timer,
    Rtc,
    Ppi,
    Ecb,
    Crypt,
}

struct Window {
    core: Rc<RefCell<Core>>,
    part: Part,
    /// The interrupt line as the processor last saw it
    told: Cell<bool>,
}

impl Window {
    fn line(&self) -> bool {
        let c = self.core.borrow();
        match self.part {
            Part::Radio => c.radio.irq(),
            Part::Timer => c.timer.irq(),
            Part::Rtc => c.rtc.irq(),
            Part::Ecb => c.ecb.irq(),
            Part::Crypt => c.crypt.irq(),
            Part::Ppi => false,
        }
    }
}

impl Device for Window {
    fn read(&mut self, off: u32, size: u32, now: u64) -> u32 {
        let mut c = self.core.borrow_mut();
        match (self.part, off) {
            (Part::Radio, 0x550) => c.state as u32,
            (Part::Radio, _) => c.radio.read(off),
            (Part::Timer, _) => c.timer.read(off),
            (Part::Rtc, _) => c.rtc.read(off, size, now),
            (Part::Ppi, 0x504 | 0x508) => c.ppi.get(0x500),
            (Part::Ppi, _) => c.ppi.read(off),
            (Part::Ecb, _) => c.ecb.read(off),
            (Part::Crypt, _) => c.crypt.read(off),
        }
    }
    fn write(&mut self, off: u32, _size: u32, v: u32, _now: u64) { self.core.borrow_mut().writes.push((self.part, off, v)); }
    fn master(&mut self, mem: &mut Memory, now: u64) {
        let mut c = self.core.borrow_mut();
        c.advance(mem, now);
        for (part, off, v) in std::mem::take(&mut c.writes) {
            c.apply(part, off, v, mem, now);
        }
    }
    fn next_event_ns(&self) -> u64 {
        if self.line() != self.told.get() {
            0
        } else if self.part == Part::Radio {
            self.core.borrow().next()
        } else {
            NEVER
        }
    }
    fn irq(&self) -> bool {
        let l = self.line();
        self.told.set(l);
        l
    }
    fn as_any(&mut self) -> &mut dyn Any { self }
}

/// Maps them all. `who`: 0 or 1, this chip on the air; `crystal`: when the
/// high frequency crystal is steady; `rtc`: RTC0.
pub(crate) fn map(bus: &mut Bus, air: Aether, who: usize, crystal: Rc<Cell<u64>>, rtc: Rtc) {
    let core = Rc::new(RefCell::new(Core {
        who,
        air,
        radio: Regs::new(),
        timer: Regs::new(),
        ppi: Regs::new(),
        ecb: Regs::new(),
        crypt: Regs::new(),
        rtc,
        state: State::Disabled,
        since: 0,
        listening: 0,
        due: Vec::new(),
        got: None,
        zero: None,
        count: 0,
        seen: 0,
        writes: Vec::new(),
        crystal,
        warned: false,
    }));
    for (base, irq, part) in [
        (RADIO, Some(1), Part::Radio),
        (TIMER0, Some(8), Part::Timer),
        (RTC0, Some(11), Part::Rtc),
        (ECB, Some(14), Part::Ecb),
        (CRYPT, Some(15), Part::Crypt),
        (PPI, None, Part::Ppi),
    ] {
        bus.map(base, 0x1000, irq, Box::new(Window { core: core.clone(), part, told: Cell::new(false) }));
    }
}
