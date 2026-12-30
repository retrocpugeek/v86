//! The Heltec Mesh Node T114 V2 as the vehicle tracker uses it: an nRF52840
//! (dev/nrf52840.rs) with an SX1262 radio, an L76K GNSS receiver, a W25Q128
//! flash chip, an LIS3DH accelerometer, and the car's voltages. The host sets
//! what surrounds it (`Env`) and carries its radio frames.

use std::collections::VecDeque;

use crate::dev::nrf52840::Pins;

const NEVER: u64 = u64::MAX;
const MS: u64 = 1_000_000;
const SEC: u64 = 1_000_000_000;

const fn p1(n: usize) -> usize { 32 + n }

mod pin {
    use super::p1;
    pub const CELL_ADC: usize = 4;
    pub const CELL_ENABLE: usize = 6;
    pub const FLASH_CS: usize = p1(15);
    pub const FLASH: [usize; 3] = [p1(14), p1(12), p1(13)];
    pub const SYNC_RX: usize = 9;
    pub const SYNC_TX: usize = 10;
    pub const ACCEL: [usize; 2] = [13, 16];
    pub const ACCEL_INT: usize = p1(1);
    pub const BUSY: usize = 17;
    pub const RADIO: [usize; 3] = [19, 22, 23];
    pub const DIO1: usize = 20;
    pub const GNSS_POWER: usize = 21;
    pub const RADIO_CS: usize = 24;
    pub const RADIO_RESET: usize = 25;
    pub const NTC_SUPPLY: usize = 28;
    pub const NTC: usize = 29;
    pub const IGNITION: usize = 30;
    pub const VEHICLE: usize = 31;
    pub const BUTTON: usize = p1(10);
    pub const BUTTON2: usize = 8; // outside the case
    pub const LIGHT: [usize; 3] = [9, 10, p1(0)]; // red, green, blue
    pub const GNSS_RUN: usize = p1(2);
    pub const GNSS_TX: usize = p1(5); // the receiver's output
}

/// The world around the board, set by the host.
#[derive(Clone, Debug)]
pub struct Env {
    /// Unix time at time 0
    pub utc: u64,
    pub lat: f64,
    pub lon: f64,
    pub altitude: f64,
    pub kmh: f64,
    pub heading: f64,
    /// Seconds from power-up to a fix; negative for never
    pub fix_after: f64,
    pub hdop: f64,
    /// The strongest acceleration from shaking, mg
    pub shake: f64,
    /// Gravity along the accelerometer's axes, mg
    pub gravity: [f64; 3],
    pub vehicle_mv: f64,
    pub ignition_mv: f64,
    pub cell_mv: f64,
    pub usb: bool,
    pub celsius: f64,
    /// The user button is held down
    pub button: bool,
    /// The one outside the case is
    pub button2: bool,
    /// A cable is in the sync port, and holds its input high
    pub cable: bool,
}

impl Default for Env {
    fn default() -> Env {
        Env {
            utc: 1_767_225_600,
            lat: 0.0,
            lon: 0.0,
            altitude: 30.0,
            kmh: 0.0,
            heading: 0.0,
            fix_after: 5.0,
            hdop: 1.1,
            shake: 0.0,
            gravity: [0.0, 0.0, 1000.0],
            vehicle_mv: 12600.0,
            ignition_mv: 0.0,
            cell_mv: 3900.0,
            button: false,
            button2: false,
            cable: true,
            usb: false,
            celsius: 25.0,
        }
    }
}

/// How long the parts that use the most power have run.
#[derive(Clone, Copy, Default, Debug)]
pub struct Use {
    pub gnss: u64,
    pub receive: u64,
    pub transmit: u64,
}

/// A frame on the air.
#[derive(Clone, Debug)]
pub struct Frame {
    pub start: u64,
    pub end: u64,
    pub hz: u32,
    pub sf: u8,
    pub khz: u32,
    pub inverted: bool,
    pub data: Vec<u8>,
}

