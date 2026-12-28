//! The encoders against recordings of real devices (the golden corpus of the decoders crate,
//! whose contents were decoded by sigrok, not by Bus Badger). For each recorded frame the
//! encoder is given the contents and must produce the same signal. This keeps a shared
//! misunderstanding of a protocol from passing as "encoder and decoder agree".

use bus_badger_bench::encode::{can, i2c, i2s, onewire, spi, swd, uart, Traffic};
use bus_badger_bench::signal::CLOCK_HZ;
use bus_badger_core::io::load_sr;
use bus_badger_core::CaptureStore;
use serde_json::Value;
use std::path::PathBuf;

struct Golden {
    json: Value,
    store: CaptureStore,
}

impl Golden {
    fn load(name: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../decoders/tests/fixtures");
        let text = std::fs::read_to_string(dir.join("golden").join(format!("{name}.json"))).unwrap();
        let json: Value = serde_json::from_str(&text).unwrap();
        let store = load_sr(dir.join(json["capture"].as_str().unwrap())).unwrap();
        Self { json, store }
    }

    fn channel(&self, name: &str) -> usize {
        self.json["channels"][name].as_u64().unwrap() as usize
    }

    fn option(&self, name: &str) -> Option<f64> {
        self.json["options"][name].as_f64()
    }

    fn events(&self, kind: &str) -> Vec<&Value> {
        self.json["events"].as_array().unwrap().iter().filter(|e| e["k"] == kind).collect()
    }

    /// `(seconds since `from`, level)` of the edges on `channel` from sample `from` on.
    fn edges(&self, channel: usize, from: u64, seconds: f64) -> Vec<(f64, bool)> {
        let rate = self.store.sample_rate() as f64;
        let to = from + (seconds * rate).ceil() as u64;
        let edges = self.store.edges_in_range(channel, from, to, None).unwrap();
        edges.iter().map(|e| ((e.sample - from) as f64 / rate, e.level == 1)).collect()
    }

    /// Levels of `data` at the first `n` edges of `clock` to `level`, from sample `from` on.
    fn clocked(&self, clock: usize, level: u8, data: usize, from: u64, n: usize) -> Vec<u8> {
        let edges = self.store.edges_in_range(clock, from.saturating_sub(1), u64::MAX, Some(4 * n + 4)).unwrap();
        let at: Vec<u64> = edges.iter().filter(|e| e.level == level && e.sample >= from).map(|e| e.sample).collect();
        at[..n].iter().map(|&s| self.store.sample_at(data, s).unwrap()).collect()
    }
}

fn int(v: &Value) -> u64 {
    v.as_u64().unwrap_or_else(|| panic!("{v} is not a number"))
}

fn traffic_edges(t: &Traffic, line: usize, from: f64) -> Vec<(f64, bool)> {
    let pattern = t.timeline.clone().finish();
    let edges = pattern.toggles(line).into_iter().filter(|e| e.at as f64 + 2.0 >= from);
    edges.map(|e| ((e.at as f64 - from) / CLOCK_HZ, e.level)).collect()
}

/// Same as `Golden::clocked`, on encoded traffic.
fn traffic_clocked(t: &Traffic, clock: usize, level: bool, data: usize, from: f64, n: usize) -> Vec<u8> {
    let pattern = t.timeline.clone().finish();
    let clock_edges = pattern.toggles(clock);
    let at = clock_edges.iter().filter(|e| e.level == level && e.at as f64 + 2.0 >= from).take(n);
    let toggles = pattern.toggles(data);
    let first = pattern.first_mask() >> data & 1 == 1;
    at.map(|c| u8::from(toggles.iter().take_while(|t| t.at <= c.at).last().map_or(first, |t| t.level))).collect()
}

/// Every edge of `want` is in `got`, at most `slack` seconds away.
fn assert_same_edges(want: &[(f64, bool)], got: &[(f64, bool)], slack: f64, what: &str) {
    assert!(got.len() >= want.len(), "{what}: {} edges recorded, {} encoded", got.len(), want.len());
    for (i, (w, g)) in want.iter().zip(got).enumerate() {
        assert!(
            w.1 == g.1 && (w.0 - g.0).abs() <= slack,
            "{what}: edge {i} is at {:.2} us in the encoder, {:.2} us in the recording", w.0 * 1e6, g.0 * 1e6
        );
    }
}

