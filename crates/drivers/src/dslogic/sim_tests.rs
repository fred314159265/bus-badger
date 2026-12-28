//! Behavioral FX2 + FPGA hardware simulator for end-to-end unit testing of
//! [`DsLogicController`] without physical DSLogic hardware attached.

use crate::dslogic::profiles::{load_bitstream, lookup_profile, DS_VENDOR_ID};
use crate::dslogic::protocol::{
    DsLogicCapturePlan, BM_FORCE_RDY, BM_FPGA_DONE, BM_FPGA_INIT_B, BM_GPIF_DONE, BM_LED_GREEN,
    BM_SECU_PASS, BM_SECU_READY, BM_SYS_CLR, BM_SYS_OVERFLOW, BM_WR_INTRDY, BM_WR_PROG_B,
    BM_WR_WORDWIDE, CMD_CTL_RD, CMD_CTL_RD_PRE, CMD_CTL_WR, CTR0_ADDR, DSL_CTL_BULK_WR,
    DSL_CTL_HW_STATUS, DSL_CTL_I2C_REG, DSL_CTL_I2C_STATUS, DSL_CTL_INTRDY, DSL_CTL_LED,
    DSL_CTL_NVM, DSL_CTL_PROG_B, DSL_CTL_START, DSL_CTL_STOP, DSL_CTL_WORDWIDE, DSL_HDL_VERSION,
    DSL_SETTING_BYTE_LEN, DSL_SETTING_WORD_LEN, HDL_VERSION_ADDR, HEADER_SIZE_USB2,
    HW_STATUS_ADDR, SECU_CHECK, SECU_EEP_ADDR, SECU_START, SECU_STEPS, SEC_CTRL_ADDR,
    SEC_DATA_ADDR, TRIG_CHECKID, VTH_ADDR,
};
use crate::dslogic::usb::{BulkInEvent, DsLogicController, DslTransport};
use async_trait::async_trait;
use bus_badger_core::{CaptureStore, TriggerCondition, TriggerSpec, TriggerStage};
use bus_badger_driver_api::{stop_reason, CaptureConfig, CaptureMode, DriverError, Result};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
struct PendingRead {
    dest: u8,
    offset: u16,
    size: u8,
}

#[derive(Debug, Clone)]
struct SimState {
    // Hardware status flags
    fpga_done: bool,
    fpga_init_b: bool,
    gpif_done: bool,
    sys_clr: bool,
    sys_overflow: bool,
    init_b_delay_polls: usize,
    sys_clr_delay_polls: usize,
    fail_arm_gpif_done: bool,
    stick_init_b_low: bool,

    // Registers & EEPROM
    hdl_version: u8,
    reloaded_hdl_version: u8,
    led_state: u8,
    wordwide: bool,
    vth_dac: Option<u8>,
    ctr0_writes: Vec<u8>,
    eeprom_keys: [u16; SECU_STEPS],

    // PGL12 security engine
    secu_ctrl_lo: u8,
    secu_ctrl_hi: u8,
    secu_data_lo: u8,
    secu_data_hi: u8,
    secu_ready_delay: usize,
    secu_force_pass_early: bool,
    secu_force_nonzero_readback: bool,
    secu_never_ready: bool,
    secu_received_cmds: Vec<(u16, u16)>,

    // Control sequencing
    pending_read: Option<PendingRead>,
    last_bulk_wr_len: Option<u32>,
    prog_b_history: Vec<u8>,
    intrdy_history: Vec<u8>,
    bitstream_uploads: Vec<Vec<u8>>,
    arm_packets: Vec<Vec<u8>>,

    // Acquisition state
    started: bool,
    stop_count: usize,
    hw_status_reg_reads: usize,
    bulk_in_pending_at_start: usize,
    pending_bulk_in_lens: VecDeque<usize>,
    bulk_in_script: VecDeque<BulkInEvent>,
    cancelled: bool,
}

impl Default for SimState {
    fn default() -> Self {
        Self {
            fpga_done: false,
            fpga_init_b: false,
            gpif_done: false,
            sys_clr: false,
            sys_overflow: false,
            init_b_delay_polls: 2,
            sys_clr_delay_polls: 2,
            fail_arm_gpif_done: false,
            stick_init_b_low: false,
            hdl_version: DSL_HDL_VERSION,
            reloaded_hdl_version: DSL_HDL_VERSION,
            led_state: 0,
            wordwide: false,
            vth_dac: None,
            ctr0_writes: Vec::new(),
            eeprom_keys: [
                0x1101, 0x2202, 0x3303, 0x4404, 0x5505, 0x6606, 0x7707, 0x8808,
            ],
            secu_ctrl_lo: 0,
            secu_ctrl_hi: 0,
            secu_data_lo: 0,
            secu_data_hi: 0,
            secu_ready_delay: 1,
            secu_force_pass_early: false,
            secu_force_nonzero_readback: false,
            secu_never_ready: false,
            secu_received_cmds: Vec::new(),
            pending_read: None,
            last_bulk_wr_len: None,
            prog_b_history: Vec::new(),
            intrdy_history: Vec::new(),
            bitstream_uploads: Vec::new(),
            arm_packets: Vec::new(),
            started: false,
            stop_count: 0,
            hw_status_reg_reads: 0,
            bulk_in_pending_at_start: 0,
            pending_bulk_in_lens: VecDeque::new(),
            bulk_in_script: VecDeque::new(),
            cancelled: false,
        }
    }
}

#[derive(Clone)]
struct MockDsLogicTransport {
    state: Arc<Mutex<SimState>>,
}