// ---- SX1262 ----

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Sleep { warm: bool },
    Standby,
    Fs,
    Rx,
    Tx,
}

struct Radio {
    selected: bool,
    cmd: Vec<u8>,
    mode: Mode,
    since: u64,
    busy_until: u64,
    regs: Vec<u8>,
    buf: [u8; 256],
    hz: u32,
    modulation: [u8; 4],
    packet: [u8; 6],
    base: [u8; 2],
    /// SetLoRaSymbNumTimeout: how long to look for a preamble
    search: u8,
    lora: bool,
    irq: u16,
    irq_mask: u16,
    dio1_mask: u16,
    errors: u16,
    tcxo: bool,
    rf_switch: bool,
    rx_at: (u8, u8), // length and start of the last frame received
    /// What is to come: when, interrupt bits, and whether the radio then stops
    due: Vec<(u64, u16, bool)>,
    incoming: Option<Vec<u8>>,
    air: Vec<Frame>,
}

impl Radio {
    fn new() -> Radio {
        let mut regs = vec![0; 0x1000];
        regs[0x320..0x330].copy_from_slice(b"SX1261 V2D 2D02\0");
        regs[0x736] = 0x0d;
        regs[0x740..0x742].copy_from_slice(&[0x14, 0x24]);
        Radio {
            selected: false,
            cmd: Vec::new(),
            mode: Mode::Standby,
            since: 0,
            busy_until: 0,
            regs,
            buf: [0; 256],
            hz: 0,
            modulation: [7, 4, 1, 0],
            packet: [0, 8, 0, 0, 0, 0],
            base: [0; 2],
            search: 0,
            lora: false,
            irq: 0,
            irq_mask: 0,
            dio1_mask: 0,
            errors: 0,
            tcxo: false,
            rf_switch: false,
            rx_at: (0, 0),
            due: Vec::new(),
            incoming: None,
            air: Vec::new(),
        }
    }

    fn khz(&self) -> u32 { match self.modulation[1] { 3 => 62, 4 => 125, 5 => 250, 6 => 500, _ => 0 } }
    fn symbol_ns(&self) -> u64 {
        let hz = match self.modulation[1] { 3 => 62_500, k if (4..=6).contains(&k) => self.khz() as u64 * 1000, _ => 125_000 };
        (SEC << self.modulation[0]) / hz
    }
    /// Time on air (SX1261/2 datasheet, 6.1.4), for SF7 and above.
    fn airtime(&self, len: usize, crc: bool) -> u64 {
        let sf = self.modulation[0] as i64;
        let implicit = self.packet[2] as i64;
        let bits = 8 * len as i64 + 16 * crc as i64 - 4 * sf + 28 - 20 * implicit;
        let per = 4 * (sf - 2 * self.modulation[3] as i64);
        let symbols = 8 + (bits.max(0) + per - 1) / per * (self.modulation[2] as i64 + 4);
        let preamble = u16::from_be_bytes([self.packet[0], self.packet[1]]) as i64;
        (4 * (preamble + symbols) + 17) as u64 * self.symbol_ns() / 4
    }

    fn enter(&mut self, m: Mode, now: u64, used: &mut Use) {
        match self.mode {
            Mode::Rx => used.receive += now - self.since,
            Mode::Tx => used.transmit += now - self.since,
            _ => {}
        }
        (self.mode, self.since) = (m, now);
        if !matches!(m, Mode::Rx | Mode::Tx) {
            self.due.clear();
        }
    }

    fn status(&self) -> u8 {
        let m = match self.mode {
            Mode::Sleep { .. } | Mode::Standby => 2,
            Mode::Fs => 4,
            Mode::Rx => 5,
            Mode::Tx => 6,
        };
        m << 4 | 1 << 1
    }

