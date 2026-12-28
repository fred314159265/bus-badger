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
    fail_ram_write_at_addr: Option<u16>,
    start_cmd: Option<CmdStartAcquisition>,
    bulk_in_pending_at_start: usize,
    pending_lens: VecDeque<usize>,
    bulk_in_script: VecDeque<Fx2BulkEvent>,
    cancelled: bool,
    /// Model real FX2 behaviour: once uploaded firmware starts, the device drops off the
    /// bus and re-enumerates, so this handle goes stale (default `false` keeps the simple
    /// "same handle keeps working" model the older tests rely on).
    reenumerates_on_firmware_start: bool,
    /// Set once the device behind this handle has gone away.
    stale: bool,
}

impl Default for SimFx2State {
    fn default() -> Self {
        Self {
            firmware_running: true,
            fw_version: (0, 2),
            revid: 1,
            cpucs_history: Vec::new(),
            ram_writes: Vec::new(),
            fail_ram_write_at_addr: None,
            start_cmd: None,
            bulk_in_pending_at_start: 0,
            pending_lens: VecDeque::new(),
            bulk_in_script: VecDeque::new(),
            cancelled: false,
            reenumerates_on_firmware_start: false,
            stale: false,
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
        if st.stale {
            return Err(DriverError::Hardware(
                "control OUT failed: device disconnected".into(),
            ));
        }
        match request {
            CMD_FIRMWARE_UPLOAD => {
                if value == FX2_CPUCS_ADDR && data.len() == 1 {
                    st.cpucs_history.push(data[0]);
                    if data[0] == 0x01 {
                        st.firmware_running = false;
                    } else if data[0] == 0x00 && !st.ram_writes.is_empty() {
                        if st.reenumerates_on_firmware_start {
                            st.stale = true;
                        } else {
                            st.firmware_running = true;
                        }
                    }
                } else {
                    if st.fail_ram_write_at_addr == Some(value) {
                        return Err(DriverError::Hardware(format!(
                            "simulated RAM write failure at 0x{value:04X}"
                        )));
                    }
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
        if st.stale {
            return Err(DriverError::Hardware(
                "control IN failed: device disconnected".into(),
            ));
        }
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

    // Both 25 kHz and 20 kHz must use 30 MHz IFCLK because 48 MHz exceeds the 6-state GPIF max delay (1535).
    for &rate in FX2_8CH_RATES {
        let cmd = encode_sample_rate(rate, false).unwrap();
        assert!(
            cmd.sample_delay_h <= 5,
            "rate {rate} Hz produced sample_delay_h={} > 5 (exceeds FX2LP GPIF 6-state limit)",
            cmd.sample_delay_h
        );
    }
    let cmd_25k = encode_sample_rate(25_000, false).unwrap();
    assert!(!cmd_25k.uses_48mhz_clock());
    assert_eq!(cmd_25k.sample_delay_h, 4);
    assert_eq!(cmd_25k.decoded_sample_rate_hz(), 25_000);

    let cmd_20k = encode_sample_rate(20_000, false).unwrap();
    assert!(!cmd_20k.uses_48mhz_clock());
    assert_eq!(cmd_20k.sample_delay_h, 5);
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
async fn sim_unprogrammed_fx2lp_uploads_raw_binary_sigrok_fw_in_4k_chunks() {
    let profile = lookup_profile(0x0925, 0x3881).unwrap();
    let transport = SimFx2Transport::new(SimFx2State {
        firmware_running: false,
        fw_version: (0, 2),
        revid: 1,
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, transport.clone());

    // Official sigrok `fx2lafw-saleae-logic.fw` is an 8120-byte raw 8051 binary starting at 0x0000.
    let mut raw_fw = vec![0x5Au8; 8120];
    raw_fw[0..4].copy_from_slice(&[0x02, 0x01, 0xB9, 0x32]);

    let uploaded = ctrl.upload_firmware_bytes(&raw_fw).await.unwrap();
    assert_eq!(uploaded, 8120);

    let (maj, min) = ctrl.verify_firmware().await.unwrap();
    assert_eq!((maj, min), (0, 2));

    let st = transport.state.lock().unwrap();
    assert_eq!(st.cpucs_history, vec![0x01, 0x00]);
    assert_eq!(st.ram_writes.len(), 2);
    assert_eq!(st.ram_writes[0].0, 0x0000);
    assert_eq!(st.ram_writes[0].1.len(), 4096);
    assert_eq!(&st.ram_writes[0].1[0..4], &[0x02, 0x01, 0xB9, 0x32]);
    assert_eq!(st.ram_writes[1].0, 0x1000);
    assert_eq!(st.ram_writes[1].1.len(), 4024);
}

#[tokio::test]
async fn sim_failed_firmware_upload_releases_cpucs_reset() {
    let profile = lookup_profile(0x0925, 0x3881).unwrap();
    let transport = SimFx2Transport::new(SimFx2State {
        firmware_running: false,
        fail_ram_write_at_addr: Some(0x1000),
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, transport.clone());

    let raw_fw = vec![0x5Au8; 8120];
    let err = ctrl.upload_firmware_bytes(&raw_fw).await.unwrap_err();
    assert!(err.to_string().contains("0x1000"));

    // Must have written CPUCS=0x01 (hold reset) AND best-effort CPUCS=0x00 (release reset)
    let st = transport.state.lock().unwrap();
    assert_eq!(st.cpucs_history, vec![0x01, 0x00]);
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
        if s.is_multiple_of(4) {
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
        assert_eq!(store.sample_at(9, s).unwrap(), u8::from(s.is_multiple_of(4)));
        assert_eq!(store.sample_at(15, s).unwrap(), u8::from(s >= 70));
        assert_eq!(store.sample_at(3, s).unwrap(), 0);
    }

    let st = transport.state.lock().unwrap();
    assert!(st.cancelled);
    // CMD_START must be issued BEFORE Bulk IN URBs are submitted so fx2lafw prepares the new
    // sample rate and triggers `gpif_acquisition_start()` cleanly on the first EP2 IBN token.
    assert_eq!(st.bulk_in_pending_at_start, 0);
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

#[tokio::test]
async fn sim_software_trigger_captures_pre_trigger_ring_and_edges() {
    use bus_badger_core::{TriggerCondition, TriggerSpec, TriggerStage};

    let profile = lookup_profile(0x0925, 0x3881).unwrap();
    // 500 samples of 0x00, then rising edge on D0 (0x01) at index 500, followed by 500 samples of 0x03.
    let mut raw = vec![0x00u8; 500];
    raw.push(0x01);
    raw.extend_from_slice(&vec![0x03u8; 500]);

    let mut script = VecDeque::new();
    for chunk in raw.chunks(256) {
        script.push_back(Fx2BulkEvent::Data(chunk.to_vec()));
    }

    let mut conds = BTreeMap::new();
    conds.insert(0usize, TriggerCondition::Rising);
    let cfg = CaptureConfig {
        sample_rate: 1_000_000,
        sample_count: 200,
        mode: CaptureMode::Stream,
        trigger: Some(TriggerSpec {
            stages: vec![TriggerStage {
                conditions: conds,
                repeat_count: 1,
            }],
            pre_trigger_ratio: 0.25, // 50 pre-trigger samples
        }),
        ..Default::default()
    };
    let plan = Fx2CapturePlan::build(profile, &cfg).unwrap();
    let transport = SimFx2Transport::new(SimFx2State {
        bulk_in_script: script,
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, transport);
    let store = ctrl.run_capture(&plan).await.unwrap();

    assert_eq!(store.sample_count(), 200);
    assert_eq!(store.trigger_sample(), Some(50));
    // Pre-trigger samples 0..50 must be 0 on D0; sample 50 is the rising edge (1 on D0, 0 on D1); 51..200 are 1 on D0 & D1.
    assert_eq!(store.sample_at(0, 49).unwrap(), 0);
    assert_eq!(store.sample_at(0, 50).unwrap(), 1);
    assert_eq!(store.sample_at(1, 50).unwrap(), 0);
    assert_eq!(store.sample_at(1, 51).unwrap(), 1);
}

#[tokio::test]
#[ignore = "requires physical FX2LP / fx2lafw USB hardware connected"]
async fn real_hardware_fx2lafw_live_contention_cancel_and_triggers() {
    use crate::fx2lafw::Fx2LafwDriver;
    use bus_badger_core::{CaptureStore, TriggerCondition, TriggerSpec, TriggerStage};
    use bus_badger_driver_api::LogicDriver;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, RwLock};
    use std::time::{Duration, Instant};

    let drv = Fx2LafwDriver;
    let devices = drv.scan().await.unwrap();
    assert!(!devices.is_empty(), "expected connected FX2LP/fx2lafw hardware");
    let dev_id = devices[0].id.clone();
    println!("Testing real FX2LP hardware: {} ({})", devices[0].model, dev_id);

    // 1. Live streaming at max 24 MHz (24 MB/s) for 3 seconds (72M Sa) under heavy GUI read contention!
    {
        let mut dev = drv.open(&dev_id).await.unwrap();
        let live_store = Arc::new(RwLock::new(
            CaptureStore::with_default_channels(24_000_000, 8).unwrap(),
        ));
        let cancel = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::new(AtomicBool::new(false));

        let reader_store = Arc::clone(&live_store);
        let reader_flag = Arc::clone(&reader_stop);
        let reader = std::thread::spawn(move || {
            let mut queries = 0usize;
            let mut max_query_us = 0u128;
            while !reader_flag.load(Ordering::Relaxed) {
                let t0 = Instant::now();
                {
                    let guard = reader_store.read().unwrap();
                    let n = guard.sample_count();
                    if n > 0 {
                        for ch in 0..guard.num_channels() {
                            let _ = guard.query_bins_readonly(ch, 0, n, 1800);
                        }
                    }
                }
                let dt = t0.elapsed().as_micros();
                if dt > max_query_us {
                    max_query_us = dt;
                }
                queries += 1;
                std::thread::sleep(Duration::from_millis(40));
            }
            (queries, max_query_us)
        });

        let cfg = CaptureConfig {
            sample_rate: 24_000_000,
            sample_count: 72_000_000,
            mode: CaptureMode::Stream,
            ..Default::default()
        };
        let store = dev
            .capture_streaming(&cfg, Some(live_store), cancel, None)
            .await
            .expect("24 MHz 3s live capture under GUI contention must succeed even in debug build");
        reader_stop.store(true, Ordering::Relaxed);
        let (queries, max_us) = reader.join().unwrap();
        println!(
            "PASS FX2 live contention (24MHz x 3s): {} Sa, {} GUI batch queries, max 8ch query = {:.2} ms",
            store.sample_count(),
            queries,
            max_us as f64 / 1000.0
        );
        assert_eq!(store.sample_count(), 72_000_000);
    }

    // 2. 25 kHz (30 MHz IFCLK, delay_h=4) & 20 kHz (30 MHz IFCLK, delay_h=5) verified on hardware!
    {
        let mut dev = drv.open(&dev_id).await.unwrap();
        for &(rate, samples) in &[(20_000u64, 4_000u64), (25_000u64, 5_000u64)] {
            let store = dev
                .capture(&CaptureConfig {
                    sample_rate: rate,
                    sample_count: samples,
                    mode: CaptureMode::Stream,
                    ..Default::default()
                })
                .await
                .unwrap_or_else(|e| panic!("rate {rate} Hz failed: {e}"));
            assert_eq!(store.sample_count(), samples);
            println!("PASS FX2 low rate: {rate} Hz -> {} Sa", store.sample_count());
        }
    }

    // 3. Mid-stream cancel at 300ms + immediate recovery capture!
    {
        let mut dev = drv.open(&dev_id).await.unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel_bg.store(true, Ordering::Relaxed);
        });
        let partial = dev
            .capture_streaming(
                &CaptureConfig {
                    sample_rate: 12_000_000,
                    sample_count: 60_000_000,
                    mode: CaptureMode::Stream,
                    ..Default::default()
                },
                None,
                cancel,
                None,
            )
            .await
            .expect("mid-stream FX2 cancel should keep partial samples");
        println!("PASS FX2 mid-stream cancel: kept {} partial samples", partial.sample_count());
        assert!(partial.sample_count() > 0 && partial.sample_count() < 60_000_000);

        // Immediately start another full capture on the same handle!
        let next = dev
            .capture(&CaptureConfig {
                sample_rate: 24_000_000,
                sample_count: 2_400_000,
                mode: CaptureMode::Stream,
                ..Default::default()
            })
            .await
            .expect("immediate recovery after FX2 cancel must succeed");
        assert_eq!(next.sample_count(), 2_400_000);
        println!("PASS FX2 post-cancel recovery: {} Sa @ 24 MHz", next.sample_count());
    }

    // 4. Software trigger timeout + immediate recovery!
    {
        let mut dev = drv.open(&dev_id).await.unwrap();
        let mut conds = BTreeMap::new();
        // Impossible simultaneous condition (all 8 channels rising at exact same sample on idle inputs)
        for ch in 0..8 {
            conds.insert(ch, TriggerCondition::Rising);
        }
        let mut options = BTreeMap::new();
        options.insert("trigger_timeout_ms".into(), serde_json::json!(1000));
        let err = dev
            .capture(&CaptureConfig {
                sample_rate: 1_000_000,
                sample_count: 50_000,
                mode: CaptureMode::Stream,
                trigger: Some(TriggerSpec {
                    stages: vec![TriggerStage {
                        conditions: conds,
                        repeat_count: 1,
                    }],
                    pre_trigger_ratio: 0.1,
                }),
                options,
                ..Default::default()
            })
            .await
            .expect_err("impossible software trigger should time out cleanly");
        assert!(err.to_string().contains("timed out"));
        println!("PASS FX2 software trigger timeout: {err}");

        // Immediate recovery after trigger timeout
        let ok = dev
            .capture(&CaptureConfig {
                sample_rate: 8_000_000,
                sample_count: 800_000,
                mode: CaptureMode::Stream,
                ..Default::default()
            })
            .await
            .expect("recovery after software trigger timeout must succeed");
        assert_eq!(ok.sample_count(), 800_000);
        println!("PASS FX2 post-trigger-timeout recovery: {} Sa", ok.sample_count());
    }
}

#[tokio::test]
async fn sim_continuous_mode_memory_limit_cancel_and_soft_trigger() {
    use bus_badger_core::{TriggerCondition, TriggerSpec, TriggerStage};
    use std::sync::atomic::{AtomicBool, Ordering};

    let profile = lookup_profile(0x0925, 0x3881).unwrap();

    // 1. Continuous mode stops cleanly at memory_limit_bytes and keeps all samples.
    let plan = Fx2CapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 0,
            mode: CaptureMode::Stream,
            continuous: true,
            memory_limit_bytes: Some(1024), // 1024 bytes = 1024 samples across 8ch
            ..Default::default()
        },
    )
    .unwrap();
    assert!(plan.is_continuous());
    assert_eq!(plan.sample_count, None);
    assert_eq!(plan.total_bytes_needed(), None);

    let mut script = VecDeque::new();
    script.push_back(Fx2BulkEvent::Data(vec![0x55u8; 512]));
    script.push_back(Fx2BulkEvent::Data(vec![0xAAu8; 512]));
    script.push_back(Fx2BulkEvent::Data(vec![0xFFu8; 512])); // trips memory_limit_bytes=1024
    let transport = SimFx2Transport::new(SimFx2State {
        bulk_in_script: script,
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, transport);
    let store = ctrl.run_capture(&plan).await.unwrap();
    assert_eq!(store.stop_reason(), Some("memory_limit"));
    assert_eq!(store.sample_count(), 1024);
    assert_eq!(store.used_bytes(), 1024);

    // 2. Continuous mode with software trigger captures pre-trigger ring and stops on user cancel.
    struct CancelAfterPackets {
        inner: SimFx2Transport,
        flag: Arc<AtomicBool>,
        seen: usize,
        stop_after: usize,
    }
    #[async_trait]
    impl Fx2Transport for CancelAfterPackets {
        async fn control_out(&self, r: u8, v: u16, i: u16, d: &[u8]) -> Result<()> {
            self.inner.control_out(r, v, i, d).await
        }
        async fn control_in(&self, r: u8, v: u16, i: u16, l: u16) -> Result<Vec<u8>> {
            self.inner.control_in(r, v, i, l).await
        }
        fn submit_bulk_in(&mut self, l: usize) {
            self.inner.submit_bulk_in(l);
        }
        fn pending_bulk_in(&self) -> usize {
            self.inner.pending_bulk_in()
        }
        async fn next_bulk_in(&mut self, t: Duration) -> Fx2BulkEvent {
            let ev = self.inner.next_bulk_in(t).await;
            if matches!(ev, Fx2BulkEvent::Data(_)) {
                self.seen += 1;
                if self.seen >= self.stop_after {
                    self.flag.store(true, Ordering::Relaxed);
                }
            }
            ev
        }
        fn cancel_all_bulk_in(&mut self) {
            self.inner.cancel_all_bulk_in();
        }
        async fn sleep(&self, d: Duration) {
            self.inner.sleep(d).await;
        }
    }

    let mut conds = BTreeMap::new();
    conds.insert(0usize, TriggerCondition::Rising);
    let trig_plan = Fx2CapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 0,
            mode: CaptureMode::Stream,
            continuous: true,
            trigger: Some(TriggerSpec {
                stages: vec![TriggerStage {
                    conditions: conds,
                    repeat_count: 1,
                }],
                pre_trigger_ratio: 0.01,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    let mut trig_script = VecDeque::new();
    let mut pkt1 = vec![0x00u8; 256];
    pkt1[128] = 0x01;
    for b in &mut pkt1[129..] {
        *b = 0x03;
    }
    trig_script.push_back(Fx2BulkEvent::Data(pkt1));
    trig_script.push_back(Fx2BulkEvent::Data(vec![0x03u8; 256]));
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let mut ctrl2 = Fx2Controller::new(
        profile,
        CancelAfterPackets {
            inner: SimFx2Transport::new(SimFx2State {
                bulk_in_script: trig_script,
                ..Default::default()
            }),
            flag: Arc::clone(&cancel_flag),
            seen: 0,
            stop_after: 2,
        },
    );
    let partial = ctrl2
        .run_capture_with_control(&trig_plan, None, Some(cancel_flag), None)
        .await
        .unwrap();
    assert_eq!(partial.stop_reason(), Some("user_stopped"));
    assert_eq!(partial.trigger_sample(), Some(128));
    assert_eq!(partial.sample_count(), 512);
    assert_eq!(partial.sample_at(0, 127).unwrap(), 0);
    assert_eq!(partial.sample_at(0, 128).unwrap(), 1);
}

#[tokio::test]
async fn sim_streaming_with_compression_and_disk_spool_preserves_data_and_reports_progress() {
    use bus_badger_core::BITPLANE_CHUNK_WORDS;
    use bus_badger_driver_api::CaptureProgress;
    use std::sync::Mutex;

    let profile = lookup_profile(0x0925, 0x3881).unwrap();
    let chunk_samples = (BITPLANE_CHUNK_WORDS as u64) * 64; // 8,388,608 samples = 1 full chunk
    let total_samples = chunk_samples + 65_536;

    let plan = Fx2CapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 24_000_000,
            sample_count: total_samples,
            mode: CaptureMode::Stream,
            compress_stream: true,
            allow_disk_spool: true,
            ..Default::default()
        },
    )
    .unwrap();

    // 8 channels: D0 toggles every sample (periodic square wave), D1 stuck HIGH, D2..D7 stuck LOW.
    // Uncompressed = 8.45 MB; compressed + constant-folded should be < 200 KiB (> 40x compression!).
    let mut pattern = vec![0u8; 262_144];
    for (i, b) in pattern.iter_mut().enumerate() {
        *b = if i % 2 == 0 { 0b0000_0010 } else { 0b0000_0011 };
    }
    let mut script = VecDeque::new();
    let mut rem = total_samples as usize;
    while rem > 0 {
        let take = rem.min(pattern.len());
        script.push_back(Fx2BulkEvent::Data(pattern[..take].to_vec()));
        rem -= take;
    }

    let progress_log: Arc<Mutex<Vec<CaptureProgress>>> = Arc::new(Mutex::new(Vec::new()));
    let log_clone = Arc::clone(&progress_log);
    let cb = Arc::new(move |p: CaptureProgress| {
        log_clone.lock().unwrap().push(p);
    });

    let transport = SimFx2Transport::new(SimFx2State {
        bulk_in_script: script,
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, transport);
    let store = ctrl
        .run_capture_with_control(&plan, None, None, Some(cb))
        .await
        .unwrap();

    assert_eq!(store.sample_count(), total_samples);
    assert!(
        store.compression_ratio() > 10.0,
        "expected >10x compression on 6 idle + 1 periodic channel, got {:.1}x (ram={} B, raw={} B)",
        store.compression_ratio(),
        store.ram_bytes(),
        store.raw_bytes()
    );
    assert!(store.bitplane_ram_bytes() < store.raw_bytes() / 10);

    // Bit-exact verification across the sealed chunk and trailing chunk.
    assert_eq!(store.quick_channel_summary(0).unwrap(), (0, 1, total_samples - 1));
    assert_eq!(store.quick_channel_summary(1).unwrap(), (1, 1, 0));
    assert_eq!(store.quick_channel_summary(2).unwrap(), (0, 0, 0));
    assert_eq!(store.sample_at(0, chunk_samples - 1).unwrap(), 1);
    assert_eq!(store.sample_at(0, chunk_samples).unwrap(), 0);
    assert_eq!(store.sample_at(1, chunk_samples).unwrap(), 1);

    let events = progress_log.lock().unwrap();
    let final_ev = events
        .iter()
        .find(|p| p.phase == "finalizing")
        .expect("finalizing progress event expected");
    assert!(final_ev.compression_ratio > 10.0);
}

// ── Partial captures survive a late transport failure ─────────────────────────

/// Run an 8-channel 4000-sample capture whose Bulk IN script is `good_packets` 1000-byte
/// packets of a counting pattern followed by `tail`.
async fn run_fx2_capture_with_tail(
    good_packets: usize,
    tail: Vec<Fx2BulkEvent>,
) -> (
    Result<bus_badger_core::CaptureStore>,
    SimFx2Transport,
    Vec<String>,
) {
    let profile = lookup_profile(0x0925, 0x3881).unwrap();
    let plan = Fx2CapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 4000,
            ..Default::default()
        },
    )
    .unwrap();
    let mut script = VecDeque::new();
    for p in 0..good_packets {
        let packet: Vec<u8> = (0..1000usize).map(|i| ((p * 1000 + i) & 0xFF) as u8).collect();
        script.push_back(Fx2BulkEvent::Data(packet));
    }
    script.extend(tail);
    let transport = SimFx2Transport::new(SimFx2State {
        bulk_in_script: script,
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, transport.clone());
    let res = ctrl.run_capture(&plan).await;
    let warnings = ctrl.take_capture_warnings();
    (res, transport, warnings)
}

fn assert_fx2_partial_capture(
    res: Result<bus_badger_core::CaptureStore>,
    transport: &SimFx2Transport,
    expected_stop: &str,
    expected_samples: u64,
) {
    let store = res.unwrap_or_else(|e| {
        panic!("a late failure must not discard acquired samples, got error: {e}")
    });
    assert_eq!(store.stop_reason(), Some(expected_stop));
    assert_eq!(store.sample_count(), expected_samples);
    // Samples acquired before the failure are intact: channel `c` is bit `c` of the counter.
    for idx in [0u64, 1, 2, 255, 256, 999, expected_samples - 1] {
        for ch in 0..8usize {
            assert_eq!(
                store.sample_at(ch, idx).unwrap(),
                (((idx & 0xFF) >> ch) & 1) as u8,
                "sample {idx} channel {ch}"
            );
        }
    }
    // Pending Bulk IN transfers are still cancelled so the next capture starts clean.
    let st = transport.state.lock().unwrap();
    assert!(st.cancelled);
    assert!(st.pending_lens.is_empty());
}

#[tokio::test]
async fn sim_mid_data_bulk_in_error_returns_partial_capture_with_usb_error_stop_reason() {
    let (res, transport, warnings) =
        run_fx2_capture_with_tail(2, vec![Fx2BulkEvent::Error("EP 0x82 STALL".into())]).await;
    assert_fx2_partial_capture(res, &transport, "usb_error", 2000);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("EP 0x82 STALL"), "{warnings:?}");
    assert!(warnings[0].contains("2000/4000"), "{warnings:?}");
}

#[tokio::test]
async fn sim_mid_data_timeout_returns_partial_capture_with_usb_timeout_stop_reason() {
    let (res, transport, warnings) =
        run_fx2_capture_with_tail(1, vec![Fx2BulkEvent::Timeout]).await;
    assert_fx2_partial_capture(res, &transport, "usb_timeout", 1000);
    assert!(warnings[0].contains("timed out after 1000/4000"), "{warnings:?}");
}

/// `fx2lafw` exposes no overflow status: when the EP2 FIFO overruns, the firmware stops
/// GPIF and the host simply stops receiving data. Model exactly that (the script runs dry
/// mid-stream) and check the samples survive and the note names the likely overrun.
#[tokio::test]
async fn sim_stream_overflow_stall_returns_partial_capture_and_names_fifo_overrun() {
    let (res, transport, warnings) = run_fx2_capture_with_tail(3, vec![]).await;
    assert_fx2_partial_capture(res, &transport, "usb_timeout", 3000);
    assert!(warnings[0].contains("FIFO overrun"), "{warnings:?}");
}

#[tokio::test]
async fn sim_mid_data_unplug_returns_partial_capture_with_disconnected_stop_reason() {
    let (res, transport, warnings) = run_fx2_capture_with_tail(
        1,
        vec![Fx2BulkEvent::Disconnected("device disconnected".into())],
    )
    .await;
    assert_fx2_partial_capture(res, &transport, "device_disconnected", 1000);
    assert!(warnings[0].contains("disconnected"), "{warnings:?}");
}

#[tokio::test]
async fn sim_failure_before_any_sample_is_still_an_error() {
    for tail in [
        Fx2BulkEvent::Error("EP 0x82 STALL".into()),
        Fx2BulkEvent::Disconnected("device disconnected".into()),
        Fx2BulkEvent::Timeout,
    ] {
        let (res, transport, warnings) = run_fx2_capture_with_tail(0, vec![tail.clone()]).await;
        let err = res.err().unwrap_or_else(|| panic!("{tail:?} with no samples must be an error"));
        assert!(matches!(err, DriverError::Hardware(_)), "{err}");
        assert!(warnings.is_empty());
        assert!(transport.state.lock().unwrap().cancelled);
    }
}

#[tokio::test]
async fn sim_failure_while_still_waiting_for_software_trigger_is_an_error() {
    use bus_badger_core::{TriggerCondition, TriggerSpec, TriggerStage};

    // Data arrives, but the trigger never fires, so nothing has been stored yet: there is
    // no partial capture to return and the failure must stay an error.
    let profile = lookup_profile(0x0925, 0x3881).unwrap();
    let mut conds = BTreeMap::new();
    conds.insert(0usize, TriggerCondition::Rising);
    let plan = Fx2CapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 200,
            trigger: Some(TriggerSpec {
                stages: vec![TriggerStage {
                    conditions: conds,
                    repeat_count: 1,
                }],
                pre_trigger_ratio: 0.25,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    let mut script = VecDeque::new();
    script.push_back(Fx2BulkEvent::Data(vec![0u8; 512]));
    script.push_back(Fx2BulkEvent::Error("EP 0x82 STALL".into()));
    let transport = SimFx2Transport::new(SimFx2State {
        bulk_in_script: script,
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, transport);
    assert!(ctrl.run_capture(&plan).await.is_err());
}

#[test]
fn pre_trigger_cap_is_reported_as_a_warning_not_applied_silently() {
    use crate::fx2lafw::protocol::{soft_pre_trigger_samples, MAX_SOFT_PRE_TRIGGER_SAMPLES};
    use bus_badger_core::{TriggerCondition, TriggerSpec, TriggerStage};

    let profile = lookup_profile(0x0925, 0x3881).unwrap();
    let mut conds = BTreeMap::new();
    conds.insert(0usize, TriggerCondition::Rising);
    let spec = |ratio: f32| TriggerSpec {
        stages: vec![TriggerStage {
            conditions: conds.clone(),
            repeat_count: 1,
        }],
        pre_trigger_ratio: ratio,
    };

    // 50% of 24M samples = 12M requested, capped to 8M: the plan must say so.
    let capped = Fx2CapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 24_000_000,
            sample_count: 24_000_000,
            trigger: Some(spec(0.5)),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        soft_pre_trigger_samples(&spec(0.5), Some(24_000_000), 24_000_000),
        (12_000_000, MAX_SOFT_PRE_TRIGGER_SAMPLES)
    );
    assert_eq!(capped.warnings.len(), 1, "{:?}", capped.warnings);
    assert!(capped.warnings[0].contains("capped at 8000000 samples"));
    assert!(capped.warnings[0].contains("12000000 were requested"));

    // 50% of 1M samples fits: no warning.
    let fits = Fx2CapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 1_000_000,
            trigger: Some(spec(0.5)),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(fits.warnings.is_empty());

    // No trigger: no warning regardless of size.
    let untriggered = Fx2CapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 24_000_000,
            sample_count: 24_000_000,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(untriggered.warnings.is_empty());
}

#[tokio::test]
async fn sim_plan_warnings_are_surfaced_by_the_controller_after_a_capture() {
    use bus_badger_core::{TriggerCondition, TriggerSpec, TriggerStage};

    let profile = lookup_profile(0x0925, 0x3881).unwrap();
    let mut conds = BTreeMap::new();
    conds.insert(0usize, TriggerCondition::High);
    let mut plan = Fx2CapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 100,
            trigger: Some(TriggerSpec {
                stages: vec![TriggerStage {
                    conditions: conds,
                    repeat_count: 1,
                }],
                pre_trigger_ratio: 0.0,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    plan.warnings.push("planner note".into());
    let mut script = VecDeque::new();
    script.push_back(Fx2BulkEvent::Data(vec![0x01u8; 512]));
    let mut ctrl = Fx2Controller::new(
        profile,
        SimFx2Transport::new(SimFx2State {
            bulk_in_script: script,
            ..Default::default()
        }),
    );
    let store = ctrl.run_capture(&plan).await.unwrap();
    assert_eq!(store.sample_count(), 100);
    assert_eq!(ctrl.take_capture_warnings(), vec!["planner note".to_string()]);
    // Draining is one-shot.
    assert!(ctrl.take_capture_warnings().is_empty());
}

// ── Firmware reload and re-enumeration ────────────────────────────────────────

fn write_temp_firmware(tag: &str) -> std::path::PathBuf {
    let hex = format!(
        "{}\n{}\n",
        make_ihex_record(0x0000, 0x00, &[0x02, 0x01, 0x00, 0x22]),
        ":00000001FF"
    );
    let path = std::env::temp_dir().join(format!(
        "bus_badger_fx2_reload_{}_{tag}.ihx",
        std::process::id()
    ));
    std::fs::write(&path, hex).unwrap();
    path
}

#[tokio::test]
async fn sim_firmware_reload_replaces_the_stale_handle_instead_of_reusing_it() {
    use crate::fx2lafw::usb::reload_firmware;

    let profile = lookup_profile(0x0925, 0x3881).unwrap();
    let fw_path = write_temp_firmware("reload");

    // Confirm the finding: on a device that re-enumerates when its firmware starts, the
    // old "upload, then verify on the same handle" sequence fails on the verify.
    let old_handle = SimFx2Transport::new(SimFx2State {
        reenumerates_on_firmware_start: true,
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, old_handle.clone());
    ctrl.upload_firmware_file(&fw_path).await.unwrap();
    assert!(old_handle.state.lock().unwrap().stale);
    let err = ctrl.verify_firmware().await.unwrap_err();
    assert!(err.to_string().contains("disconnected"), "{err}");

    // The fix: after the upload the controller is swapped for a fresh handle to the
    // re-enumerated device, and that is the one verified and captured on.
    let first = SimFx2Transport::new(SimFx2State {
        reenumerates_on_firmware_start: true,
        ..Default::default()
    });
    let mut script = VecDeque::new();
    script.push_back(Fx2BulkEvent::Data(vec![0xA5u8; 512]));
    let second = SimFx2Transport::new(SimFx2State {
        fw_version: (1, 4),
        bulk_in_script: script,
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, first.clone());
    ctrl.verify_firmware().await.unwrap();
    assert_eq!(ctrl.firmware_version(), Some((0, 2)));

    let second_for_reconnect = second.clone();
    reload_firmware(&mut ctrl, &fw_path, move || async move {
        Ok(Fx2Controller::new(profile, second_for_reconnect))
    })
    .await
    .unwrap();

    // The upload went to the first handle, which is now stale and untouched since.
    {
        let st = first.state.lock().unwrap();
        assert_eq!(st.cpucs_history, vec![0x01, 0x00]);
        assert_eq!(st.ram_writes.len(), 1);
        assert!(st.stale);
        assert!(st.start_cmd.is_none());
    }
    // The controller now talks to the re-enumerated device and reports *its* firmware.
    assert_eq!(ctrl.firmware_version(), Some((1, 4)));
    let plan = Fx2CapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 256,
            ..Default::default()
        },
    )
    .unwrap();
    let store = ctrl.run_capture(&plan).await.unwrap();
    assert_eq!(store.sample_count(), 256);
    assert!(second.state.lock().unwrap().start_cmd.is_some());

    // A reconnect that fails leaves the error visible instead of capturing on a dead handle.
    let third = SimFx2Transport::new(SimFx2State {
        reenumerates_on_firmware_start: true,
        ..Default::default()
    });
    let mut ctrl = Fx2Controller::new(profile, third);
    let err = reload_firmware(&mut ctrl, &fw_path, || async {
        Err(DriverError::Hardware("device did not re-enumerate".into()))
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("did not re-enumerate"), "{err}");

    let _ = std::fs::remove_file(&fw_path);
}

#[test]
fn reenumeration_matching_follows_the_usb_port_not_just_vid_pid() {
    use crate::fx2lafw::usb::{
        pick_reenumerated, ReenumCandidate, ReenumOrigin, ReenumPick, UsbLocation,
    };

    let loc = |bus: &str, chain: &[u8]| UsbLocation {
        bus_id: bus.to_string(),
        port_chain: chain.to_vec(),
    };
    let cand = |id: &str, vid: u16, pid: u16, location: UsbLocation| ReenumCandidate {
        id: id.to_string(),
        vid,
        pid,
        location,
    };
    let origin = ReenumOrigin {
        device_id: "fx2lafw:0925:3881:1-addr5".into(),
        vid: 0x0925,
        pid: 0x3881,
        location: loc("1", &[2, 3]),
    };

    // Two identical analyzers: ours came back on port 1-2.3 with a new address, the other
    // one sits on 1-4 and is listed *last* (the old code kept the last VID/PID match).
    let two = vec![
        cand("fx2lafw:0925:3881:1-addr9", 0x0925, 0x3881, loc("1", &[2, 3])),
        cand("fx2lafw:0925:3881:1-addr6", 0x0925, 0x3881, loc("1", &[4])),
    ];
    assert_eq!(pick_reenumerated(&origin, &two), ReenumPick::Found(0));
    let reversed: Vec<_> = two.iter().cloned().rev().collect();
    assert_eq!(pick_reenumerated(&origin, &reversed), ReenumPick::Found(1));

    // Ours has not reappeared yet: the look-alike on another port is NOT a match.
    assert_eq!(pick_reenumerated(&origin, &two[1..]), ReenumPick::NotYet);
    // Same port number on a different bus is a different socket.
    let other_bus = vec![cand("fx2lafw:0925:3881:2-addr3", 0x0925, 0x3881, loc("2", &[2, 3]))];
    assert_eq!(pick_reenumerated(&origin, &other_bus), ReenumPick::NotYet);

    // Firmware with sigrok ids changes VID/PID; the port still identifies it.
    let sigrok = vec![
        cand("fx2lafw:1d50:608c:1-addr7", 0x1D50, 0x608C, loc("1", &[4])),
        cand("fx2lafw:1d50:608c:1-addr9", 0x1D50, 0x608C, loc("1", &[2, 3])),
    ];
    assert_eq!(pick_reenumerated(&origin, &sigrok), ReenumPick::Found(1));

    // No port path from the OS backend: fall back to VID/PID, but only when unambiguous.
    let blind = ReenumOrigin {
        location: loc("1", &[]),
        ..origin.clone()
    };
    let one = vec![
        cand("fx2lafw:0925:3881:1-addr9", 0x0925, 0x3881, loc("1", &[])),
        cand("fx2lafw:08a9:0014:1-addr2", 0x08A9, 0x0014, loc("1", &[])),
    ];
    assert_eq!(pick_reenumerated(&blind, &one), ReenumPick::Found(0));
    let ambiguous = vec![
        cand("fx2lafw:0925:3881:1-addr9", 0x0925, 0x3881, loc("1", &[])),
        cand("fx2lafw:0925:3881:1-addr6", 0x0925, 0x3881, loc("1", &[])),
    ];
    assert_eq!(pick_reenumerated(&blind, &ambiguous), ReenumPick::Ambiguous(2));
    assert_eq!(pick_reenumerated(&blind, &[]), ReenumPick::NotYet);
}

#[test]
fn firmware_probe_outcomes_map_to_doctor_verdicts() {
    use crate::fx2lafw::usb::{classify_fx2_firmware, FwProbeOutcome};
    use bus_badger_driver_api::AccessStatus;

    let profile = lookup_profile(0x0925, 0x3881).unwrap();

    let (st, detail) =
        classify_fx2_firmware(profile, true, FwProbeOutcome::Running { major: 0, minor: 2 });
    assert_eq!(st, AccessStatus::Ok);
    assert!(detail.contains("0.2 is running"), "{detail}");

    // Running firmware is usable even when the image file is absent, but the note says so.
    let (st, detail) =
        classify_fx2_firmware(profile, false, FwProbeOutcome::Running { major: 0, minor: 2 });
    assert_eq!(st, AccessStatus::Ok);
    assert!(detail.contains("not installed on this host"), "{detail}");

    // Blank RAM + image installed: fine, it will be uploaded on open.
    let (st, _) = classify_fx2_firmware(profile, true, FwProbeOutcome::NoAnswer);
    assert_eq!(st, AccessStatus::Ok);

    // Blank RAM + no image: this is the firmware-missing class.
    let (st, detail) = classify_fx2_firmware(profile, false, FwProbeOutcome::NoAnswer);
    assert_eq!(st, AccessStatus::FirmwareMissing);
    assert!(detail.contains(profile.firmware_filename), "{detail}");

    let (st, detail) =
        classify_fx2_firmware(profile, true, FwProbeOutcome::Incompatible { major: 0, minor: 1 });
    assert_eq!(st, AccessStatus::Other);
    assert!(detail.contains("0.1"), "{detail}");
}

#[tokio::test]
async fn sim_incompatible_firmware_is_a_structured_probe_result() {
    use crate::fx2lafw::usb::FwProbeError;

    let profile = lookup_profile(0x0925, 0x3881).unwrap();
    let mut old = Fx2Controller::new(
        profile,
        SimFx2Transport::new(SimFx2State {
            fw_version: (0, 1),
            ..Default::default()
        }),
    );
    assert!(matches!(
        old.probe_firmware().await,
        Err(FwProbeError::Incompatible { major: 0, minor: 1 })
    ));
    // The public error text is unchanged.
    let msg = old.verify_firmware().await.unwrap_err().to_string();
    assert!(msg.contains("incompatible fx2lafw firmware version 0.1"), "{msg}");

    let mut blank = Fx2Controller::new(
        profile,
        SimFx2Transport::new(SimFx2State {
            firmware_running: false,
            ..Default::default()
        }),
    );
    assert!(matches!(
        blank.probe_firmware().await,
        Err(FwProbeError::Transport(_))
    ));
}

// ── The wait for the software trigger ─────────────────────────────────────────

/// Streams samples that do not match the trigger for `idle`, then plays the inner
/// transport's script.
struct IdleAtFirst {
    inner: SimFx2Transport,
    idle: Duration,
    since: std::time::Instant,
}

#[async_trait]
impl Fx2Transport for IdleAtFirst {
    async fn control_out(&self, r: u8, v: u16, i: u16, d: &[u8]) -> Result<()> {
        self.inner.control_out(r, v, i, d).await
    }
    async fn control_in(&self, r: u8, v: u16, i: u16, l: u16) -> Result<Vec<u8>> {
        self.inner.control_in(r, v, i, l).await
    }
    fn submit_bulk_in(&mut self, l: usize) {
        self.inner.submit_bulk_in(l);
    }
    fn pending_bulk_in(&self) -> usize {
        self.inner.pending_bulk_in()
    }
    async fn next_bulk_in(&mut self, t: Duration) -> Fx2BulkEvent {
        if self.since.elapsed() < self.idle && !self.inner.state.lock().unwrap().cancelled {
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.inner.state.lock().unwrap().pending_lens.pop_front();
            return Fx2BulkEvent::Data(vec![0u8; 512]);
        }
        self.inner.next_bulk_in(t).await
    }
    fn cancel_all_bulk_in(&mut self) {
        self.inner.cancel_all_bulk_in();
    }
    async fn sleep(&self, d: Duration) {
        self.inner.sleep(d).await;
    }
}

#[tokio::test]
async fn sim_trigger_timeout_zero_waits_until_the_trigger_a_cancel_or_a_fault() {
    use bus_badger_core::{TriggerCondition, TriggerSpec, TriggerStage};
    use std::sync::atomic::{AtomicBool, Ordering};

    let profile = lookup_profile(0x0925, 0x3881).unwrap();
    let plan = |trigger_timeout_ms: u64| {
        let mut cfg = CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 200,
            trigger: Some(TriggerSpec {
                stages: vec![TriggerStage {
                    conditions: BTreeMap::from([(0, TriggerCondition::Rising)]),
                    repeat_count: 1,
                }],
                pre_trigger_ratio: 0.25,
            }),
            ..Default::default()
        };
        cfg.options
            .insert("trigger_timeout_ms".into(), serde_json::json!(trigger_timeout_ms));
        Fx2CapturePlan::build(profile, &cfg).unwrap()
    };
    let (forever, one_second) = (plan(0), plan(1_000));
    let controller = |idle: Duration, script: Vec<Fx2BulkEvent>| {
        let inner = SimFx2Transport::new(SimFx2State {
            bulk_in_script: script.into(),
            ..Default::default()
        });
        let since = std::time::Instant::now();
        Fx2Controller::new(profile, IdleAtFirst { inner, idle, since })
    };
    // Longer than the one second that 0 used to mean.
    let idle = Duration::from_millis(1_400);
    let fires = || vec![Fx2BulkEvent::Data(vec![0x01; 512])];

    let late_trigger = async {
        let store = controller(idle, fires()).run_capture(&forever).await.unwrap();
        assert_eq!(store.sample_count(), 200);
        assert_eq!(store.trigger_sample(), Some(50));
    };
    let limited = async {
        let err = controller(idle, fires()).run_capture(&one_second).await.unwrap_err();
        assert!(err.to_string().contains("trigger timed out after 1000 ms"), "{err}");
    };
    let cancelled = async {
        let flag = Arc::new(AtomicBool::new(false));
        let mut ctrl = controller(Duration::from_secs(60), vec![]);
        let run = ctrl.run_capture_with_control(&forever, None, Some(flag.clone()), None);
        let cancel = async {
            tokio::time::sleep(idle).await;
            flag.store(true, Ordering::Relaxed);
            std::time::Instant::now()
        };
        let (res, cancelled_at) = tokio::join!(run, cancel);
        assert!(res.unwrap_err().to_string().contains("cancelled by user"));
        assert!(cancelled_at.elapsed() < Duration::from_secs(1));
    };
    let faults = async {
        for (fault, expected) in [
            (Fx2BulkEvent::Disconnected("unplugged".into()), "disconnected"),
            (Fx2BulkEvent::Error("EP 0x82 STALL".into()), "USB error"),
            // The device stopped streaming altogether.
            (Fx2BulkEvent::Timeout, "Bulk IN timed out"),
        ] {
            let err = controller(Duration::from_millis(100), vec![fault])
                .run_capture(&forever)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(expected), "{err}");
        }
    };
    tokio::join!(late_trigger, limited, cancelled, faults);
}

#[test]
fn a_narrower_capture_than_the_device_allows_is_reported_unless_chosen() {
    let warnings = |pid: u16, sample_rate: u64, channels: Vec<usize>| {
        let cfg = CaptureConfig {
            sample_rate,
            sample_count: 1024,
            enabled_channels: channels,
            ..Default::default()
        };
        Fx2CapturePlan::build(lookup_profile(0x1D50, pid).unwrap(), &cfg).unwrap().warnings
    };
    let reduced = warnings(0x608D, 24_000_000, vec![]);
    assert_eq!(reduced.len(), 1, "{reduced:?}");
    assert!(reduced[0].contains("Only channels 0 to 7 of 16"), "{reduced:?}");
    assert!(warnings(0x608D, 24_000_000, vec![0]).is_empty());
    assert!(warnings(0x608D, 12_000_000, vec![]).is_empty());
    assert!(warnings(0x608C, 24_000_000, vec![]).is_empty());
}

#[test]
fn a_16_bit_trigger_keeps_every_byte_however_the_stream_is_split() {
    use crate::fx2lafw::protocol::{Fx2SampleUnpacker, Fx2SoftTrigger};
    use bus_badger_core::{CaptureStore, TriggerCondition, TriggerSpec, TriggerStage};

    // D15 rises at sample 5; the other bits tell every sample apart.
    let samples: Vec<u16> = (0..12u16).map(|i| (i * 0x0111) | (u16::from(i >= 5) << 15)).collect();
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let spec = TriggerSpec {
        stages: vec![TriggerStage {
            conditions: [(15, TriggerCondition::Rising)].into_iter().collect(),
            repeat_count: 1,
        }],
        pre_trigger_ratio: 0.5,
    };
    for first in 0..=bytes.len() {
        for second in first..=bytes.len() {
            let mut store = CaptureStore::with_default_channels(1_000_000, 16).unwrap();
            let mut unpacker = Fx2SampleUnpacker::new(16, true, None);
            let mut trigger = Fx2SoftTrigger::new(&spec, true, Some(12), 1_000_000);
            for part in [&bytes[..first], &bytes[first..second], &bytes[second..]] {
                trigger.process_bytes(part, &mut unpacker, &mut store).unwrap();
            }
            let trigger_at = store.trigger_sample().unwrap() as usize;
            let got: Vec<u16> = (0..store.sample_count())
                .map(|i| {
                    (0..16).fold(0, |word, ch| {
                        let bits = store.channel_words(ch).unwrap();
                        word | (((bits[(i / 64) as usize] >> (i % 64)) & 1) as u16) << ch
                    })
                })
                .collect();
            assert_eq!(got, samples[5 - trigger_at..], "split at {first} and {second}");
        }
    }
}

#[test]
fn a_tiny_capture_still_contains_its_trigger() {
    use crate::fx2lafw::protocol::{Fx2SampleUnpacker, Fx2SoftTrigger};
    use bus_badger_core::{CaptureStore, TriggerCondition, TriggerSpec, TriggerStage};

    let spec = TriggerSpec {
        stages: vec![TriggerStage {
            conditions: [(0, TriggerCondition::Rising)].into_iter().collect(),
            repeat_count: 1,
        }],
        pre_trigger_ratio: 0.9,
    };
    let bytes: Vec<u8> = (0..40).map(|i| u8::from(i >= 20)).collect();
    for target in 1..=12 {
        let mut store = CaptureStore::with_default_channels(1_000_000, 8).unwrap();
        let mut unpacker = Fx2SampleUnpacker::new(8, false, Some(target));
        let mut trigger = Fx2SoftTrigger::new(&spec, false, Some(target), 1_000_000);
        trigger.process_bytes(&bytes, &mut unpacker, &mut store).unwrap();
        assert_eq!(store.sample_count(), target);
        let at = store.trigger_sample().unwrap();
        assert!(at < target, "{target} samples, trigger at {at}");
        assert_eq!(store.sample_at(0, at).unwrap(), 1, "{target} samples");
    }
}