#[test]
fn can_and_can_fd_frames_match_real_controllers() {
    let mut frames = 0;
    for name in [
        "can_mcp2515_125k_std_id222_5bytes", "can_mcp2515_125k_ext_id11223344_7bytes",
        "can_mcp2515_125k_bus_load_25percent", "can_fd_std_without_brs_8", "can_fd_std_brs_8",
        "can_fd_std_without_brs_64", "can_fd_std_brs_64", "can_fd_ext_without_brs_8", "can_fd_ext_brs_8",
        "can_fd_ext_without_brs_64", "can_fd_ext_brs_64",
    ] {
        let g = Golden::load(name);
        let bitrate = g.option("bitrate").unwrap();
        for e in g.events("frame") {
            let fd = e["fd"].as_bool().unwrap().then(|| can::Fd {
                brs: e["brs"].as_bool().unwrap(),
                esi: e["esi"].as_bool().unwrap(),
            });
            let frame = can::Frame {
                id: int(&e["id"]) as u32,
                extended: e["ext"].as_bool().unwrap(),
                remote: e["rtr"].as_bool().unwrap(),
                fd,
                data: e["data"].as_array().unwrap().iter().map(|b| int(b) as u8).collect(),
                fault: can::Fault::None,
            };
            let cfg = can::Config { bitrate, data_bitrate: 2_000_000.0, sample_point: 0.8, data_sample_point: 0.8 };
            let t = can::encode(&cfg, std::slice::from_ref(&frame));
            // Compare up to the ACK slot, which another node drives with its own delay.
            let wire = can::wire_bits(&frame);
            let mut want = traffic_edges(&t, 0, t.expected[0].start);
            let crc_end = if wire.fast.is_some() { f64::MAX } else { wire.crc_end as f64 / bitrate - 1e-9 };
            want.retain(|e| e.0 < crc_end);
            if wire.fast.is_some() {
                want.truncate(want.len() - 2);
            }
            let start = int(&e["s"]);
            let got = g.edges(g.channel("rx"), start, (int(&e["e"]) - start) as f64 / g.store.sample_rate() as f64);
            let slack = if wire.fast.is_some() { 0.45 / 2e6 } else { 0.4 / bitrate };
            assert_same_edges(&want, &got, slack, &format!("{name} at {start}"));
            frames += 1;
        }
    }
    assert!(frames >= 20, "{frames}");
}

#[test]
fn uart_frames_match_a_real_uart() {
    for (name, parity, data_bits) in [
        ("uart_hello_world_8n1_115200", uart::Parity::None, 8),
        ("uart_hello_world_7o1_115200", uart::Parity::Odd, 7),
        ("uart_count_19200_9n1", uart::Parity::None, 9),
    ] {
        let g = Golden::load(name);
        let cfg = uart::Config { data_bits, parity, ..uart::Config::new(g.option("baud").unwrap()) };
        let bits = 2.0 + f64::from(data_bits) + f64::from(u8::from(parity != uart::Parity::None));
        for e in g.events("data") {
            let t = uart::encode(&cfg, &[uart::Item::Data(int(&e["v"]) as u16)]);
            let want = traffic_edges(&t, 0, t.expected[0].start);
            let mut got = g.edges(g.channel("rx"), int(&e["s"]).saturating_sub(1), (bits - 0.5) / cfg.baud);
            // The recording may begin just before the start bit.
            if let Some(first) = got.first().copied() {
                got.iter_mut().for_each(|g| g.0 -= first.0);
            }
            assert_same_edges(&want, &got, 0.35 / cfg.baud, &format!("{name} at {}", e["s"]));
        }
    }
}

#[test]
fn swd_transfers_match_real_debug_probes() {
    let mut transfers = [0; 2];
    for name in ["swd_stlink_init_write_0xabbabeeb", "swd_ftdi_init_write_0xabbabeeb"] {
        let g = Golden::load(name);
        let (clk, dio) = (g.channel("swclk"), g.channel("swdio"));
        for e in g.events("transaction").into_iter().filter(|e| e["ack"] == "OK" && !e["data"].is_null()) {
            let read = e["dir"] == "read";
            let t = swd::encode(1e6, &[swd::Op::Transfer {
                ap: e["port"] == "AP",
                read,
                address: int(&e["addr"]) as u8,
                ack: swd::Ack::Ok,
                value: int(&e["data"]) as u32,
                bad_parity: false,
            }]);
            let (start, at) = (t.expected[0].start, int(&e["s"]));
            let what = format!("{name} at {at}");
            // The request is sampled on rising edges; what the target drives, on falling ones.
            assert_eq!(traffic_clocked(&t, 0, true, 1, start, 8), g.clocked(clk, 1, dio, at, 8), "{what}: request");
            let reply = 8 + if read { 3 + 33 } else { 3 };
            assert_eq!(
                traffic_clocked(&t, 0, false, 1, start, reply)[8..],
                g.clocked(clk, 0, dio, at, reply)[8..],
                "{what}: reply"
            );
            if !read {
                let all = 8 + 1 + 3 + 1 + 33;
                assert_eq!(
                    traffic_clocked(&t, 0, true, 1, start, all)[13..],
                    g.clocked(clk, 1, dio, at, all)[13..],
                    "{what}: data"
                );
            }
            transfers[usize::from(read)] += 1;
        }
    }
    assert!(transfers[0] > 10 && transfers[1] > 10, "{transfers:?}");
}