    /// The byte out while the next byte goes in.
    fn answer(&self) -> u8 {
        let c = &self.cmd;
        let n = c.len();
        let part = |b: &[u8]| if n >= 2 { b.get(n - 2).copied().unwrap_or(0) } else { self.status() };
        match c.first() {
            Some(0x1d) if n >= 4 => {
                let a = u16::from_be_bytes([c[1], c[2]]) as usize + n - 4;
                self.regs.get(a).copied().unwrap_or(0)
            }
            Some(0x1e) if n >= 3 => self.buf[(c[1] as usize + n - 3) & 0xff],
            Some(0x12) => part(&self.irq.to_be_bytes()),
            Some(0x13) => part(&[self.rx_at.0, self.rx_at.1]),
            Some(0x14) => part(&[160, 28, 160]), // -80 dBm, 7 dB
            Some(0x15) => part(&[220]),
            Some(0x17) => part(&self.errors.to_be_bytes()),
            Some(0x11) => part(&[self.lora as u8]),
            _ => self.status(),
        }
    }

    fn select(&mut self, on: bool, now: u64, used: &mut Use, sent: &mut Vec<Frame>) {
        if on == self.selected {
            return;
        }
        self.selected = on;
        if on {
            if let Mode::Sleep { warm } = self.mode {
                let (old, busy) = (std::mem::replace(self, Radio::new()), if warm { 340_000 } else { 3_500_000 });
                if warm {
                    *self = old;
                }
                self.enter(Mode::Standby, now, used);
                self.busy_until = now + busy;
                self.selected = true;
                self.cmd = vec![0]; // this one only wakes it
                return;
            }
            self.cmd.clear();
            return;
        }
        let c = std::mem::take(&mut self.cmd);
        if c.first().is_some_and(|&o| o != 0) {
            if now < self.busy_until {
                eprintln!("sx1262: command {:#x} while busy, ignored", c[0]);
                return;
            }
            self.busy_until = now + 5_000;
            self.command(&c, now, used, sent);
        }
    }