impl MockDsLogicTransport {
    fn new(state: SimState) -> Self {
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, SimState> {
        self.state.lock().unwrap()
    }
}

#[async_trait]
impl DslTransport for MockDsLogicTransport {
    async fn control_out(&self, request: u8, data: &[u8]) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        match request {
            CMD_CTL_WR => {
                assert!(data.len() >= 4, "CMD_CTL_WR payload shorter than ctl_header");
                let dest = data[0];
                let offset = u16::from_le_bytes([data[1], data[2]]);
                let size = data[3] as usize;
                assert_eq!(data.len(), 4 + size, "ctl_header size mismatch");
                let payload = &data[4..];

                match dest {
                    DSL_CTL_PROG_B => {
                        let val = payload[0];
                        s.prog_b_history.push(val);
                        if val == BM_WR_PROG_B {
                            s.fpga_done = false;
                            s.fpga_init_b = false;
                        }
                    }
                    DSL_CTL_LED => {
                        s.led_state = payload[0];
                    }
                    DSL_CTL_INTRDY => {
                        let val = payload[0];
                        s.intrdy_history.push(val);
                        if val == BM_WR_INTRDY {
                            s.gpif_done = !s.fail_arm_gpif_done;
                        } else if val == !BM_WR_INTRDY && s.gpif_done {
                            // After bitstream upload INTRDY falls -> FPGA_DONE asserts!
                            if !s.bitstream_uploads.is_empty() {
                                s.fpga_done = true;
                                s.hdl_version = s.reloaded_hdl_version;
                            }
                        }
                    }
                    DSL_CTL_WORDWIDE => {
                        s.wordwide = (payload[0] & BM_WR_WORDWIDE) != 0;
                    }
                    DSL_CTL_BULK_WR => {
                        assert_eq!(size, 3);
                        let len = (payload[0] as u32)
                            | ((payload[1] as u32) << 8)
                            | ((payload[2] as u32) << 16);
                        s.last_bulk_wr_len = Some(len);
                        s.gpif_done = false;
                        s.sys_clr = false;
                    }
                    DSL_CTL_START => {
                        assert_eq!(size, 0);
                        s.started = true;
                        s.bulk_in_pending_at_start = s.pending_bulk_in_lens.len();
                    }
                    DSL_CTL_STOP => {
                        assert_eq!(size, 0);
                        s.started = false;
                        s.stop_count += 1;
                    }
                    DSL_CTL_I2C_REG => {
                        assert_eq!(size, 1);
                        let addr = offset as u8;
                        let val = payload[0];
                        match addr {
                            CTR0_ADDR => s.ctr0_writes.push(val),
                            VTH_ADDR => s.vth_dac = Some(val),
                            SEC_DATA_ADDR => s.secu_data_lo = val,
                            a if a == SEC_DATA_ADDR + 1 => s.secu_data_hi = val,
                            SEC_CTRL_ADDR => s.secu_ctrl_lo = val,
                            a if a == SEC_CTRL_ADDR + 1 => {
                                s.secu_ctrl_hi = val;
                                let cmd = u16::from_le_bytes([s.secu_ctrl_lo, s.secu_ctrl_hi]);
                                let din = u16::from_le_bytes([s.secu_data_lo, s.secu_data_hi]);
                                if cmd == SECU_START || cmd == SECU_CHECK {
                                    s.secu_received_cmds.push((cmd, din));
                                    s.secu_ready_delay = 1;
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
                Ok(())
            }
            CMD_CTL_RD_PRE => {
                assert_eq!(data.len(), 4, "CMD_CTL_RD_PRE must be exactly 4 bytes");
                s.pending_read = Some(PendingRead {
                    dest: data[0],
                    offset: u16::from_le_bytes([data[1], data[2]]),
                    size: data[3],
                });
                Ok(())
            }
            other => Err(DriverError::Hardware(format!(
                "unexpected control_out request 0x{other:02X}"
            ))),
        }
    }

    async fn control_in(&self, request: u8, length: u16) -> Result<Vec<u8>> {
        assert_eq!(request, CMD_CTL_RD, "expected CMD_CTL_RD");
        let mut s = self.state.lock().unwrap();
        let req = s
            .pending_read
            .take()
            .expect("CMD_CTL_RD called without preceding CMD_CTL_RD_PRE");
        assert_eq!(req.size as u16, length);

        match req.dest {
            DSL_CTL_HW_STATUS => {
                // Simulate realistic multi-poll hardware settling delays.
                if !s.stick_init_b_low && s.prog_b_history.last() == Some(&BM_WR_PROG_B) {
                    if s.init_b_delay_polls > 0 {
                        s.init_b_delay_polls -= 1;
                    } else {
                        s.fpga_init_b = true;
                    }
                }
                if s.last_bulk_wr_len == Some(DSL_SETTING_WORD_LEN) {
                    if s.sys_clr_delay_polls > 0 {
                        s.sys_clr_delay_polls -= 1;
                    } else {
                        s.sys_clr = true;
                    }
                }
                let mut status = 0u8;
                if s.gpif_done {
                    status |= BM_GPIF_DONE;
                }
                if s.fpga_done {
                    status |= BM_FPGA_DONE;
                }
                if s.fpga_init_b {
                    status |= BM_FPGA_INIT_B;
                }
                if s.sys_overflow {
                    status |= BM_SYS_OVERFLOW;
                }
                if s.sys_clr {
                    status |= BM_SYS_CLR;
                }
                Ok(vec![status])
            }
            DSL_CTL_I2C_STATUS => {
                if req.offset == 0 && req.size == HDL_VERSION_ADDR + 1 {
                    let mut out = vec![0u8; req.size as usize];
                    out[HDL_VERSION_ADDR as usize] = s.hdl_version;
                    Ok(out)
                } else {
                    let addr = req.offset as u8;
                    let val = match addr {
                        HW_STATUS_ADDR => {
                            s.hw_status_reg_reads += 1;
                            0
                        }
                        SEC_CTRL_ADDR => {
                            if s.secu_force_pass_early {
                                BM_SECU_PASS
                            } else if s.secu_never_ready {
                                0
                            } else if s.secu_ready_delay > 0 {
                                s.secu_ready_delay -= 1;
                                0
                            } else {
                                BM_SECU_READY
                            }
                        }
                        SEC_DATA_ADDR | 0x76 if s.secu_force_nonzero_readback => 0x5A,
                        _ => 0,
                    };
                    Ok(vec![val])
                }
            }
            DSL_CTL_NVM => {
                assert_eq!(req.offset, SECU_EEP_ADDR);
                assert_eq!(req.size as usize, SECU_STEPS * 2);
                let mut out = Vec::with_capacity(SECU_STEPS * 2);
                for k in s.eeprom_keys {
                    out.extend_from_slice(&k.to_le_bytes());
                }
                Ok(out)
            }
            other => Err(DriverError::Hardware(format!(
                "unexpected DSL_CTL_RD dest {other}"
            ))),
        }
    }

    async fn bulk_out(&mut self, data: &[u8]) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        let expected = s
            .last_bulk_wr_len
            .expect("bulk_out called without preceding DSL_CTL_BULK_WR");
        if data.len() == DSL_SETTING_BYTE_LEN && expected == DSL_SETTING_WORD_LEN {
            assert_eq!(&data[0..4], &0xF5A5_F5A5u32.to_le_bytes());
            assert_eq!(&data[368..372], &0xFA5A_FA5Au32.to_le_bytes());
            s.arm_packets.push(data.to_vec());
        } else {
            assert_eq!(
                data.len() as u32, expected,
                "bitstream bulk_out length did not match DSL_CTL_BULK_WR header"
            );
            s.bitstream_uploads.push(data.to_vec());
        }
        Ok(())
    }

    fn submit_bulk_in(&mut self, len: usize) {
        self.state
            .lock()
            .unwrap()
            .pending_bulk_in_lens
            .push_back(len);
    }

    fn pending_bulk_in(&self) -> usize {
        self.state.lock().unwrap().pending_bulk_in_lens.len()
    }

    async fn next_bulk_in(&mut self, _timeout: Duration) -> BulkInEvent {
        let mut s = self.state.lock().unwrap();
        if s.pending_bulk_in_lens.pop_front().is_none() {
            return BulkInEvent::Error("no bulk IN transfers queued".into());
        }
        if s.cancelled {
            return BulkInEvent::Error("cancelled".into());
        }
        s.bulk_in_script
            .pop_front()
            .unwrap_or(BulkInEvent::Timeout)
    }

    fn cancel_all_bulk_in(&mut self) {
        self.state.lock().unwrap().cancelled = true;
    }

    async fn sleep(&self, _dur: Duration) {}
}

fn make_trigger_header(check_id: u32, real_pos: u32, remain_cnt: u64, trig_hit: bool) -> Vec<u8> {
    let mut buf = vec![0u8; HEADER_SIZE_USB2];
    buf[0..4].copy_from_slice(&check_id.to_le_bytes());
    buf[4..8].copy_from_slice(&real_pos.to_le_bytes());
    buf[12..16].copy_from_slice(&(remain_cnt as u32).to_le_bytes());
    buf[16..20].copy_from_slice(&((remain_cnt >> 32) as u32).to_le_bytes());
    buf[20..24].copy_from_slice(&(u32::from(trig_hit)).to_le_bytes());
    buf
}

/// Encode a planar `LA_CROSS_DATA` wire buffer from per-channel sample slices (64-sample multiples).
fn encode_cross_data(channels_words: &[Vec<u64>]) -> Vec<u8> {
    let n_ch = channels_words.len();
    let n_words = channels_words[0].len();
    let mut out = Vec::with_capacity(n_ch * n_words * 8);
    for w in 0..n_words {
        for ch in channels_words {
            out.extend_from_slice(&ch[w].to_le_bytes());
        }
    }
    out
}

#[tokio::test]
async fn sim_cold_boot_uploads_full_u2basic_bitstream_and_sets_default_vth() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: false,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim.clone());

    ctrl.initialize_hardware().await.unwrap();

    let s = sim.state();
    // Exact bitstream uploaded once and matches bundled DSLogicU2Basic.bin byte-for-byte.
    assert_eq!(s.bitstream_uploads.len(), 1);
    let expected_bin = load_bitstream("DSLogicU2Basic.bin").unwrap();
    assert_eq!(s.bitstream_uploads[0], expected_bin);
    // Exact PROG_B toggle sequence: low (!BM_WR_PROG_B), then high (BM_WR_PROG_B).
    assert_eq!(s.prog_b_history, vec![!BM_WR_PROG_B, BM_WR_PROG_B]);
    // Exact INTRDY sequence: low -> high -> low.
    assert_eq!(
        s.intrdy_history,
        vec![!BM_WR_INTRDY, BM_WR_INTRDY, !BM_WR_INTRDY]
    );
    assert_eq!(s.led_state, BM_LED_GREEN);
    assert!(s.wordwide);
    // Spartan-6 Rev 1 does NOT run PGL12 security handshake.
    assert!(s.secu_received_cmds.is_empty());
    // Default 1.0 V threshold written to VTH_ADDR (code 46 on Spartan-6).
    assert_eq!(s.vth_dac, Some(46));
}

#[tokio::test]
async fn sim_warm_boot_skips_bitstream_upload_when_hdl_version_matches() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        hdl_version: DSL_HDL_VERSION,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim.clone());

    ctrl.initialize_hardware().await.unwrap();

    let s = sim.state();
    assert!(s.bitstream_uploads.is_empty());
    assert_eq!(s.vth_dac, Some(46));
}

#[tokio::test]
async fn sim_stale_hdl_version_triggers_automatic_bitstream_reload() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        hdl_version: 0x0B, // outdated FPGA version
        reloaded_hdl_version: DSL_HDL_VERSION,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim.clone());

    ctrl.initialize_hardware().await.unwrap();

    let s = sim.state();
    assert_eq!(s.bitstream_uploads.len(), 1);
    assert_eq!(s.hdl_version, DSL_HDL_VERSION);
}

#[tokio::test]
async fn sim_pgl12_runs_reverse_order_security_handshake_and_2v5_vth() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0031).unwrap(); // U2Basic Rev 2 PGL12
    let keys = [0xA000, 0xA001, 0xA002, 0xA003, 0xA004, 0xA005, 0xA006, 0xA007];
    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: false,
        eeprom_keys: keys,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim.clone());

    ctrl.initialize_hardware().await.unwrap();

    let s = sim.state();
    assert_eq!(s.bitstream_uploads.len(), 1);
    assert_eq!(
        s.bitstream_uploads[0],
        load_bitstream("DSLogicU2Basic-pgl12.bin").unwrap()
    );
    // First command is SECU_START(0), followed by 8 SECU_CHECK commands in reverse order 7..=0.
    assert_eq!(s.secu_received_cmds.len(), 1 + SECU_STEPS);
    assert_eq!(s.secu_received_cmds[0], (SECU_START, 0));
    for i in 0..SECU_STEPS {
        assert_eq!(
            s.secu_received_cmds[1 + i],
            (SECU_CHECK, keys[SECU_STEPS - 1 - i])
        );
    }
    // PGL12 default 1.0 V DAC code = 38.
    assert_eq!(s.vth_dac, Some(38));
}