#[test]
fn i2c_and_spi_bits_match_real_devices() {
    let g = Golden::load("i2c_wii_nunchuk_init");
    let start = int(&g.events("start")[0]["s"]);
    let mut ops = vec![i2c::Op::Start];
    for e in g.events("address") {
        ops.push(i2c::Op::Address { address: int(&e["addr"]) as u8, read: e["rw"] == "read", ack: e["ack"] == true });
    }
    for e in g.events("data") {
        ops.push(i2c::Op::Data { value: int(&e["v"]) as u8, ack: e["ack"] == true });
    }
    ops.push(i2c::Op::Stop);
    let t = i2c::encode(100e3, &ops);
    // Three bytes with their ACK bits, and the clock pulse of the STOP.
    let (scl, sda) = (g.channel("scl"), g.channel("sda"));
    assert_eq!(traffic_clocked(&t, 0, true, 1, t.expected[0].start, 28), g.clocked(scl, 1, sda, start, 28));

    let g = Golden::load("spi_atmega32_mode0");
    for e in g.events("word") {
        let words = vec![(int(&e["mosi"]) as u32, 0)];
        let t = spi::encode(&spi::Config::new(1e6, 0), &[spi::Transaction { words, extra_bits: 0 }]);
        let (clk, mosi) = (g.channel("clk"), g.channel("mosi"));
        assert_eq!(traffic_clocked(&t, 0, true, 1, 0.0, 8), g.clocked(clk, 1, mosi, int(&e["s"]), 8), "at {}", e["s"]);
    }
}

#[test]
fn onewire_slots_match_a_real_bus() {
    let g = Golden::load("onewire_owfs_ds18b20");
    let dq = g.channel("owr");
    // How long the line is low in each slot: a 1 is released within 15 us, a 0 is not.
    let ones = |edges: &[(f64, bool)]| -> Vec<bool> {
        edges.windows(2).filter(|w| !w[0].1).map(|w| w[1].0 - w[0].0 < 15e-6).collect()
    };
    for e in g.events("byte") {
        let t = onewire::encode(false, &[onewire::Op::Byte(int(&e["v"]) as u8)]);
        let start = int(&e["s"]);
        let seconds = (int(&e["last"]) - start) as f64 / g.store.sample_rate() as f64 + 100e-6;
        let got = ones(&g.edges(dq, start, seconds));
        assert_eq!(ones(&traffic_edges(&t, 0, 0.0))[..8], got[..8], "at {start}");
    }
    let reset = g.events("reset")[0];
    let low = (int(&reset["reset_e"]) - int(&reset["s"])) as f64 / g.store.sample_rate() as f64;
    let t = onewire::encode(false, &[onewire::Op::Reset { presence: true }]);
    let edges = traffic_edges(&t, 0, 0.0);
    assert!((edges[1].0 - edges[0].0 - low).abs() < 60e-6, "real reset pulse: {low}");
}

#[test]
fn i2s_words_match_a_real_source() {
    let g = Golden::load("i2s_2ch_32bit_8khz");
    let (sck, ws, sd) = (g.channel("sck"), g.channel("ws"), g.channel("sd"));
    let (left, right) = (g.events("left"), g.events("right"));
    let cfg = i2s::Config { bit_clock_hz: 512e3, format: i2s::Format::Philips, word_size: 32, slot_bits: 32, left_high: false };
    for (l, r) in left.iter().zip(&right).take(100) {
        assert!(int(&l["s"]) < int(&r["s"]));
        let t = i2s::encode(&cfg, &[(int(&l["v"]) as u32, int(&r["v"]) as u32)]);
        let from = t.expected[0].start + 2.0;
        // 31 bits of the left word are clocked with WS low; WS changes with the last one.
        let at = int(&l["s"]) + 1;
        assert_eq!(traffic_clocked(&t, 0, true, 2, from, 64), g.clocked(sck, 1, sd, at, 64), "data at {at}");
        assert_eq!(traffic_clocked(&t, 0, true, 1, from, 64), g.clocked(sck, 1, ws, at, 64), "WS at {at}");
    }
}