    fn command(&mut self, c: &[u8], now: u64, used: &mut Use, sent: &mut Vec<Frame>) {
        if std::env::var_os("T114_RADIO").is_some() {
            eprintln!("{:.6} sx1262: {:02x?}", now as f64 / 1e9, &c[..c.len().min(12)]);
        }
        let arg = |i: usize| c.get(i).copied().unwrap_or(0);
        let word = |i: usize| u16::from_be_bytes([arg(i), arg(i + 1)]);
        match c[0] {
            0x84 => {
                self.enter(Mode::Sleep { warm: arg(1) & 4 != 0 }, now, used);
                self.busy_until = NEVER;
            }
            0x80 => self.enter(Mode::Standby, now, used),
            0xc1 => self.enter(Mode::Fs, now, used),
            0x83 => {
                self.enter(Mode::Standby, now, used);
                if !self.ready("transmit") {
                    return;
                }
                let n = self.packet[3] as usize;
                let data = (0..n).map(|i| self.buf[(self.base[0] as usize + i) & 0xff]).collect();
                let start = now + 200_000;
                let end = start + self.airtime(n, self.packet[4] != 0);
                self.enter(Mode::Tx, now, used);
                self.due.push((end, 1, true));
                self.air.clear();
                sent.push(Frame { start, end, hz: self.hz, sf: self.modulation[0], khz: self.khz(), inverted: self.packet[5] != 0, data });
            }
            0x82 => {
                self.enter(Mode::Standby, now, used);
                if !self.ready("receive") {
                    return;
                }
                self.enter(Mode::Rx, now, used);
                let ticks = u32::from_be_bytes([0, arg(1), arg(2), arg(3)]) as u64;
                let end = if ticks == 0 || ticks == 0xff_ffff { NEVER } else { now + ticks * 15_625 };
                let symbol = self.symbol_ns();
                let end = if self.search > 0 { end.min(now + self.search as u64 * symbol) } else { end };
                // It must hear five symbols of the preamble to lock on
                let heard = self.air.iter().find(|f| {
                    f.hz.abs_diff(self.hz) < 1000
                        && (f.sf, f.khz) == (self.modulation[0], self.khz())
                        && f.inverted == (self.packet[5] != 0)
                        && now <= f.start + 3 * symbol
                        && f.start + 5 * symbol <= end
                });
                if let Some(f) = heard {
                    let start = f.start;
                    self.incoming = Some(f.data.clone());
                    let done = start + self.airtime(f.data.len(), false);
                    self.due.extend([(start + 5 * symbol, 4, false), (start + 20 * symbol, 0x10, false), (done, 2, end != NEVER)]);
                } else if end != NEVER {
                    self.due.push((end, 0x200, true));
                }
            }
            0xc5 => {
                self.enter(Mode::Standby, now, used);
                if self.ready("sense the channel") {
                    self.enter(Mode::Rx, now, used);
                    self.due.push((now + 4 * self.symbol_ns(), 0x80, true));
                }
            }
            0x0d => {
                for (i, b) in c.iter().skip(3).enumerate() {
                    if let Some(r) = self.regs.get_mut(word(1) as usize + i) {
                        *r = *b;
                    }
                }
            }
            0x0e => c.iter().skip(2).enumerate().for_each(|(i, b)| self.buf[(arg(1) as usize + i) & 0xff] = *b),
            0x08 => (self.irq_mask, self.dio1_mask) = (word(1), word(3)),
            0x02 => self.irq &= !word(1),
            0x07 => self.errors = 0,
            0x9d => self.rf_switch = arg(1) != 0,
            0x97 => {
                self.tcxo = arg(1) == 2;
                if !self.tcxo {
                    eprintln!("sx1262: this board's oscillator needs 1.8 V");
                }
            }
            0x86 => self.hz = ((u32::from_be_bytes([arg(1), arg(2), arg(3), arg(4)]) as u64 * 32_000_000) >> 25) as u32,
            0x8a => self.lora = arg(1) == 1,
            0x8b => self.modulation = [arg(1), arg(2), arg(3), arg(4)],
            0x8c => self.packet = [arg(1), arg(2), arg(3), arg(4), arg(5), arg(6)],
            0xa0 => self.search = arg(1),
            0x8f => self.base = [arg(1), arg(2)],
            0x89 => {
                // Calibration; the oscillator's fails if it isn't powered
                self.busy_until = now + 3_500_000;
                if !self.tcxo {
                    self.errors |= 1 << 5;
                }
            }
            0x98 => self.busy_until = now + 3 * MS,
            _ => {}
        }
    }

    fn ready(&mut self, what: &str) -> bool {
        let sync = self.regs[0x740..0x742] == [0x34, 0x44];
        let ok = self.tcxo && self.rf_switch && self.lora && sync;
        if !ok {
            eprintln!("sx1262: can't {what}: oscillator {}, RF switch {}, LoRa {}, public sync word {sync}", self.tcxo, self.rf_switch, self.lora);
            self.errors |= 1 << 5;
        }
        ok
    }

    fn update(&mut self, now: u64, used: &mut Use) {
        self.due.sort_unstable();
        while let Some(&(at, bits, stop)) = self.due.first().filter(|d| d.0 <= now) {
            self.due.remove(0);
            self.irq |= bits & self.irq_mask;
            if bits & 2 != 0 {
                let data = self.incoming.take().unwrap_or_default();
                for (i, b) in data.iter().enumerate() {
                    self.buf[(self.base[1] as usize + i) & 0xff] = *b;
                }
                self.rx_at = (data.len() as u8, self.base[1]);
            }
            if stop {
                self.enter(Mode::Standby, at, used);
            }
        }
    }
    fn next(&self) -> u64 {
        // (BUSY is polled, or waited for as a pin change)
        self.due.iter().map(|d| d.0).min().unwrap_or(NEVER)
    }
}

// ---- W25Q128 ----