#[tokio::test]
async fn sim_pgl12_security_failures_return_clear_errors() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0035).unwrap();

    // Case 1: bmSECU_PASS stuck high before handshake
    let sim1 = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        secu_force_pass_early: true,
        ..SimState::default()
    });
    let err1 = DsLogicController::new(profile, sim1)
        .initialize_hardware()
        .await
        .unwrap_err();
    assert!(err1.to_string().contains("PASS"));

    // Case 2: SEC_DATA non-zero readback
    let sim2 = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        secu_force_nonzero_readback: true,
        ..SimState::default()
    });
    let err2 = DsLogicController::new(profile, sim2)
        .initialize_hardware()
        .await
        .unwrap_err();
    assert!(err2.to_string().contains("non-zero"));

    // Case 3: bmSECU_READY never asserts
    let sim3 = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        secu_never_ready: true,
        ..SimState::default()
    });
    let err3 = DsLogicController::new(profile, sim3)
        .initialize_hardware()
        .await
        .unwrap_err();
    assert!(err3.to_string().contains("READY"));
}

#[tokio::test]
async fn sim_fpga_init_b_timeout_fails_cleanly() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: false,
        stick_init_b_low: true,
        ..SimState::default()
    });
    let err = DsLogicController::new(profile, sim)
        .initialize_hardware()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("bmFPGA_INIT_B"));
}

#[tokio::test]
async fn sim_stream_capture_prequeues_bulk_in_before_start_and_handles_short_packets() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let cfg = CaptureConfig {
        sample_rate: 10_000_000,
        sample_count: 2048,
        mode: CaptureMode::Stream,
        enabled_channels: vec![0, 3],
        voltage_threshold: Some(1.65),
        ..CaptureConfig::default()
    };
    let plan = DsLogicCapturePlan::build(profile, &cfg).unwrap();
    // 2048 samples = 32 words per channel, 2 channels = 512 bytes total.
    assert_eq!(plan.actual_samples, 2048);
    assert_eq!(plan.actual_bytes, 512);

    let ch0: Vec<u64> = (0..32).map(|i| 0xA5A5_A5A5_0000_0000 ^ (i as u64)).collect();
    let ch3: Vec<u64> = (0..32).map(|i| 0xFFFF_0000_5555_AAAA ^ ((i as u64) << 8)).collect();
    let payload = encode_cross_data(&[ch0.clone(), ch3.clone()]);

    // Split 512-byte payload into awkward short USB packets (100, 173, 239 bytes).
    let mut script = VecDeque::new();
    script.push_back(BulkInEvent::Data(make_trigger_header(
        TRIG_CHECKID,
        128,
        0,
        true,
    )));
    script.push_back(BulkInEvent::Data(payload[0..100].to_vec()));
    script.push_back(BulkInEvent::Data(payload[100..273].to_vec()));
    script.push_back(BulkInEvent::Data(payload[273..512].to_vec()));

    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        bulk_in_script: script,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim.clone());
    ctrl.initialize_hardware().await.unwrap();

    let store = ctrl.run_capture(&plan).await.unwrap();

    // Verify critical hardware sequencing invariants:
    {
        let s = sim.state();
        assert_eq!(s.vth_dac, Some(76)); // 1.65 V on Spartan-6
        assert_eq!(s.arm_packets.len(), 1);
        assert_eq!(s.arm_packets[0].len(), DSL_SETTING_BYTE_LEN);
        // Header + N data buffers MUST be pre-queued BEFORE DSL_CTL_START!
        assert_eq!(s.bulk_in_pending_at_start, 1 + plan.num_transfers);
        // Clean teardown: pre-start STOP + post-capture STOP + HW_STATUS read.
        assert_eq!(s.stop_count, 2);
        assert_eq!(s.hw_status_reg_reads, 1);
        assert!(s.cancelled);
    }

    // Verify unpacked planar samples & trigger marker!
    assert_eq!(store.sample_rate(), 10_000_000);
    assert_eq!(store.sample_count(), 2048);
    assert_eq!(store.trigger_sample(), Some(128));
    assert_eq!(store.channels()[0].name, "D0");
    assert_eq!(store.channels()[1].name, "D3");
    for w in 0..32usize {
        for bit in 0..64u64 {
            let idx = (w as u64) * 64 + bit;
            assert_eq!(
                store.sample_at(0, idx).unwrap(),
                ((ch0[w] >> bit) & 1) as u8
            );
            assert_eq!(
                store.sample_at(1, idx).unwrap(),
                ((ch3[w] >> bit) & 1) as u8
            );
        }
    }
}

#[tokio::test]
async fn sim_buffer_mode_respects_remain_cnt_and_trigger_position() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let mut conds = BTreeMap::new();
    conds.insert(0, TriggerCondition::Rising);
    let cfg = CaptureConfig {
        sample_rate: 100_000_000,
        sample_count: 8192,
        mode: CaptureMode::Buffer,
        enabled_channels: vec![0, 1, 2, 3],
        trigger: Some(TriggerSpec {
            stages: vec![TriggerStage {
                conditions: conds,
                repeat_count: 1,
            }],
            pre_trigger_ratio: 0.25,
        }),
        ..CaptureConfig::default()
    };
    let plan = DsLogicCapturePlan::build(profile, &cfg).unwrap();

    // Hardware stopped early with remain_cnt = 4096 -> only 4096 samples (2048 bytes) valid.
    let valid_words = 4096 / 64;
    let chs: Vec<Vec<u64>> = (0..4)
        .map(|c| vec![0x0F0F_0F0F_0F0F_0F0Fu64.rotate_left(c); valid_words])
        .collect();
    let payload = encode_cross_data(&chs);
    assert_eq!(payload.len(), 2048);

    let mut script = VecDeque::new();
    script.push_back(BulkInEvent::Data(make_trigger_header(
        TRIG_CHECKID,
        1024,
        4096,
        true,
    )));
    script.push_back(BulkInEvent::Data(payload));

    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        bulk_in_script: script,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim);
    ctrl.initialize_hardware().await.unwrap();

    let store = ctrl.run_capture(&plan).await.unwrap();
    assert_eq!(store.sample_count(), 4096);
    assert_eq!(store.trigger_sample(), Some(1024));
    assert_eq!(store.num_channels(), 4);
}

#[tokio::test]
async fn sim_trigger_timeout_aborts_cleanly_with_force_rdy_and_stop() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let cfg = CaptureConfig {
        sample_rate: 1_000_000,
        sample_count: 4096,
        mode: CaptureMode::Stream,
        ..CaptureConfig::default()
    };
    let plan = DsLogicCapturePlan::build(profile, &cfg).unwrap();

    // Empty bulk_in_script -> immediate BulkInEvent::Timeout on header wait.
    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim.clone());
    ctrl.initialize_hardware().await.unwrap();

    let err = ctrl.run_capture(&plan).await.unwrap_err();
    assert!(err.to_string().contains("timed out"));

    let s = sim.state();
    assert!(s.ctr0_writes.contains(&BM_FORCE_RDY));
    assert_eq!(s.stop_count, 2);
    assert!(s.cancelled);
}

#[tokio::test]
async fn sim_stream_overflow_is_detected_and_reported_clearly() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let cfg = CaptureConfig {
        sample_rate: 20_000_000,
        sample_count: 8192,
        mode: CaptureMode::Stream,
        enabled_channels: vec![0, 1],
        ..CaptureConfig::default()
    };
    let plan = DsLogicCapturePlan::build(profile, &cfg).unwrap();

    let mut script = VecDeque::new();
    script.push_back(BulkInEvent::Data(make_trigger_header(
        TRIG_CHECKID,
        0,
        0,
        false,
    )));
    // Data transfer stalls while bmSYS_OVERFLOW is asserted.
    script.push_back(BulkInEvent::Timeout);

    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        sys_overflow: true,
        bulk_in_script: script,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim.clone());
    ctrl.initialize_hardware().await.unwrap();

    let err = ctrl.run_capture(&plan).await.unwrap_err();
    assert!(err.to_string().contains("overflow"));
    assert!(sim.state().ctr0_writes.contains(&BM_FORCE_RDY));
}

#[tokio::test]
async fn sim_corrupt_trigger_check_id_aborts_cleanly() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let cfg = CaptureConfig {
        sample_rate: 1_000_000,
        sample_count: 2048,
        mode: CaptureMode::Stream,
        ..CaptureConfig::default()
    };
    let plan = DsLogicCapturePlan::build(profile, &cfg).unwrap();

    let mut script = VecDeque::new();
    script.push_back(BulkInEvent::Data(make_trigger_header(
        0xDEAD_BEEF,
        0,
        0,
        false,
    )));

    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        bulk_in_script: script,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim.clone());
    ctrl.initialize_hardware().await.unwrap();

    let err = ctrl.run_capture(&plan).await.unwrap_err();
    assert!(err.to_string().contains("check_id"));
    assert!(sim.state().ctr0_writes.contains(&BM_FORCE_RDY));
    assert_eq!(sim.state().stop_count, 2);
}

