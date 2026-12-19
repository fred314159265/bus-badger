//! Behavioral Cypress FX2LP / `fx2lafw` hardware simulator and end-to-end
//! unit test suite (including simulated USB capture -> native Rust protocol decoding).

use crate::fx2lafw::profiles::{lookup_profile, FX2_16CH_RATES, FX2_8CH_RATES};
use crate::fx2lafw::protocol::{
    encode_sample_rate, parse_intel_hex, CmdStartAcquisition, Fx2CapturePlan, CMD_FIRMWARE_UPLOAD,
    CMD_GET_FW_VERSION, CMD_GET_REVID_VERSION, CMD_START, FX2_CPUCS_ADDR,
};
use crate::fx2lafw::usb::{Fx2BulkEvent, Fx2Controller, Fx2Transport};
use async_trait::async_trait;
use bus_badger_decoders::{default_registry as default_decoder_registry, DecodeRequest};
use bus_badger_driver_api::{CaptureConfig, CaptureMode, DriverError, Result};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
struct SimFx2State {
    firmware_running: bool,
    fw_version: (u8, u8),
    revid: u8,
    cpucs_history: Vec<u8>,
    ram_writes: Vec<(u16, Vec<u8>)>,
    start_cmd: Option<CmdStartAcquisition>,
    bulk_in_pending_at_start: usize,
    pending_lens: VecDeque<usize>,
    bulk_in_script: VecDeque<Fx2BulkEvent>,
    cancelled: bool,
}

impl Default for SimFx2State {
    fn default() -> Self {
        Self {
            firmware_running: true,
            fw_version: (0, 2),
            revid: 1,
            cpucs_history: Vec::new(),
            ram_writes: Vec::new(),
            start_cmd: None,
            bulk_in_pending_at_start: 0,
            pending_lens: VecDeque::new(),
            bulk_in_script: VecDeque::new(),
            cancelled: false,
        }
    }
}

#[derive(Clone)]
struct SimFx2Transport {
    state: Arc<Mutex<SimFx2State>>,
}

impl SimFx2Transport {
    fn new(state: SimFx2State) -> Self {
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }
}

#[async_trait]
impl Fx2Transport for SimFx2Transport {
    async fn control_out(&self, request: u8, value: u16, _index: u16, data: &[u8]) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        match request {
            CMD_FIRMWARE_UPLOAD => {
                if value == FX2_CPUCS_ADDR && data.len() == 1 {
                    st.cpucs_history.push(data[0]);
                    if data[0] == 0x01 {
                        st.firmware_running = false;
                    } else if data[0] == 0x00 && !st.ram_writes.is_empty() {
                        st.firmware_running = true;
                    }
                } else {
                    st.ram_writes.push((value, data.to_vec()));
                }
                Ok(())
            }
            CMD_START => {
                if !st.firmware_running {
                    return Err(DriverError::Hardware(
                        "FX2LP STALL: fx2lafw firmware not loaded".into(),
                    ));
                }
                if data.len() != 3 {
                    return Err(DriverError::Hardware("CMD_START must be 3 bytes".into()));
                }
                st.start_cmd = Some(CmdStartAcquisition {
                    flags: data[0],
                    sample_delay_h: data[1],
                    sample_delay_l: data[2],
                });
                st.bulk_in_pending_at_start = st.pending_lens.len();
                Ok(())
            }
            other => Err(DriverError::Hardware(format!(
                "unexpected FX2 control OUT 0x{other:02X}"
            ))),
        }
    }

    async fn control_in(
        &self,
        request: u8,
        _value: u16,
        _index: u16,
        _length: u16,
    ) -> Result<Vec<u8>> {
        let st = self.state.lock().unwrap();
        if !st.firmware_running {
            return Err(DriverError::Hardware(
                "FX2LP STALL: device has unprogrammed RAM".into(),
            ));
        }
        match request {
            CMD_GET_FW_VERSION => Ok(vec![st.fw_version.0, st.fw_version.1]),
            CMD_GET_REVID_VERSION => Ok(vec![st.revid]),
            other => Err(DriverError::Hardware(format!(
                "unexpected FX2 control IN 0x{other:02X}"
            ))),
        }
    }

    fn submit_bulk_in(&mut self, len: usize) {
        self.state.lock().unwrap().pending_lens.push_back(len);
    }

    fn pending_bulk_in(&self) -> usize {
        self.state.lock().unwrap().pending_lens.len()
    }

    async fn next_bulk_in(&mut self, _timeout: Duration) -> Fx2BulkEvent {
        let mut st = self.state.lock().unwrap();
        let _ = st.pending_lens.pop_front();
        st.bulk_in_script
            .pop_front()
            .unwrap_or(Fx2BulkEvent::Timeout)
    }

    fn cancel_all_bulk_in(&mut self) {
        let mut st = self.state.lock().unwrap();
        st.cancelled = true;
        st.pending_lens.clear();
    }

    async fn sleep(&self, _dur: Duration) {}
}