pub struct FlashChip {
    pub data: Vec<u8>,
    selected: bool,
    cmd: Vec<u8>,
    write_enable: bool,
    asleep: bool,
    busy_until: u64,
    /// Where the operation in progress is, what was there, and when it began
    undo: Option<(usize, Vec<u8>, u64)>,
}

impl FlashChip {
    fn new(data: Vec<u8>) -> FlashChip {
        FlashChip { data, selected: false, cmd: Vec::new(), write_enable: false, asleep: false, busy_until: 0, undo: None }
    }
    fn addr(&self) -> usize { self.cmd[1..4].iter().fold(0, |a, b| a << 8 | *b as usize) & 0xff_ffff }
    fn answer(&self, now: u64) -> u8 {
        let n = self.cmd.len();
        let busy = now < self.busy_until;
        match self.cmd.first() {
            Some(5) => busy as u8 | (self.write_enable as u8) << 1,
            _ if busy || self.asleep => 0xff,
            Some(0x9f) => [0xef, 0x40, 0x18].get(n - 1).copied().unwrap_or(0),
            Some(3) if n >= 4 => self.data[(self.addr() + n - 4) & 0xff_ffff],
            _ => 0xff,
        }
    }
    fn select(&mut self, on: bool, now: u64) {
        if on == self.selected {
            return;
        }
        self.selected = on;
        if on {
            self.cmd.clear();
            return;
        }
        let Some(&op) = self.cmd.first() else { return };
        if now < self.busy_until {
            if op != 5 {
                eprintln!("w25q128: command {op:#x} while busy, ignored");
            }
            return;
        }
        self.undo = None;
        if self.asleep && op != 0xab {
            eprintln!("w25q128: command {op:#x} while powered down, ignored");
            return;
        }
        let write = matches!(op, 2 | 0x20) && self.cmd.len() >= 4;
        if write && !self.write_enable {
            eprintln!("w25q128: command {op:#x} without write enable, ignored");
            return;
        }
        match op {
            6 => self.write_enable = true,
            4 => self.write_enable = false,
            0xb9 => self.asleep = true,
            0xab => self.asleep = false,
            2 if write => {
                let page = self.addr() & !0xff;
                self.undo = Some((page, self.data[page..page + 256].to_vec(), now));
                for i in 4..self.cmd.len() {
                    // (past the page's end it wraps, as the real chip does)
                    let at = page | (self.addr() + i - 4) & 0xff;
                    self.data[at] &= self.cmd[i];
                }
                self.busy_until = now + 700_000;
            }
            0x20 if write => {
                let at = self.addr() & !0xfff;
                self.undo = Some((at, self.data[at..at + 4096].to_vec(), now));
                self.data[at..at + 4096].fill(0xff);
                self.busy_until = now + 45 * MS;
            }
            3 | 5 | 0x9f => {}
            _ => eprintln!("w25q128: unknown command {op:#x}"),
        }
        if write {
            self.write_enable = false;
        }
    }
    /// The supply has gone: an operation in progress leaves a mixture.
    fn cut(&mut self, now: u64) {
        if let Some((at, old, _)) = self.undo.take().filter(|_| now < self.busy_until) {
            let mut x = now as u32 | 1;
            for (new, old) in self.data[at..].iter_mut().zip(old) {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                *new = (*new & x as u8) | (old & !(x as u8));
            }
        }
    }
}

// ---- LIS3DH ----

struct Accel {
    regs: [u8; 0x40],
    latched: bool,
    /// The next sample after the interrupt was cleared
    again_at: u64,
}