#[tokio::test]
async fn sim_arm_fpga_missing_gpif_done_fails_before_start() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let cfg = CaptureConfig {
        sample_rate: 1_000_000,
        sample_count: 2048,
        mode: CaptureMode::Stream,
        ..CaptureConfig::default()
    };
    let plan = DsLogicCapturePlan::build(profile, &cfg).unwrap();

    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        fail_arm_gpif_done: true,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim.clone());
    ctrl.initialize_hardware().await.unwrap();

    let err = ctrl.run_capture(&plan).await.unwrap_err();
    assert!(err.to_string().contains("bmGPIF_DONE"));
    assert!(!sim.state().started);
}

#[tokio::test]
async fn sim_dslogic_plus_400mhz_quarter_mode_buffer_with_rle_and_filter() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0020).unwrap(); // DSLogic Plus (256 Mbit SDRAM)
    let mut options = std::collections::BTreeMap::new();
    options.insert("filter".to_string(), serde_json::json!("1t"));
    let cfg = CaptureConfig {
        sample_rate: 400_000_000,
        sample_count: 1024,
        mode: CaptureMode::Buffer,
        enabled_channels: vec![0, 1, 2, 3],
        voltage_threshold: Some(1.8),
        rle_compression: true,
        trigger: Some(bus_badger_core::TriggerSpec {
            stages: vec![bus_badger_core::TriggerStage {
                conditions: [(0usize, bus_badger_core::TriggerCondition::Rising)]
                    .into_iter()
                    .collect(),
                repeat_count: 1,
            }],
            pre_trigger_ratio: 0.25,
        }),
        options,
        ..CaptureConfig::default()
    };
    let plan = DsLogicCapturePlan::build(profile, &cfg).unwrap();
    assert_eq!(plan.channel_mode.max_enabled_channels, 4);
    assert!(plan.quar_mode);
    assert_eq!(plan.enabled_channels, vec![0, 1, 2, 3]);
    assert!(plan.rle_mode);
    assert!(plan.filter_1t);
    assert_eq!(plan.actual_samples, 1024);

    // 1024 samples = 16 words per channel, 4 channels = 512 bytes.
    let ch_words: Vec<Vec<u64>> = (0..4)
        .map(|c| {
            (0..16)
                .map(|w| ((c as u64 + 1) << 48) ^ (w as u64 * 0x0101_0101_0101_0101))
                .collect()
        })
        .collect();
    let payload = encode_cross_data(&ch_words);

    let mut script = VecDeque::new();
    script.push_back(BulkInEvent::Data(make_trigger_header(
        TRIG_CHECKID,
        256,
        0,
        true,
    )));
    script.push_back(BulkInEvent::Data(payload));

    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        bulk_in_script: script,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim.clone());
    ctrl.initialize_hardware().await.unwrap();

    let store = ctrl.run_capture(&plan).await.unwrap();
    assert_eq!(store.sample_rate(), 400_000_000);
    assert_eq!(store.num_channels(), 4);
    assert_eq!(store.sample_count(), 1024);
    assert_eq!(store.trigger_sample(), Some(256));

    // Confirm RLE, filter_1t, quarter-mode, and VTH DAC (Spartan-6: 1.8V * 1.5 / 2.5 / 3.3 * 255 = 83) reached hardware.
    let s = sim.state();
    assert_eq!(s.vth_dac, Some(83));
    let setting_bytes = s.arm_packets.last().unwrap();
    use super::protocol::{FILTER_BIT, QUAR_MODE_BIT, RLE_MODE_BIT, STREAM_MODE_BIT, TRIG_EN_BIT};
    // Wire layout: sync(0..4), mode_header(4..6), mode(6..8).
    let mode_word = u16::from_le_bytes(setting_bytes[6..8].try_into().unwrap());
    assert_ne!(mode_word & (1 << TRIG_EN_BIT), 0, "trigger enable bit must be set");
    assert_ne!(mode_word & (1 << RLE_MODE_BIT), 0, "RLE bit must be set");
    assert_ne!(mode_word & (1 << FILTER_BIT), 0, "1T filter bit must be set");
    assert_ne!(mode_word & (1 << QUAR_MODE_BIT), 0, "quarter-mode bit must be set");
    assert_eq!(mode_word & (1 << STREAM_MODE_BIT), 0, "stream bit must be clear in buffer mode");

    for (ch_idx, expected) in ch_words.iter().enumerate() {
        assert_eq!(store.channel_words(ch_idx).unwrap().as_slice(), expected.as_slice());
    }
}

#[tokio::test]
async fn sim_end_to_end_demo_waveform_streams_bit_identically_through_dslogic() {
    use crate::demo::DemoDriver;
    use bus_badger_driver_api::LogicDriver;

    // 1. Generate a realistic 8-channel mixed-protocol waveform (UART + SPI + I2C + PWM).
    let demo_driver = DemoDriver;
    let mut demo_dev = demo_driver.open("demo:default").await.unwrap();
    let source = demo_dev
        .capture(&CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 8192,
            ..CaptureConfig::default()
        })
        .await
        .unwrap();
    assert_eq!(source.num_channels(), 8);
    assert_eq!(source.sample_count(), 8192);

    // 2. Pack all 8 planar channels into wire-format LA_CROSS_DATA packets.
    let ch_words: Vec<Vec<u64>> = (0..8)
        .map(|ch| source.channel_words(ch).unwrap())
        .collect();
    let raw_wire = encode_cross_data(&ch_words);
    assert_eq!(raw_wire.len(), 8192); // 8192 samples * 8 ch / 8 bits = 8192 bytes

    // 3. Stream raw_wire through simulated DSLogic U2Basic across odd-sized USB transfers.
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let cfg = CaptureConfig {
        sample_rate: 1_000_000,
        sample_count: 8192,
        mode: CaptureMode::Stream,
        enabled_channels: (0..8).collect(),
        ..CaptureConfig::default()
    };
    let plan = DsLogicCapturePlan::build(profile, &cfg).unwrap();

    let mut script = VecDeque::new();
    script.push_back(BulkInEvent::Data(make_trigger_header(
        TRIG_CHECKID,
        0,
        0,
        true,
    )));
    // Chunk into prime-sized transfers (509 bytes each) to stress CrossDataUnpacker boundaries.
    for chunk in raw_wire.chunks(509) {
        script.push_back(BulkInEvent::Data(chunk.to_vec()));
    }

    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        bulk_in_script: script,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim);
    ctrl.initialize_hardware().await.unwrap();
    let captured = ctrl.run_capture(&plan).await.unwrap();

    // 4. Every single sample on all 8 channels must match bit-for-bit!
    assert_eq!(captured.sample_rate(), source.sample_rate());
    assert_eq!(captured.sample_count(), source.sample_count());
    assert_eq!(captured.num_channels(), source.num_channels());
    for ch in 0..8 {
        assert_eq!(
            captured.channel_words(ch).unwrap(),
            source.channel_words(ch).unwrap(),
            "channel {ch} planar words diverged across DSLogic LA_CROSS_DATA streaming"
        );
    }
}

#[tokio::test]
async fn dslogic_driver_id_formatting_and_missing_device_error() {
    use crate::dslogic::DsLogicDriver;
    use bus_badger_driver_api::{DriverError, LogicDriver};

    assert_eq!(
        crate::dslogic::usb::format_device_id(DS_VENDOR_ID, 0x0029, "bus1", 4),
        "dslogic:2a0e:0029:bus1-addr4"
    );
    assert_eq!(
        crate::dslogic::usb::format_device_id(DS_VENDOR_ID, 0x0031, "USB0", 7),
        "dslogic:2a0e:0031:USB0-addr7"
    );

    let drv = DsLogicDriver;
    assert_eq!(drv.id(), "dslogic");
    let err = drv.open("dslogic:2a0e:0029:nonexistent-bus").await;
    assert!(matches!(err, Err(DriverError::DeviceNotFound(_))));
}

#[tokio::test]
async fn sim_buffer_mode_sub_1024_samples_uses_aligned_programmed_count() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let cfg = CaptureConfig {
        sample_rate: 10_000_000,
        sample_count: 512,
        mode: CaptureMode::Buffer,
        enabled_channels: vec![0, 1, 2, 3],
        ..CaptureConfig::default()
    };
    let plan = DsLogicCapturePlan::build(profile, &cfg).unwrap();
    assert_eq!(plan.actual_samples, 1024);

    // 1024 samples x 4 channels = 512 bytes (16 u64 words per channel).
    let ch_words: Vec<Vec<u64>> = (0..4).map(|c| vec![0xA5A5_A5A5_A5A5_A5A5u64 ^ c as u64; 16]).collect();
    let payload = encode_cross_data(&ch_words);

    let mut script = VecDeque::new();
    script.push_back(BulkInEvent::Data(make_trigger_header(TRIG_CHECKID, 0, 0, false)));
    script.push_back(BulkInEvent::Data(payload));

    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        bulk_in_script: script,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim);
    ctrl.initialize_hardware().await.unwrap();
    let store = ctrl.run_capture(&plan).await.unwrap();
    assert_eq!(store.sample_count(), 1024);
    assert_eq!(store.num_channels(), 4);
}