/// Build an Intel HEX record line with valid two's-complement checksum.
fn make_ihex_record(addr: u16, rec_type: u8, data: &[u8]) -> String {
    let mut bytes = Vec::with_capacity(data.len() + 5);
    bytes.push(data.len() as u8);
    bytes.push((addr >> 8) as u8);
    bytes.push((addr & 0xFF) as u8);
    bytes.push(rec_type);
    bytes.extend_from_slice(data);
    let sum: u8 = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    let cksum = (!sum).wrapping_add(1);
    bytes.push(cksum);
    let mut s = String::from(":");
    for b in bytes {
        s.push_str(&format!("{b:02X}"));
    }
    s
}

#[test]
fn sample_rate_encoding_covers_all_standard_8ch_and_16ch_rates() {
    for &rate in FX2_8CH_RATES {
        let cmd = encode_sample_rate(rate, false).unwrap();
        assert!(!cmd.is_wide_16ch());
        assert_eq!(cmd.decoded_sample_rate_hz(), rate);
    }
    for &rate in FX2_16CH_RATES {
        let cmd = encode_sample_rate(rate, true).unwrap();
        assert!(cmd.is_wide_16ch());
        assert_eq!(cmd.decoded_sample_rate_hz(), rate);
    }

    // 25 kHz requires 30 MHz IFCLK (48M / 25k = 1920 works too; 20 kHz = 30M/20k = 1500 <= 2047 since 48M/20k = 2400 > 2047)
    let cmd_20k = encode_sample_rate(20_000, false).unwrap();
    assert!(!cmd_20k.uses_48mhz_clock());
    assert_eq!(cmd_20k.decoded_sample_rate_hz(), 20_000);

    // 24 MHz uses 48 MHz IFCLK with delay = 1
    let cmd_24m = encode_sample_rate(24_000_000, false).unwrap();
    assert!(cmd_24m.uses_48mhz_clock());
    assert_eq!(cmd_24m.sample_delay_h, 0);
    assert_eq!(cmd_24m.sample_delay_l, 1);

    // Non-divisor rate rejected
    assert!(encode_sample_rate(7_000_000, false).is_err());
    assert!(encode_sample_rate(0, false).is_err());
}