impl Accel {
    fn new() -> Accel {
        let mut regs = [0; 0x40];
        regs[0x0f] = 0x33;
        regs[0x20] = 7;
        Accel { regs, latched: false, again_at: 0 }
    }
    fn over(&self, env: &Env) -> bool {
        let r = &self.regs;
        if r[0x20] >> 4 == 0 || r[0x30] & 0x2a == 0 {
            return false;
        }
        let gravity = if r[0x21] & 1 != 0 { 0.0 } else { env.gravity.iter().fold(0.0, |a: f64, b| a.max(b.abs())) };
        let lsb = [16.0, 32.0, 62.0, 186.0][(r[0x23] >> 4 & 3) as usize];
        gravity + env.shake > (r[0x32] & 0x7f) as f64 * lsb
    }
    fn line(&mut self, env: &Env, now: u64) -> bool {
        let over = now >= self.again_at && self.over(env);
        if self.regs[0x24] & 8 != 0 {
            self.latched |= over;
        } else {
            self.latched = over;
        }
        self.latched && self.regs[0x22] & 0x40 != 0
    }
    fn read(&mut self, reg: u8, env: &Env, now: u64) -> u8 {
        match reg {
            0x27 => 0x0f,
            0x28..=0x2d => {
                let mg = env.gravity[(reg as usize - 0x28) / 2] + if reg & 6 == 0 { env.shake / 4.0 } else { 0.0 };
                ((mg.clamp(-2000.0, 2000.0) as i16 as i32 * 16).clamp(-32768, 32767) as i16).to_le_bytes()[reg as usize & 1]
            }
            0x31 => {
                let v = (self.latched as u8) << 6;
                self.latched = false;
                self.again_at = now + 100 * MS;
                v
            }
            _ => self.regs[(reg & 0x3f) as usize],
        }
    }
}

// ---- The board ----

pub struct T114 {
    pub env: Env,
    pub used: Use,
    /// Frames the radio has begun to send, for the host to take
    pub sent: Vec<Frame>,
    /// What the sync port has said
    pub said: Vec<u8>,
    /// The host's next stop
    pub stop_at: u64,
    pub flash: FlashChip,
    radio: Radio,
    accel: Accel,
    levels: [Option<bool>; 48],
    /// "MS R G B" for each change of the status light, if wanted
    pub light_log: Option<Vec<String>>,
    /// An input may have changed
    pub changed: bool,
    gnss_since: Option<u64>,
    gnss_next: u64,
    nmea: VecDeque<(u64, u8)>,
    sync_in: VecDeque<(u64, u8)>,
}

impl T114 {
    pub fn new(flash: Vec<u8>, env: Env) -> T114 {
        assert!(flash.len() == 16 << 20);
        T114 {
            env,
            used: Use::default(),
            sent: Vec::new(),
            said: Vec::new(),
            stop_at: NEVER,
            flash: FlashChip::new(flash),
            radio: Radio::new(),
            accel: Accel::new(),
            levels: [None; 48],
            light_log: None,
            changed: false,
            gnss_since: None,
            gnss_next: NEVER,
            nmea: VecDeque::new(),
            sync_in: VecDeque::new(),
        }
    }

    /// Power has gone: returns what the flash chip holds.
    pub fn cut(&mut self, now: u64) -> Vec<u8> {
        self.flash.cut(now);
        std::mem::take(&mut self.flash.data)
    }

    /// Frames that will be on the air for the radio to hear.
    pub fn transmit(&mut self, f: Frame) { self.radio.air.push(f); }

    /// Send to the sync port at 115200 baud.
    pub fn say(&mut self, data: &[u8], now: u64) {
        let mut at = self.sync_in.back().map_or(now, |b| b.0.max(now));
        for b in data {
            at += 86_806;
            self.sync_in.push_back((at, *b));
        }
    }

    pub fn usage(&self, now: u64) -> Use {
        let mut u = self.used;
        u.gnss += self.gnss_since.map_or(0, |s| now - s);
        match self.radio.mode {
            Mode::Rx => u.receive += now - self.radio.since,
            Mode::Tx => u.transmit += now - self.radio.since,
            _ => {}
        }
        u
    }

    fn high(&self, p: usize) -> bool { self.levels[p] == Some(true) }