/// Real-hardware verification test (run explicitly with `--ignored --nocapture` when a DSLogic is plugged in):
/// 1. Live streaming at 16ch @ 20 MHz (40 MB/s) for 3 seconds while hammering `query_bins_readonly`
///    every 40ms from a concurrent thread (reproduces desktop GUI live viewport load!).
/// 2. Mid-stream cancellation + immediate restart without WinUSB collisions or stale FPGA state.
/// 3. Buffer Mode < 1024 samples returning full 1024 aligned samples.
/// 4. Long Buffer Mode capture (5s @ 50 kHz) with short `trigger_timeout_ms=2000` succeeding because
///    header timeout includes expected SDRAM fill time!
#[tokio::test]
#[ignore = "requires physical DSLogic USB hardware connected"]
async fn real_hardware_live_contention_cancel_and_edge_cases() {
    use crate::dslogic::DsLogicDriver;
    use bus_badger_core::CaptureStore;
    use bus_badger_driver_api::LogicDriver;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, RwLock};
    use std::time::{Duration, Instant};

    let drv = DsLogicDriver;
    let devices = drv.scan().await.unwrap();
    assert!(!devices.is_empty(), "expected connected DSLogic hardware");
    let dev_id = devices[0].id.clone();
    println!("Testing real hardware: {} ({})", devices[0].model, dev_id);

    // 1. Live streaming at max 16ch bandwidth (20 MHz, 3s = 60M Sa = 120 MB) under heavy GUI read lock load!
    {
        let mut dev = drv.open(&dev_id).await.unwrap();
        let live_store = Arc::new(RwLock::new(
            CaptureStore::with_default_channels(20_000_000, 16).unwrap(),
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
            sample_rate: 20_000_000,
            sample_count: 60_000_000,
            mode: CaptureMode::Stream,
            enabled_channels: (0..16).collect(),
            ..CaptureConfig::default()
        };
        let store = dev
            .capture_streaming(&cfg, Some(live_store), cancel, None)
            .await
            .expect("16ch @ 20 MHz 3s live capture under GUI read contention must succeed");
        reader_stop.store(true, Ordering::Relaxed);
        let (queries, max_us) = reader.join().unwrap();
        println!(
            "PASS live contention: {} Sa, {} GUI batch queries, max 16ch query = {:.2} ms",
            store.sample_count(),
            queries,
            max_us as f64 / 1000.0
        );
        assert_eq!(store.sample_count(), (60_000_000 + 1023) & !1023);
        assert!(max_us < 100_000, "live 16ch query took too long: {max_us} us");
    }

    // 2. Mid-stream cancellation after 300ms + immediate re-capture!
    {
        let mut dev = drv.open(&dev_id).await.unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(350)).await;
            cancel_bg.store(true, Ordering::Relaxed);
        });
        let cfg = CaptureConfig {
            sample_rate: 10_000_000,
            sample_count: 50_000_000,
            mode: CaptureMode::Stream,
            enabled_channels: (0..16).collect(),
            ..CaptureConfig::default()
        };
        let partial = dev
            .capture_streaming(&cfg, None, cancel, None)
            .await
            .expect("mid-stream cancel should return partial captured samples");
        println!("PASS mid-stream cancel: kept {} partial samples", partial.sample_count());
        assert!(partial.sample_count() > 0 && partial.sample_count() < 50_000_000);

        // Immediately start another full capture on the same device!
        let next = dev
            .capture(&CaptureConfig {
                sample_rate: 10_000_000,
                sample_count: 200_000,
                mode: CaptureMode::Stream,
                enabled_channels: (0..16).collect(),
                ..CaptureConfig::default()
            })
            .await
            .expect("immediate recovery after mid-stream cancel must succeed");
        assert_eq!(next.sample_count(), 200_704);
        println!("PASS immediate post-cancel recovery: {} Sa", next.sample_count());
    }

    // 3. Buffer Mode < 1024 samples returns 1024 aligned samples (not 0!)
    {
        let mut dev = drv.open(&dev_id).await.unwrap();
        let store = dev
            .capture(&CaptureConfig {
                sample_rate: 10_000_000,
                sample_count: 512,
                mode: CaptureMode::Buffer,
                enabled_channels: (0..16).collect(),
                ..CaptureConfig::default()
            })
            .await
            .expect("sub-1024 buffer capture must succeed");
        assert_eq!(store.sample_count(), 1024);
        println!("PASS sub-1024 buffer capture: {} Sa", store.sample_count());
    }

    // 4. Long Buffer Mode capture (4s @ 50 kHz) with short trigger_timeout_ms=2000 succeeds!
    {
        let mut dev = drv.open(&dev_id).await.unwrap();
        let mut options = std::collections::BTreeMap::new();
        options.insert("trigger_timeout_ms".into(), serde_json::json!(2000));
        let store = dev
            .capture(&CaptureConfig {
                sample_rate: 50_000,
                sample_count: 200_000,
                mode: CaptureMode::Buffer,
                enabled_channels: (0..16).collect(),
                options,
                ..CaptureConfig::default()
            })
            .await
            .expect("4s buffer capture with 2s trigger timeout must include expected fill time");
        assert_eq!(store.sample_count(), 200_704);
        println!("PASS long buffer timeout math: {} Sa", store.sample_count());
    }
}

#[tokio::test]
async fn sim_continuous_mode_validation_memory_limit_and_user_cancel() {
    use super::protocol::MAX_DSLOGIC_STREAM_SAMPLES;
    use std::sync::atomic::AtomicBool;

    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();

    // 1. Continuous mode rejected in Buffer mode.
    assert!(DsLogicCapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 1_000_000,
            mode: CaptureMode::Buffer,
            continuous: true,
            ..CaptureConfig::default()
        }
    )
    .is_err());

    // 2. Finite sample_count exceeding MAX_DSLOGIC_STREAM_SAMPLES rejected.
    assert!(DsLogicCapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 20_000_000,
            sample_count: MAX_DSLOGIC_STREAM_SAMPLES + 1024,
            mode: CaptureMode::Stream,
            ..CaptureConfig::default()
        }
    )
    .is_err());

    // 3. Continuous mode sets FPGA sample counter to MAX_DSLOGIC_STREAM_SAMPLES.
    let plan = DsLogicCapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 10_000_000,
            sample_count: 0,
            mode: CaptureMode::Stream,
            enabled_channels: vec![0, 1],
            continuous: true,
            memory_limit_bytes: Some(512),
            ..CaptureConfig::default()
        },
    )
    .unwrap();
    assert!(plan.continuous);
    assert_eq!(plan.actual_samples, MAX_DSLOGIC_STREAM_SAMPLES);
    let cnt_units = ((plan.setting.cnt_h as u64) << 16) | (plan.setting.cnt_l as u64);
    assert_eq!(cnt_units << 4, MAX_DSLOGIC_STREAM_SAMPLES);

    // 4. Memory limit stops continuous stream cleanly and preserves already-captured samples.
    let block = vec![0xAAu8; 256]; // 256 bytes = 1024 samples x 2ch
    let mut script = VecDeque::new();
    script.push_back(BulkInEvent::Data(make_trigger_header(TRIG_CHECKID, 0, 0, false)));
    script.push_back(BulkInEvent::Data(block.clone()));
    script.push_back(BulkInEvent::Data(block.clone()));
    script.push_back(BulkInEvent::Data(block.clone())); // triggers memory_limit_bytes=512
    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        bulk_in_script: script,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim);
    ctrl.initialize_hardware().await.unwrap();
    let store = ctrl.run_capture(&plan).await.unwrap();
    assert_eq!(store.stop_reason(), Some("memory_limit"));
    assert_eq!(store.sample_count(), 2048);
    assert_eq!(store.used_bytes(), 512);

    // 5. User cancel stops continuous stream cleanly and preserves partial samples.
    let plan_cancel = DsLogicCapturePlan::build(
        profile,
        &CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 0,
            mode: CaptureMode::Stream,
            enabled_channels: vec![0, 1],
            continuous: true,
            ..CaptureConfig::default()
        },
    )
    .unwrap();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let mut cancel_script = VecDeque::new();
    cancel_script.push_back(BulkInEvent::Data(make_trigger_header(TRIG_CHECKID, 0, 0, false)));
    cancel_script.push_back(BulkInEvent::Data(block));
    struct CancelAfterFirstPacket {
        inner: MockDsLogicTransport,
        flag: Arc<AtomicBool>,
        data_packets: usize,
    }
    #[async_trait]
    impl DslTransport for CancelAfterFirstPacket {
        async fn control_out(&self, r: u8, d: &[u8]) -> Result<()> {
            self.inner.control_out(r, d).await
        }
        async fn control_in(&self, r: u8, l: u16) -> Result<Vec<u8>> {
            self.inner.control_in(r, l).await
        }
        async fn bulk_out(&mut self, d: &[u8]) -> Result<()> {
            self.inner.bulk_out(d).await
        }
        fn submit_bulk_in(&mut self, l: usize) {
            self.inner.submit_bulk_in(l);
        }
        fn pending_bulk_in(&self) -> usize {
            self.inner.pending_bulk_in()
        }
        async fn next_bulk_in(&mut self, t: Duration) -> BulkInEvent {
            let ev = self.inner.next_bulk_in(t).await;
            if matches!(ev, BulkInEvent::Data(_)) {
                self.data_packets += 1;
                // Packet #1 is header, packet #2 is first data chunk.
                if self.data_packets >= 2 {
                    self.flag.store(true, std::sync::atomic::Ordering::Relaxed);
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
    let sim2 = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        bulk_in_script: cancel_script,
        ..SimState::default()
    });
    let mut ctrl2 = DsLogicController::new(
        profile,
        CancelAfterFirstPacket {
            inner: sim2,
            flag: Arc::clone(&cancel_flag),
            data_packets: 0,
        },
    );
    ctrl2.initialize_hardware().await.unwrap();
    let partial = ctrl2
        .run_capture_with_control(&plan_cancel, None, Some(cancel_flag), None)
        .await
        .unwrap();
    assert_eq!(partial.stop_reason(), Some("user_stopped"));
    assert_eq!(partial.sample_count(), 1024);
}



// ── Partial captures survive a late transport failure ─────────────────────────

/// Run a 2-channel, 8192-sample stream capture whose Bulk IN script is: trigger header,
/// `good_packets` 512-byte data packets (2048 samples each), then `tail`.
async fn run_stream_capture_with_tail(
    good_packets: usize,
    tail: Vec<BulkInEvent>,
    sys_overflow: bool,
    header: Vec<u8>,
) -> (
    Result<bus_badger_core::CaptureStore>,
    MockDsLogicTransport,
    Vec<String>,
    Vec<u64>,
) {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let cfg = CaptureConfig {
        sample_rate: 20_000_000,
        sample_count: 8192,
        mode: CaptureMode::Stream,
        enabled_channels: vec![0, 1],
        ..CaptureConfig::default()
    };
    let plan = DsLogicCapturePlan::build(profile, &cfg).unwrap();
    assert_eq!(plan.actual_samples, 8192);

    // 32 words per channel per packet -> 2 * 32 * 8 = 512 bytes = 2048 samples.
    let ch0: Vec<u64> = (0..32).map(|i| 0x0123_4567_89AB_CDEF ^ (i as u64)).collect();
    let ch1: Vec<u64> = (0..32).map(|i| 0xF0F0_0F0F_AAAA_5555 ^ ((i as u64) << 16)).collect();
    let packet = encode_cross_data(&[ch0.clone(), ch1]);
    assert_eq!(packet.len(), 512);

    let mut script = VecDeque::new();
    script.push_back(BulkInEvent::Data(header));
    for _ in 0..good_packets {
        script.push_back(BulkInEvent::Data(packet.clone()));
    }
    script.extend(tail);

    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        sys_overflow,
        bulk_in_script: script,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim.clone());
    ctrl.initialize_hardware().await.unwrap();
    let res = ctrl.run_capture(&plan).await;
    let warnings = ctrl.take_capture_warnings();
    (res, sim, warnings, ch0)
}