#[test]
fn intel_hex_parser_merges_contiguous_segments_and_catches_errors() {
    let hex = format!(
        "{}\n{}\n{}\n{}\n",
        make_ihex_record(0x0000, 0x00, &[0x02, 0x01, 0x00, 0xAA]),
        make_ihex_record(0x0004, 0x00, &[0xBB, 0xCC]),
        make_ihex_record(0x0100, 0x00, &[0xDE, 0xAD]),
        make_ihex_record(0x0000, 0x01, &[]),
    );
    let segs = parse_intel_hex(&hex).unwrap();
    assert_eq!(segs.len(), 2);
    assert_eq!(segs[0].address, 0x0000);
    assert_eq!(segs[0].data, vec![0x02, 0x01, 0x00, 0xAA, 0xBB, 0xCC]);
    assert_eq!(segs[1].address, 0x0100);
    assert_eq!(segs[1].data, vec![0xDE, 0xAD]);

    // Checksum corruption rejected
    let bad = ":02000000123400\n:00000001FF\n";
    assert!(parse_intel_hex(bad).is_err());

    // Missing EOF rejected
    let no_eof = make_ihex_record(0x0000, 0x00, &[0x01, 0x02]);
    assert!(parse_intel_hex(&no_eof).is_err());
}

#[tokio::test]
async fn sim_unprogrammed_fx2lp_uploads_firmware_and_verifies_version() {
    let profile = lookup_profile(0x0925, 0x3881).unwrap();
    let transport = SimFx2Transport::new(SimFx2State {
        firmware_running: false,
        fw_version: (0, 2),
        revid: 3,
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, transport.clone());

    // Before upload, verify_firmware fails because RAM is unprogrammed.
    assert!(ctrl.verify_firmware().await.is_err());

    let hex = format!(
        "{}\n{}\n",
        make_ihex_record(0x0000, 0x00, &[0x02, 0x00, 0x80, 0xFF]),
        make_ihex_record(0x0000, 0x01, &[]),
    );
    let uploaded = ctrl.upload_intel_hex_str(&hex).await.unwrap();
    assert_eq!(uploaded, 4);

    let (maj, min) = ctrl.verify_firmware().await.unwrap();
    assert_eq!((maj, min), (0, 2));
    assert_eq!(ctrl.revid_version(), Some(3));

    let st = transport.state.lock().unwrap();
    assert_eq!(st.cpucs_history, vec![0x01, 0x00]);
    assert_eq!(st.ram_writes, vec![(0x0000, vec![0x02, 0x00, 0x80, 0xFF])]);
}

#[tokio::test]
async fn sim_16ch_wide_capture_handles_split_usb_packets_and_truncates_exact_count() {
    let profile = lookup_profile(0x0925, 0x3882).unwrap();
    let cfg = CaptureConfig {
        sample_rate: 12_000_000,
        sample_count: 130,
        mode: CaptureMode::Stream,
        enabled_channels: vec![0, 9, 15],
        ..Default::default()
    };
    let plan = Fx2CapturePlan::build(profile, &cfg).unwrap();
    assert!(plan.wide_16ch);
    assert_eq!(plan.num_channels, 16);

    // Build 140 16-bit LE samples (more than 130 to test exact truncation)
    let mut raw = Vec::with_capacity(140 * 2);
    for s in 0u16..140 {
        let mut word = 0u16;
        if s % 2 == 1 {
            word |= 1 << 0; // D0 alternates
        }
        if s % 4 == 0 {
            word |= 1 << 9; // D9 every 4th
        }
        if s >= 70 {
            word |= 1 << 15; // D15 high from sample 70 onward
        }
        raw.extend_from_slice(&word.to_le_bytes());
    }

    // Intentionally split on an ODD byte boundary (101 bytes + remainder) to test odd_byte carry!
    let mut script = VecDeque::new();
    script.push_back(Fx2BulkEvent::Data(raw[..101].to_vec()));
    script.push_back(Fx2BulkEvent::Data(raw[101..].to_vec()));

    let transport = SimFx2Transport::new(SimFx2State {
        bulk_in_script: script,
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, transport.clone());
    let store = ctrl.run_capture(&plan).await.unwrap();

    assert_eq!(store.sample_count(), 130);
    assert_eq!(store.num_channels(), 16);
    assert_eq!(store.sample_rate(), 12_000_000);

    for s in 0u64..130 {
        assert_eq!(store.sample_at(0, s).unwrap(), (s % 2) as u8);
        assert_eq!(store.sample_at(9, s).unwrap(), u8::from(s % 4 == 0));
        assert_eq!(store.sample_at(15, s).unwrap(), u8::from(s >= 70));
        assert_eq!(store.sample_at(3, s).unwrap(), 0);
    }

    let st = transport.state.lock().unwrap();
    assert!(st.cancelled);
    assert!(st.bulk_in_pending_at_start >= 1);
    assert!(st.start_cmd.unwrap().is_wide_16ch());
}

#[tokio::test]
async fn sim_8ch_usb_stream_decodes_real_uart_and_i2c_end_to_end() {
    let profile = lookup_profile(0x1D50, 0x608C).unwrap();
    let sample_rate = 1_000_000u64; // 1 MHz
    let total_samples = 2_000usize;

    // Synthesize 8-bit interleaved samples:
    // - D0 (bit 0): UART 115200 8N1 transmitting "FX2!"
    // - D5 (bit 5) = SCL, D6 (bit 6) = SDA: I2C write to 0x48 with byte 0xA5
    let mut samples = vec![(1u8 << 0) | (1u8 << 5) | (1u8 << 6); total_samples];

    // Emit UART "FX2!" on D0 starting at sample 50
    let bit_samples = sample_rate as f64 / 115_200.0;
    let mut t = 50.0f64;
    for &byte in b"FX2!" {
        // Start bit (0)
        let s0 = t.round() as usize;
        let s1 = (t + bit_samples).round() as usize;
        for sample in &mut samples[s0..s1] {
            *sample &= !(1 << 0);
        }
        t += bit_samples;
        // 8 data bits LSB first
        for bit in 0..8 {
            let level = (byte >> bit) & 1;
            let b0 = t.round() as usize;
            let b1 = (t + bit_samples).round() as usize;
            for sample in &mut samples[b0..b1] {
                if level == 1 {
                    *sample |= 1 << 0;
                } else {
                    *sample &= !(1 << 0);
                }
            }
            t += bit_samples;
        }
        // Stop bit (1) + 1 idle bit
        t += bit_samples * 2.0;
    }

    // Emit I2C START + addr 0x48 (write -> 0x90) + ACK + data 0xA5 + ACK + STOP on D5/D6
    let mut pos = 800usize;
    let set_i2c = |samples: &mut [u8], pos: &mut usize, scl: bool, sda: bool, len: usize| {
        for _ in 0..len {
            if scl {
                samples[*pos] |= 1 << 5;
            } else {
                samples[*pos] &= !(1 << 5);
            }
            if sda {
                samples[*pos] |= 1 << 6;
            } else {
                samples[*pos] &= !(1 << 6);
            }
            *pos += 1;
        }
    };
    // START: SDA falls while SCL high
    set_i2c(&mut samples, &mut pos, true, false, 6);
    set_i2c(&mut samples, &mut pos, false, false, 6);
    for &byte in &[0x90u8, 0xA5u8] {
        for bit in (0..8).rev() {
            let b = ((byte >> bit) & 1) != 0;
            set_i2c(&mut samples, &mut pos, false, b, 5);
            set_i2c(&mut samples, &mut pos, true, b, 5);
            set_i2c(&mut samples, &mut pos, false, b, 2);
        }
        // ACK (SDA low)
        set_i2c(&mut samples, &mut pos, false, false, 5);
        set_i2c(&mut samples, &mut pos, true, false, 5);
        set_i2c(&mut samples, &mut pos, false, false, 2);
    }
    // STOP: SDA rises while SCL high
    set_i2c(&mut samples, &mut pos, false, false, 5);
    set_i2c(&mut samples, &mut pos, true, false, 5);
    set_i2c(&mut samples, &mut pos, true, true, 10);

    // Stream over simulated Bulk IN in 512-byte USB 2.0 HS packets
    let mut script = VecDeque::new();
    for chunk in samples.chunks(512) {
        script.push_back(Fx2BulkEvent::Data(chunk.to_vec()));
    }

    let transport = SimFx2Transport::new(SimFx2State {
        bulk_in_script: script,
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, transport);
    let plan = Fx2CapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate,
            sample_count: total_samples as u64,
            mode: CaptureMode::Stream,
            ..Default::default()
        },
    )
    .unwrap();

    let store = ctrl.run_capture(&plan).await.unwrap();
    let decoders = default_decoder_registry();

    // Verify native Rust UART decode on D0
    let uart_frames = decoders
        .decode(
            "uart",
            &store,
            &DecodeRequest::new()
                .with_channel("rx", 0)
                .with_option("baud", serde_json::json!(115200)),
        )
        .unwrap();
    let decoded_uart: String = uart_frames
        .iter()
        .filter(|f| f.frame_type == "data")
        .filter_map(|f| f.fields.get("value").and_then(|v| v.as_u64()))
        .map(|b| b as u8 as char)
        .collect();
    assert_eq!(decoded_uart, "FX2!");

    // Verify native Rust I2C decode on D5/D6
    let i2c_frames = decoders
        .decode(
            "i2c",
            &store,
            &DecodeRequest::new()
                .with_channel("scl", 5)
                .with_channel("sda", 6),
        )
        .unwrap();
    let addr_frame = i2c_frames
        .iter()
        .find(|f| f.frame_type == "address")
        .expect("expected I2C address frame");
    assert_eq!(
        addr_frame.fields.get("address").and_then(|v| v.as_u64()),
        Some(0x48)
    );
    assert_eq!(
        addr_frame.fields.get("rw").and_then(|v| v.as_str()),
        Some("write")
    );
    let data_frame = i2c_frames
        .iter()
        .find(|f| f.frame_type == "data")
        .expect("expected I2C data frame");
    assert_eq!(
        data_frame.fields.get("value").and_then(|v| v.as_u64()),
        Some(0xA5)
    );
}

#[tokio::test]
async fn sim_rejects_invalid_configs_old_firmware_and_usb_errors() {
    let profile_8 = lookup_profile(0x0925, 0x3881).unwrap();

    // Buffer mode unsupported on FX2LP
    assert!(Fx2CapturePlan::build(
        profile_8,
        &CaptureConfig {
            mode: CaptureMode::Buffer,
            ..Default::default()
        }
    )
    .is_err());

    // RLE unsupported on FX2LP
    assert!(Fx2CapturePlan::build(
        profile_8,
        &CaptureConfig {
            rle_compression: true,
            ..Default::default()
        }
    )
    .is_err());

    // Channel D8 out of range on 8ch board
    assert!(Fx2CapturePlan::build(
        profile_8,
        &CaptureConfig {
            enabled_channels: vec![0, 8],
            ..Default::default()
        }
    )
    .is_err());

    // Incompatible firmware version 0.1 rejected
    let old_fw = SimFx2Transport::new(SimFx2State {
        fw_version: (0, 1),
        ..Default::default()
    });
    let mut ctrl_old = Fx2Controller::new(profile_8, old_fw);
    assert!(ctrl_old.verify_firmware().await.is_err());

    // USB Bulk IN error cleanly cancels pending transfers
    let mut err_script = VecDeque::new();
    err_script.push_back(Fx2BulkEvent::Error("EP 0x82 STALL".into()));
    let err_transport = SimFx2Transport::new(SimFx2State {
        bulk_in_script: err_script,
        ..Default::default()
    });
    let mut ctrl_err = Fx2Controller::new(profile_8, err_transport.clone());
    let plan = Fx2CapturePlan::build(
        profile_8,
        &CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 1000,
            options: BTreeMap::new(),
            ..Default::default()
        },
    )
    .unwrap();
    let res = ctrl_err.run_capture(&plan).await;
    assert!(res.is_err());
    assert!(err_transport.state.lock().unwrap().cancelled);
}