    /// One second's sentences.
    fn sentences(&mut self, at: u64) {
        let e = &self.env;
        let up = (at - self.gnss_since.unwrap_or(at)) as f64 / 1e9;
        let fixed = e.fix_after >= 0.0 && up >= e.fix_after;
        let t = e.utc + at / SEC;
        let (h, m, s) = (t / 3600 % 24, t / 60 % 60, t % 60);
        // Days to a date (Howard Hinnant's civil_from_days)
        let z = (t / 86400 + 719_468) as i64;
        let (era, doe) = (z / 146_097, z % 146_097);
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let (d, mo) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
        let y = yoe + era * 400 + (mo <= 2) as i64;
        let angle = |v: f64, w: usize| {
            let minutes = (v.abs() * 600_000.0).round() as u64; // 1e-4 minutes
            format!("{:0w$}{:02}.{:04}", minutes / 600_000, minutes / 10_000 % 60, minutes % 10_000)
        };
        let place = format!("{},{},{},{}", angle(e.lat, 2), if e.lat < 0.0 { 'S' } else { 'N' }, angle(e.lon, 3), if e.lon < 0.0 { 'W' } else { 'E' });
        let hms = format!("{h:02}{m:02}{s:02}.000");
        let date = format!("{d:02}{mo:02}{:02}", y % 100);
        let lines = if fixed {
            [
                format!("GNGGA,{hms},{place},1,09,{:.1},{:.1},M,0.0,M,,", e.hdop, e.altitude),
                format!("GNRMC,{hms},A,{place},{:.2},{:.2},{date},,,A", e.kmh / 1.852, e.heading),
            ]
        } else {
            ["GNGGA,,,,,,0,00,25.5,,,,,,".into(), "GNRMC,,V,,,,,,,,,,N".into()]
        };
        self.nmea.clear();
        let mut t = at;
        for l in lines {
            let sum = l.bytes().fold(0, |a, b| a ^ b);
            for b in format!("${l}*{sum:02X}\r\n").bytes() {
                t += 10 * SEC / 9600;
                self.nmea.push_back((t, b));
            }
        }
    }
}

impl Pins for T114 {
    fn input(&mut self, p: usize, now: u64) -> bool {
        match p {
            pin::BUSY => now < self.radio.busy_until || self.levels[pin::RADIO_RESET] == Some(false),
            pin::DIO1 => self.radio.irq & self.radio.dio1_mask != 0,
            pin::BUTTON => !self.env.button,
            pin::BUTTON2 => !self.env.button2,
            pin::SYNC_RX => self.env.cable,
            pin::ACCEL_INT => self.accel.line(&self.env, now),
            _ => true,
        }
    }

    fn outputs(&mut self, levels: &[Option<bool>; 48], now: u64) {
        let old = std::mem::replace(&mut self.levels, *levels);
        if let Some(log) = &mut self.light_log {
            let lit = |l: &[Option<bool>; 48]| pin::LIGHT.map(|p| (l[p] == Some(true)) as u8);
            let [r, g, b] = lit(levels);
            if lit(&old) != [r, g, b] {
                log.push(format!("{} {r} {g} {b}", now / MS));
            }
        }
        if old[pin::RADIO_RESET] != Some(false) && levels[pin::RADIO_RESET] == Some(false) {
            self.radio.enter(Mode::Standby, now, &mut self.used);
            self.radio = Radio::new();
        } else if old[pin::RADIO_RESET] == Some(false) && levels[pin::RADIO_RESET] != Some(false) {
            self.radio.busy_until = now + 3_500_000;
        }
        self.radio.select(levels[pin::RADIO_CS] == Some(false), now, &mut self.used, &mut self.sent);
        self.flash.select(levels[pin::FLASH_CS] == Some(false), now);
        let on = self.high(pin::GNSS_POWER) && self.high(pin::GNSS_RUN);
        match (on, self.gnss_since) {
            (true, None) => {
                self.gnss_since = Some(now);
                self.gnss_next = (now + SEC * 3 / 10).div_ceil(SEC) * SEC;
            }
            (false, Some(since)) => {
                self.used.gnss += now - since;
                (self.gnss_since, self.gnss_next) = (None, NEVER);
                self.nmea.clear();
            }
            _ => {}
        }
    }