fn assert_partial_capture(
    res: Result<bus_badger_core::CaptureStore>,
    sim: &MockDsLogicTransport,
    expected_stop: &str,
    expected_samples: u64,
    ch0: &[u64],
) {
    let store = res.unwrap_or_else(|e| {
        panic!("a late failure must not discard acquired samples, got error: {e}")
    });
    assert_eq!(store.stop_reason(), Some(expected_stop));
    assert_eq!(store.sample_count(), expected_samples);
    // The samples acquired before the failure are intact, not zero-filled.
    for idx in [0u64, 1, 63, 64, 1000, expected_samples - 1] {
        let word = &ch0[((idx % 2048) / 64) as usize];
        assert_eq!(store.sample_at(0, idx).unwrap(), ((word >> (idx % 64)) & 1) as u8);
    }
    let s = sim.state();
    // The device is still aborted and drained so the next capture starts clean.
    assert!(s.ctr0_writes.contains(&BM_FORCE_RDY));
    assert_eq!(s.stop_count, 2);
    assert!(s.cancelled);
}

#[tokio::test]
async fn sim_mid_data_bulk_in_error_returns_partial_capture_with_usb_error_stop_reason() {
    let header = make_trigger_header(TRIG_CHECKID, 0, 0, false);
    let (res, sim, warnings, ch0) = run_stream_capture_with_tail(
        2,
        vec![BulkInEvent::Error("EP 0x86 STALL".into())],
        false,
        header,
    )
    .await;
    assert_partial_capture(res, &sim, "usb_error", 4096, &ch0);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("EP 0x86 STALL"), "{warnings:?}");
    assert!(warnings[0].contains("4096 of 8192"), "{warnings:?}");
}

#[tokio::test]
async fn sim_mid_data_timeout_returns_partial_capture_with_usb_timeout_stop_reason() {
    let header = make_trigger_header(TRIG_CHECKID, 0, 0, false);
    let (res, sim, warnings, ch0) =
        run_stream_capture_with_tail(1, vec![BulkInEvent::Timeout], false, header).await;
    assert_partial_capture(res, &sim, "usb_timeout", 2048, &ch0);
    assert!(warnings[0].contains("timed out"), "{warnings:?}");
}

#[tokio::test]
async fn sim_mid_data_stream_overflow_returns_partial_capture_with_overflow_stop_reason() {
    let header = make_trigger_header(TRIG_CHECKID, 0, 0, false);
    let (res, sim, warnings, ch0) =
        run_stream_capture_with_tail(3, vec![BulkInEvent::Timeout], true, header).await;
    assert_partial_capture(res, &sim, "stream_overflow", 6144, &ch0);
    assert!(warnings[0].contains("overflow"), "{warnings:?}");
}

#[tokio::test]
async fn sim_mid_data_unplug_returns_partial_capture_with_disconnected_stop_reason() {
    let header = make_trigger_header(TRIG_CHECKID, 0, 0, false);
    let (res, sim, warnings, ch0) = run_stream_capture_with_tail(
        1,
        vec![BulkInEvent::Disconnected("device disconnected".into())],
        false,
        header,
    )
    .await;
    // BM_FORCE_RDY / STOP are still attempted (they simply fail on a real unplugged device).
    assert_partial_capture(res, &sim, "device_disconnected", 2048, &ch0);
    assert!(warnings[0].contains("disconnected"), "{warnings:?}");
}

#[tokio::test]
async fn sim_failure_before_any_sample_is_still_an_error() {
    for tail in [
        BulkInEvent::Error("EP 0x86 STALL".into()),
        BulkInEvent::Disconnected("device disconnected".into()),
        BulkInEvent::Timeout,
    ] {
        let header = make_trigger_header(TRIG_CHECKID, 0, 0, false);
        let (res, sim, warnings, _) =
            run_stream_capture_with_tail(0, vec![tail.clone()], false, header).await;
        let err = res.err().unwrap_or_else(|| panic!("{tail:?} with no samples must be an error"));
        assert!(matches!(err, DriverError::Hardware(_)), "{err}");
        assert!(warnings.is_empty());
        assert!(sim.state().ctr0_writes.contains(&BM_FORCE_RDY));
    }
}

#[tokio::test]
async fn sim_trigger_position_is_bounds_checked_against_the_capture() {
    // In range: recorded as before.
    let (res, _, warnings, _) = run_stream_capture_with_tail(
        4,
        vec![],
        false,
        make_trigger_header(TRIG_CHECKID, 8191, 0, true),
    )
    .await;
    let store = res.unwrap();
    assert_eq!(store.sample_count(), 8192);
    assert_eq!(store.trigger_sample(), Some(8191));
    assert_eq!(store.stop_reason(), None);
    assert!(warnings.is_empty());

    // One past the end, and a wild value off the wire: no marker, and a warning says why.
    for bad_pos in [8192u32, u32::MAX] {
        let (res, _, warnings, _) = run_stream_capture_with_tail(
            4,
            vec![],
            false,
            make_trigger_header(TRIG_CHECKID, bad_pos, 0, true),
        )
        .await;
        let store = res.unwrap();
        assert_eq!(store.sample_count(), 8192);
        assert_eq!(store.trigger_sample(), None, "real_pos {bad_pos} is outside the capture");
        assert!(warnings.iter().any(|w| w.contains("trigger position")), "{warnings:?}");
    }

    // In range for the planned capture, but the capture was cut short before reaching it.
    let (res, _, warnings, _) = run_stream_capture_with_tail(
        1,
        vec![BulkInEvent::Error("EP 0x86 STALL".into())],
        false,
        make_trigger_header(TRIG_CHECKID, 5000, 0, true),
    )
    .await;
    let store = res.unwrap();
    assert_eq!(store.sample_count(), 2048);
    assert_eq!(store.trigger_sample(), None);
    assert!(warnings.iter().any(|w| w.contains("before the trigger position")), "{warnings:?}");
}

// ── Pre-trigger limits and the wait for the trigger ───────────────────────────

fn triggered_config(mode: CaptureMode, sample_count: u64, ratio: f32) -> CaptureConfig {
    CaptureConfig {
        sample_rate: 1_000_000,
        sample_count,
        mode,
        enabled_channels: vec![0, 1],
        trigger: Some(TriggerSpec {
            stages: vec![TriggerStage {
                conditions: BTreeMap::from([(0, TriggerCondition::Rising)]),
                repeat_count: 1,
            }],
            pre_trigger_ratio: ratio,
        }),
        ..CaptureConfig::default()
    }
}

#[test]
fn fewer_channels_than_the_device_has_are_reported_unless_chosen() {
    let warnings = |pid: u16, mode: CaptureMode, sample_rate: u64, channels: Vec<usize>| {
        let cfg = CaptureConfig {
            sample_rate,
            sample_count: 1024,
            mode,
            enabled_channels: channels,
            ..CaptureConfig::default()
        };
        let profile = lookup_profile(DS_VENDOR_ID, pid).unwrap();
        DsLogicCapturePlan::build(profile, &cfg).unwrap().warnings
    };
    let reduced = warnings(0x0029, CaptureMode::Stream, 100_000_000, vec![]);
    assert_eq!(reduced.len(), 1, "{reduced:?}");
    assert!(reduced[0].contains("Only channels 0 to 2 of 16"), "{reduced:?}");
    assert!(reduced[0].contains("from 50000 to 20000000 Hz"), "{reduced:?}");
    let plus = warnings(0x0020, CaptureMode::Buffer, 400_000_000, vec![]);
    assert!(plus[0].contains("in buffer mode"), "{plus:?}");
    assert!(plus[0].contains("from 50000 to 100000000 Hz"), "{plus:?}");

    assert!(warnings(0x0029, CaptureMode::Stream, 100_000_000, vec![0, 1, 2]).is_empty());
    assert!(warnings(0x0029, CaptureMode::Stream, 20_000_000, vec![]).is_empty());
    assert!(warnings(0x0029, CaptureMode::Buffer, 100_000_000, vec![]).is_empty());
}

#[test]
fn a_threshold_outside_the_device_range_is_reported() {
    let build = |pid: u16, volts: Option<f32>| {
        let cfg = CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 1024,
            voltage_threshold: volts,
            ..CaptureConfig::default()
        };
        DsLogicCapturePlan::build(lookup_profile(DS_VENDOR_ID, pid).unwrap(), &cfg)
    };
    for (pid, volts, applied) in [(0x0029, 9.0, "5 V"), (0x0029, -1.0, "0 V"), (0x0031, 3.3, "2.5 V")] {
        let warnings = build(pid, Some(volts)).unwrap().warnings;
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(&format!("set to {applied} ({volts} V")), "{warnings:?}");
    }
    for volts in [None, Some(0.0), Some(1.65), Some(5.0)] {
        assert!(build(0x0029, volts).unwrap().warnings.is_empty(), "{volts:?}");
    }
    assert!(build(0x0031, Some(2.5)).unwrap().warnings.is_empty());
    assert!(build(0x0029, Some(f32::NAN)).is_err());
}

#[test]
fn pre_trigger_cap_is_reported_as_a_warning_not_applied_silently() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let build = |cfg: &CaptureConfig| DsLogicCapturePlan::build(profile, cfg).unwrap();
    let programmed = |plan: &DsLogicCapturePlan| {
        ((plan.setting.tpos_h as u64) << 16) | plan.setting.tpos_l as u64
    };

    // Stream mode: half of 20M samples requested, 10% of the memory available.
    let plan = build(&triggered_config(CaptureMode::Stream, 20_000_000, 0.5));
    let actual = programmed(&plan);
    assert!(actual <= plan.hw_channel_depth / 10 && actual + 64 > plan.hw_channel_depth / 10);
    assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
    let text = &plan.warnings[0];
    assert!(text.contains(&format!("capped at {actual} samples")), "{text}");
    assert!(text.contains("10000000 were requested"), "{text}");
    assert!(text.contains("stream mode") && text.contains("10%"), "{text}");

    // Buffer mode, RLE capture longer than the memory: 90% of the memory.
    let mut rle = triggered_config(CaptureMode::Buffer, 80_000_000, 0.8);
    rle.rle_compression = true;
    let plan = build(&rle);
    assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
    assert!(plan.warnings[0].contains("buffer mode") && plan.warnings[0].contains("90%"));

    // The ratio itself is limited to 0.9.
    let plan = build(&triggered_config(CaptureMode::Stream, 100_000, 1.0));
    assert_eq!(programmed(&plan), 90_000 / 64 * 64);
    assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
    assert!(plan.warnings[0].contains("100000 were requested"), "{:?}", plan.warnings);

    // An open-ended capture: the ratio is a share of one second, which fits here.
    let mut continuous = triggered_config(CaptureMode::Stream, 0, 0.1);
    continuous.continuous = true;
    assert!(build(&continuous).warnings.is_empty());

    // Nothing is lost (only rounded to 64 samples), or there is no trigger: no warning.
    for ratio in [0.0, 0.1, 0.333, 0.9] {
        let plan = build(&triggered_config(CaptureMode::Stream, 100_001, ratio));
        assert!(plan.warnings.is_empty(), "{ratio}: {:?}", plan.warnings);
    }
    let mut untriggered = triggered_config(CaptureMode::Stream, 20_000_000, 0.5);
    untriggered.trigger.as_mut().unwrap().stages.clear();
    assert!(build(&untriggered).warnings.is_empty());
    untriggered.trigger = None;
    assert!(build(&untriggered).warnings.is_empty());
}

/// Delivers nothing for `quiet`, like a device whose trigger has not fired, then plays the
/// inner transport's script.
struct QuietAtFirst {
    inner: MockDsLogicTransport,
    quiet: Duration,
    since: Option<std::time::Instant>,
}

#[async_trait]
impl DslTransport for QuietAtFirst {
    async fn control_out(&self, r: u8, d: &[u8]) -> Result<()> {
        self.inner.control_out(r, d).await
    }
    async fn control_in(&self, r: u8, l: u16) -> Result<Vec<u8>> {
        self.inner.control_in(r, l).await
    }
    async fn bulk_out(&mut self, d: &[u8]) -> Result<()> {
        self.inner.bulk_out(d).await
    }
    fn submit_bulk_in(&mut self, l: usize) {
        self.inner.submit_bulk_in(l);
    }
    fn pending_bulk_in(&self) -> usize {
        self.inner.pending_bulk_in()
    }
    async fn next_bulk_in(&mut self, t: Duration) -> BulkInEvent {
        let elapsed = self.since.get_or_insert_with(std::time::Instant::now).elapsed();
        if elapsed < self.quiet && !self.inner.state().cancelled {
            tokio::time::sleep(t.min(self.quiet - elapsed)).await;
            return BulkInEvent::Timeout;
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

async fn quiet_controller(
    quiet: Duration,
    script: Vec<BulkInEvent>,
) -> (DsLogicController<QuietAtFirst>, MockDsLogicTransport) {
    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        bulk_in_script: script.into(),
        ..SimState::default()
    });
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let mut ctrl = DsLogicController::new(
        profile,
        QuietAtFirst {
            inner: sim.clone(),
            quiet,
            since: None,
        },
    );
    ctrl.initialize_hardware().await.unwrap();
    (ctrl, sim)
}

#[tokio::test]
async fn sim_trigger_timeout_zero_waits_until_the_trigger_a_cancel_or_a_fault() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let with_timeout = |mut cfg: CaptureConfig, ms: u64| {
        cfg.options.insert("trigger_timeout_ms".into(), serde_json::json!(ms));
        DsLogicCapturePlan::build(profile, &cfg).unwrap()
    };
    // The ratio is over the limit, to see the plan's warning come out of the controller.
    let config = triggered_config(CaptureMode::Stream, 1024, 1.0);
    let forever = with_timeout(config.clone(), 0);
    let one_second = with_timeout(config.clone(), 1_000);
    // Longer than the one second that 0 used to mean.
    let quiet = Duration::from_millis(1_400);
    let header = || BulkInEvent::Data(make_trigger_header(TRIG_CHECKID, 64, 0, true));
    let fires = || vec![header(), BulkInEvent::Data(vec![0x55; 256])];