    fn spi(&mut self, pins: [usize; 3], tx: &[u8], now: u64) -> Vec<u8> {
        let (radio, flash) = (pins == pin::RADIO, pins == pin::FLASH);
        tx.iter()
            .map(|b| {
                if radio && self.radio.selected {
                    let v = self.radio.answer();
                    self.radio.cmd.push(*b);
                    v
                } else if flash && self.flash.selected {
                    let v = self.flash.answer(now);
                    self.flash.cmd.push(*b);
                    v
                } else {
                    0xff
                }
            })
            .collect()
    }

    fn i2c(&mut self, pins: [usize; 2], addr: u8, tx: &[u8], rx: usize, now: u64) -> Option<Vec<u8>> {
        if pins != pin::ACCEL || addr != 0x18 {
            return None;
        }
        let (&sub, data) = tx.split_first()?;
        let step = |i: usize| if sub & 0x80 != 0 { (sub & 0x7f).wrapping_add(i as u8) & 0x3f } else { sub & 0x3f };
        for (i, b) in data.iter().enumerate() {
            if matches!(step(i), 0x1e..=0x26 | 0x2e | 0x30 | 0x32..=0x34 | 0x36..=0x3f) {
                self.accel.regs[step(i) as usize] = *b;
            }
        }
        let env = self.env.clone();
        self.changed = true;
        Some((0..rx).map(|i| self.accel.read(step(i), &env, now)).collect())
    }

    fn uart_out(&mut self, p: usize, baud: u32, data: &[u8], _now: u64) {
        if p == pin::SYNC_TX && baud.abs_diff(115_200) < 3000 {
            self.said.extend(data);
        }
    }

    fn uart_in(&mut self, p: usize, baud: u32, take: bool, _now: u64) -> Option<(u64, u8)> {
        let (q, rate) = match p {
            pin::GNSS_TX => (&mut self.nmea, 9600),
            pin::SYNC_RX => (&mut self.sync_in, 115_200),
            _ => return None,
        };
        let wrong = baud.abs_diff(rate) > rate / 40;
        let b = if take { q.pop_front() } else { q.front().copied() };
        b.map(|(t, b)| (t, if wrong { b ^ 0x5a } else { b }))
    }

    fn analogue(&mut self, p: usize) -> u32 {
        let e = &self.env;
        let mv = match p {
            pin::VEHICLE => e.vehicle_mv / 7.8,
            pin::IGNITION => e.ignition_mv / 7.8,
            pin::CELL_ADC if self.high(pin::CELL_ENABLE) => e.cell_mv / 4.916,
            pin::NTC if self.high(pin::NTC_SUPPLY) => {
                let r = 10_000.0 * (3950.0 * (1.0 / (e.celsius + 273.15) - 1.0 / 298.15)).exp();
                3300.0 * r / (r + 10_000.0)
            }
            _ => 0.0,
        };
        mv.max(0.0) as u32
    }

    fn usb_power(&self) -> bool { self.env.usb }
    fn celsius(&self) -> f32 { self.env.celsius as f32 }

    fn update(&mut self, now: u64) {
        self.changed = false;
        if self.accel.again_at <= now {
            self.accel.again_at = 0;
        }
        self.radio.update(now, &mut self.used);
        while self.gnss_next <= now {
            let at = self.gnss_next;
            self.sentences(at);
            self.gnss_next += SEC;
        }
    }

    fn next_event_ns(&self) -> u64 {
        if self.changed {
            return 0;
        }
        let accel = if self.accel.again_at > 0 { self.accel.again_at } else { NEVER };
        self.radio.next().min(accel).min(self.gnss_next).min(self.stop_at)
    }
}