    let late_trigger = async {
        for cancel in [None, Some(Arc::new(AtomicBool::new(false)))] {
            let (mut ctrl, _) = quiet_controller(quiet, fires()).await;
            let store = ctrl
                .run_capture_with_control(&forever, None, cancel, None)
                .await
                .unwrap();
            assert_eq!(store.sample_count(), 1024);
            assert_eq!(store.trigger_sample(), Some(64));
            let warnings = ctrl.take_capture_warnings();
            assert_eq!(warnings, forever.warnings);
            assert_eq!(warnings.len(), 1);
        }
    };
    let limited = async {
        let (mut ctrl, _) = quiet_controller(quiet, fires()).await;
        let flag = Arc::new(AtomicBool::new(false));
        let err = ctrl
            .run_capture_with_control(&one_second, None, Some(flag), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out after 1000 ms"), "{err}");
    };
    let cancelled = async {
        let (mut ctrl, sim) = quiet_controller(Duration::from_secs(60), vec![]).await;
        let flag = Arc::new(AtomicBool::new(false));
        let run = ctrl.run_capture_with_control(&forever, None, Some(flag.clone()), None);
        let cancel = async {
            tokio::time::sleep(quiet).await;
            flag.store(true, Ordering::Relaxed);
            std::time::Instant::now()
        };
        let (res, cancelled_at) = tokio::join!(run, cancel);
        assert!(res.unwrap_err().to_string().contains("cancelled by user"));
        assert!(cancelled_at.elapsed() < Duration::from_secs(1));
        // The device is disarmed again.
        assert!(sim.state().ctr0_writes.contains(&BM_FORCE_RDY));
        assert_eq!(sim.state().stop_count, 2);
    };
    let faults = async {
        for fault in [
            BulkInEvent::Disconnected("unplugged".into()),
            BulkInEvent::Error("EP 0x86 STALL".into()),
        ] {
            let (mut ctrl, _) = quiet_controller(Duration::from_millis(200), vec![fault]).await;
            let flag = Arc::new(AtomicBool::new(false));
            let err = ctrl
                .run_capture_with_control(&forever, None, Some(flag), None)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("header transfer failed"), "{err}");
        }
    };
    let stall_after_trigger = async {
        // The data timeout still applies once the trigger has fired.
        let (mut ctrl, _) = quiet_controller(Duration::ZERO, vec![header()]).await;
        let err = ctrl.run_capture(&forever).await.unwrap_err();
        assert!(err.to_string().contains("data transfer timed out"), "{err}");
    };
    let no_trigger = async {
        // Without a trigger there is nothing to wait for: a dead device is still noticed.
        let plan = with_timeout(CaptureConfig { trigger: None, ..config.clone() }, 0);
        let (mut ctrl, _) = quiet_controller(Duration::ZERO, vec![]).await;
        let err = ctrl.run_capture(&plan).await.unwrap_err();
        assert!(err.to_string().contains("timed out after 30000 ms"), "{err}");
    };
    tokio::join!(late_trigger, limited, cancelled, faults, stall_after_trigger, no_trigger);
}

#[test]
fn trigger_timeout_option_accepts_json_integers_only() {
    use crate::usb_common::trigger_timeout_option;
    use serde_json::json;

    let parse = |value: Option<serde_json::Value>| {
        let mut cfg = CaptureConfig::default();
        if let Some(value) = value {
            cfg.options.insert("trigger_timeout_ms".into(), value);
        }
        trigger_timeout_option(&cfg)
    };
    assert_eq!(parse(Some(json!(0))), 0);
    assert_eq!(parse(Some(json!(5_000))), 5_000);
    for ignored in [json!("0"), json!("5000"), json!(0.0), json!(5000.0), json!(-1), json!(null)] {
        assert_eq!(parse(Some(ignored.clone())), 30_000, "{ignored}");
    }
    assert_eq!(parse(None), 30_000);
}

/// Run a buffer capture of which the device reports `remain_cnt` samples unstored.
async fn capture_with_remain_cnt(
    rle: bool,
    sample_count: u64,
    remain_cnt: u64,
) -> (CaptureStore, Vec<String>) {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let cfg = CaptureConfig {
        sample_rate: 100_000_000,
        sample_count,
        mode: CaptureMode::Buffer,
        enabled_channels: vec![0, 1, 2, 3],
        rle_compression: rle,
        ..CaptureConfig::default()
    };
    let plan = DsLogicCapturePlan::build(profile, &cfg).unwrap();
    let valid_words = ((plan.actual_samples - remain_cnt) / 64) as usize;
    let payload = encode_cross_data(&vec![vec![0x5555_5555_5555_5555u64; valid_words]; 4]);
    let script = VecDeque::from([
        BulkInEvent::Data(make_trigger_header(TRIG_CHECKID, 0, remain_cnt, false)),
        BulkInEvent::Data(payload),
    ]);
    let sim = MockDsLogicTransport::new(SimState {
        fpga_done: true,
        bulk_in_script: script,
        ..SimState::default()
    });
    let mut ctrl = DsLogicController::new(profile, sim);
    ctrl.initialize_hardware().await.unwrap();
    let store = ctrl.run_capture(&plan).await.unwrap();
    let warnings = ctrl.take_capture_warnings();
    (store, warnings)
}

#[tokio::test]
async fn sim_rle_capture_that_fills_the_device_memory_says_it_is_short() {
    let (store, warnings) = capture_with_remain_cnt(true, 8192, 4096).await;
    assert_eq!(store.sample_count(), 4096);
    assert_eq!(store.stop_reason(), Some(stop_reason::SHORT_CAPTURE));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("4096 of the 8192"), "{warnings:?}");
    assert!(warnings[0].contains("RLE"), "{warnings:?}");
}

#[tokio::test]
async fn sim_short_capture_without_rle_does_not_blame_compression() {
    let (store, warnings) = capture_with_remain_cnt(false, 8192, 4096).await;
    assert_eq!(store.stop_reason(), Some(stop_reason::SHORT_CAPTURE));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(!warnings[0].contains("RLE"), "{warnings:?}");
}

#[tokio::test]
async fn sim_full_buffer_capture_has_no_stop_reason() {
    // The hardware counts in units of 1024 samples, so 7000 are captured as 7168.
    for (sample_count, captured) in [(8192, 8192), (7000, 7168)] {
        let (store, warnings) = capture_with_remain_cnt(true, sample_count, 0).await;
        assert_eq!(store.sample_count(), captured);
        assert_eq!(store.stop_reason(), None);
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}

#[test]
fn driver_switches_accept_every_form_a_client_can_send() {
    use super::protocol::{CLK_EDGE_BIT, CLK_TYPE_BIT, FILTER_BIT, INT_TEST_BIT};
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let mode_word = |key: &str, value: &serde_json::Value| {
        let cfg = CaptureConfig {
            sample_rate: 1_000_000,
            sample_count: 2048,
            mode: CaptureMode::Buffer,
            options: [(key.to_string(), value.clone())].into_iter().collect(),
            ..CaptureConfig::default()
        };
        DsLogicCapturePlan::build(profile, &cfg).map(|plan| plan.setting.mode)
    };
    for (key, bit) in [
        ("filter", FILTER_BIT),
        ("filter_1t", FILTER_BIT),
        ("external_clock", CLK_TYPE_BIT),
        ("internal_test", INT_TEST_BIT),
    ] {
        // The CLI turns `key=1` into a number and `key=true` into a bool.
        for on in [json!(1), json!(1.0), json!(true), json!("1"), json!("TRUE")] {
            assert_ne!(mode_word(key, &on).unwrap() & (1 << bit), 0, "{key}={on}");
        }
        for off in [json!(0), json!(0.0), json!(false), json!("0"), json!("false"), json!(null)] {
            assert_eq!(mode_word(key, &off).unwrap() & (1 << bit), 0, "{key}={off}");
        }
        for bad in [json!("2t"), json!(2), json!(0.5), json!([])] {
            let err = mode_word(key, &bad).unwrap_err().to_string();
            assert!(err.contains(key), "{key}={bad}: {err}");
        }
    }
    assert_ne!(mode_word("filter", &json!("1T")).unwrap() & (1 << FILTER_BIT), 0);
    assert_eq!(mode_word("filter", &json!("none")).unwrap() & (1 << FILTER_BIT), 0);

    for (edge, bit) in [(json!("Falling"), 1), (json!("rising"), 0), (json!(null), 0)] {
        assert_eq!((mode_word("clock_edge", &edge).unwrap() >> CLK_EDGE_BIT) & 1, bit, "{edge}");
    }
    for bad in [json!("fall"), json!(1), json!(true)] {
        assert!(mode_word("clock_edge", &bad).unwrap_err().to_string().contains("clock_edge"));
    }
}

#[test]
fn continuous_pre_trigger_is_a_share_of_one_second() {
    let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
    let plan_for = |pre_trigger_ratio: f32, sample_rate: u64| {
        let cfg = CaptureConfig {
            sample_rate,
            sample_count: 0,
            continuous: true,
            mode: CaptureMode::Stream,
            enabled_channels: vec![0, 1, 2, 3],
            trigger: Some(TriggerSpec {
                stages: vec![TriggerStage {
                    conditions: [(0, TriggerCondition::Rising)].into_iter().collect(),
                    repeat_count: 1,
                }],
                pre_trigger_ratio,
            }),
            ..CaptureConfig::default()
        };
        DsLogicCapturePlan::build(profile, &cfg).unwrap()
    };
    let position = |plan: &DsLogicCapturePlan| {
        (u64::from(plan.setting.tpos_h) << 16) | u64::from(plan.setting.tpos_l)
    };

    // 25% of one second at 1 MHz, in whole 64-sample units.
    let plan = plan_for(0.25, 1_000_000);
    assert_eq!(position(&plan), 250_000 / 64 * 64);
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);

    // More than the on-board memory can hold is capped, and the warning gives the
    // position that was really programmed.
    let plan = plan_for(0.9, 50_000_000);
    assert!(position(&plan) < 45_000_000);
    assert!(
        plan.warnings.iter().any(|w| w.contains(&format!("capped at {} samples", position(&plan)))),
        "{:?}",
        plan.warnings
    );
    assert!(plan.warnings[0].contains("the sample rate"), "{:?}", plan.warnings);
}
