//! Pure-Rust driver for DreamSourceLab DSLogic U2Basic & DSLogic Plus logic analyzers.
//!
//! Uses `nusb` (native WinUSB / IOKit / usbfs) with zero `libusb` C dependencies,
//! MIT-licensed FPGA bitstreams from DreamSourceLab/DSView, and zero-transpose
//! planar 64-sample/word ingest directly into `CaptureStore`.

pub mod profiles;
pub mod protocol;
pub mod usb;
#[cfg(test)]
mod sim_tests;

use async_trait::async_trait;
use bus_badger_core::CaptureStore;
use bus_badger_driver_api::{
    CaptureConfig, CaptureProgressCallback, DeviceDiagnostic, DeviceInfo, DiagnosticCheck,
    LogicDevice, LogicDriver, Result, UsbId,
};
use protocol::DsLogicCapturePlan;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;
use usb::{bitstream_fix, probe_dslogic_access, scan_dslogic_devices, DsLogicUsbHandle};

/// Hardware driver factory for DreamSourceLab DSLogic U2Basic (Rev 1/2/3) & DSLogic Plus (Rev 1/2/3).
pub struct DsLogicDriver;

#[async_trait]
impl LogicDriver for DsLogicDriver {
    fn id(&self) -> &'static str {
        "dslogic"
    }

    fn name(&self) -> &'static str {
        "DreamSourceLab DSLogic"
    }

    fn description(&self) -> &'static str {
        "Pure-Rust nusb driver for DSLogic U2Basic (0x0029/0x0031/0x0035) and DSLogic Plus (0x0020/0x0030/0x0034)"
    }

    async fn scan(&self) -> Result<Vec<DeviceInfo>> {
        scan_dslogic_devices().await
    }

    async fn open(&self, device_id: &str) -> Result<Box<dyn LogicDevice>> {
        let (handle, info) = DsLogicUsbHandle::open(device_id).await?;
        Ok(Box::new(DsLogicDevice {
            info,
            handle: Mutex::new(handle),
        }))
    }

    async fn probe_access(&self, device: &DeviceInfo) -> DeviceDiagnostic {
        probe_dslogic_access(device).await
    }

    /// Every supported revision needs its FPGA bitstream on the host, attached or not.
    fn host_checks(&self) -> Vec<DiagnosticCheck> {
        profiles::DSLOGIC_PROFILES
            .iter()
            .map(|p| match profiles::load_bitstream(p.fpga_bitstream) {
                Ok(bytes) => DiagnosticCheck {
                    id: format!("bitstream:{:04x}:{:04x}", p.vid, p.pid),
                    ok: true,
                    detail: format!(
                        "{} ({}): FPGA bitstream `{}` available ({} bytes)",
                        p.model,
                        p.revision,
                        p.fpga_bitstream,
                        bytes.len()
                    ),
                    fix: None,
                },
                Err(e) => DiagnosticCheck {
                    id: format!("bitstream:{:04x}:{:04x}", p.vid, p.pid),
                    ok: false,
                    detail: format!(
                        "{} ({}): FPGA bitstream `{}` is missing: {e}",
                        p.model, p.revision, p.fpga_bitstream
                    ),
                    fix: Some(bitstream_fix(p.fpga_bitstream)),
                },
            })
            .collect()
    }

    fn usb_ids(&self) -> Vec<UsbId> {
        profiles::DSLOGIC_PROFILES
            .iter()
            .map(|p| UsbId {
                vid: p.vid,
                pid: p.pid,
                label: format!("{} {} ({})", p.vendor, p.model, p.revision),
            })
            .collect()
    }
}

/// Active handle to an opened DSLogic analyzer.
pub struct DsLogicDevice {
    info: DeviceInfo,
    handle: Mutex<DsLogicUsbHandle>,
}

#[async_trait]
impl LogicDevice for DsLogicDevice {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    async fn capture(&mut self, config: &CaptureConfig) -> Result<CaptureStore> {
        let mut handle = self.handle.lock().await;
        let plan = DsLogicCapturePlan::build(handle.profile(), config)?;
        handle.run_capture(&plan).await
    }

    async fn capture_streaming(
        &mut self,
        config: &CaptureConfig,
        live_store: Option<Arc<RwLock<CaptureStore>>>,
        cancel: Arc<AtomicBool>,
        on_progress: Option<CaptureProgressCallback>,
    ) -> Result<CaptureStore> {
        let mut handle = self.handle.lock().await;
        let plan = DsLogicCapturePlan::build(handle.profile(), config)?;
        handle
            .run_capture_with_control(&plan, live_store, Some(cancel), on_progress)
            .await
    }

    fn take_capture_warnings(&mut self) -> Vec<String> {
        self.handle.get_mut().take_capture_warnings()
    }
}

#[cfg(test)]
mod tests {
    use super::profiles::{load_bitstream, lookup_profile, DS_VENDOR_ID};
    use super::protocol::{
        encode_ctl_rd_pre, encode_ctl_wr, encode_trigger_stage, CrossDataUnpacker,
        DsLogicCapturePlan, TriggerPosHeader, DSL_CTL_HW_STATUS, DSL_CTL_I2C_REG,
        DSL_SETTING_BYTE_LEN, HALF_MODE_BIT, QUAR_MODE_BIT, RLE_MODE_BIT, SLOW_ACQ_BIT,
        STREAM_MODE_BIT, TRIG_CHECKID, TRIG_EN_BIT, VTH_ADDR,
    };
    use bus_badger_core::{TriggerCondition, TriggerSpec, TriggerStage};
    use bus_badger_driver_api::{CaptureConfig, CaptureMode};
    use std::collections::BTreeMap;

    #[test]
    fn vth_dac_matches_dsview_spartan6_and_pango_formulas() {
        let u2_rev1 = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
        let u2_rev2 = lookup_profile(DS_VENDOR_ID, 0x0031).unwrap();

        // Spartan-6: (1.0 / 3.3) * (1.5 / 2.5) * 255 = 46.36 -> 46
        assert_eq!(u2_rev1.vth_to_dac(1.0), (1.0, 46));
        // Spartan-6: (1.65 / 3.3) * (1.5 / 2.5) * 255 = 76.5 -> 76
        assert_eq!(u2_rev1.vth_to_dac(1.65), (1.65, 76));
        // Spartan-6: (5.0 / 3.3) * (1.5 / 2.5) * 255 = 231.8 -> 231
        assert_eq!(u2_rev1.vth_to_dac(5.0), (5.0, 231));
        // Clamping above max
        assert_eq!(u2_rev1.vth_to_dac(9.0), (5.0, 231));

        // PGL12: (1.0 / 3.3) * (1.0 / 2.0) * 255 = 38.63 -> 38
        assert_eq!(u2_rev2.vth_to_dac(1.0), (1.0, 38));
        // PGL12 clamps at 2.5 V: (2.5 / 3.3) * 0.5 * 255 = 96.59 -> 96
        assert_eq!(u2_rev2.vth_to_dac(3.3), (2.5, 96));
    }

    #[test]
    fn ctl_header_framing_is_packed_little_endian() {
        let wr = encode_ctl_wr(DSL_CTL_I2C_REG, VTH_ADDR as u16, &[0x2E]).unwrap();
        assert_eq!(wr, vec![DSL_CTL_I2C_REG, VTH_ADDR, 0x00, 1, 0x2E]);

        let rd = encode_ctl_rd_pre(DSL_CTL_HW_STATUS, 0x0102, 4);
        assert_eq!(rd, [DSL_CTL_HW_STATUS, 0x02, 0x01, 4]);
    }

    #[test]
    fn dsl_setting_exact_372_byte_wire_layout() {
        let u2 = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
        let mut conds = BTreeMap::new();
        conds.insert(0, TriggerCondition::Rising);
        conds.insert(1, TriggerCondition::High);
        conds.insert(2, TriggerCondition::Low);
        conds.insert(3, TriggerCondition::Falling);
        conds.insert(4, TriggerCondition::EitherEdge);

        let cfg = CaptureConfig {
            sample_rate: 10_000_000,
            sample_count: 100_000,
            mode: CaptureMode::Buffer,
            enabled_channels: vec![0, 1, 2, 3, 4],
            voltage_threshold: Some(1.65),
            rle_compression: true,
            trigger: Some(TriggerSpec {
                stages: vec![TriggerStage {
                    conditions: conds,
                    repeat_count: 1,
                }],
                pre_trigger_ratio: 0.2,
            }),
            options: BTreeMap::new(),
            ..CaptureConfig::default()
        };

        let plan = DsLogicCapturePlan::build(u2, &cfg).unwrap();
        let bytes = plan.setting.to_bytes();
        assert_eq!(bytes.len(), DSL_SETTING_BYTE_LEN);

        // Check sync headers at exact byte offsets 0..4 and 368..372.
        assert_eq!(&bytes[0..4], &0xF5A5_F5A5u32.to_le_bytes());
        assert_eq!(&bytes[368..372], &0xFA5A_FA5Au32.to_le_bytes());

        // Check TLV headers at exact C struct offsets.
        let u16_at = |off: usize| u16::from_le_bytes([bytes[off], bytes[off + 1]]);
        assert_eq!(u16_at(4), 0x0001); // mode_header
        assert_eq!(u16_at(8), 0x0102); // divider_header
        assert_eq!(u16_at(14), 0x0302); // count_header
        assert_eq!(u16_at(20), 0x0502); // trig_pos_header
        assert_eq!(u16_at(26), 0x0701); // trig_glb_header
        assert_eq!(u16_at(30), 0x0802); // dso_count_header
        assert_eq!(u16_at(36), 0x0A02); // ch_en_header
        assert_eq!(u16_at(42), 0x0C01); // fgain_header
        assert_eq!(u16_at(46), 0x40A0); // trig_header

        // Verify mode bits: trigger enabled, RLE enabled, Buffer mode (stream=0), not slow_acq (6250 B/ms >= 1024).
        let mode = u16_at(6);
        assert_ne!(mode & (1 << TRIG_EN_BIT), 0);
        assert_ne!(mode & (1 << RLE_MODE_BIT), 0);
        assert_eq!(mode & (1 << STREAM_MODE_BIT), 0);
        assert_eq!(mode & (1 << SLOW_ACQ_BIT), 0);

        // Divider: 100 MHz / 10 MHz = 10, pre_div = 1 -> div_l = 10, div_h = 0.
        assert_eq!(u16_at(10), 10);
        assert_eq!(u16_at(12), 0);

        // Channel enable mask: bits 0..5 = 0x001F.
        assert_eq!(u16_at(38), 0x001F);
        assert_eq!(u16_at(40), 0x0000);

        // trig_glb: (5 channels << 8) | 0 (1 stage -> 0-based 0).
        assert_eq!(u16_at(28), 0x0500);

        // Stage 0 trigger masks at offset 48 (mask0), 112 (value0), 176 (edge0).
        // ch0=R (m=0,v=1,e=1), ch1=1 (m=0,v=1,e=0), ch2=0 (m=0,v=0,e=0),
        // ch3=F (m=0,v=0,e=1), ch4=C (m=1,v=0,e=1), ch5..15=X (m=1,v=0,e=0).
        assert_eq!(u16_at(48), 0xFFF0); // mask0[0]
        assert_eq!(u16_at(112), 0x0003); // value0[0]
        assert_eq!(u16_at(176), 0x0019); // edge0[0] = bits 0, 3, 4
    }

    #[test]
    fn half_and_quarter_mode_trigger_lane_replication() {
        let mut conds = BTreeMap::new();
        conds.insert(0, TriggerCondition::Rising); // m=0, v=1, e=1
        conds.insert(2, TriggerCondition::Low); // m=0, v=0, e=0

        // Half mode (200 MHz, 8 ch): bits 0..8 duplicated into 8..16.
        // Low 8 bits: mask = 0b1111_1010 (0xFA), value = 0x01, edge = 0x01
        let (m, v, e) = encode_trigger_stage(&conds, false, true);
        assert_eq!(m, 0xFAFA);
        assert_eq!(v, 0x0101);
        assert_eq!(e, 0x0101);

        // Quarter mode (400 MHz, 4 ch): bits 0..4 replicated 4x across 16 bits.
        // Low 4 bits: mask = 0b1010 (0xA), value = 0x1, edge = 0x1
        let (m, v, e) = encode_trigger_stage(&conds, true, false);
        assert_eq!(m, 0xAAAA);
        assert_eq!(v, 0x1111);
        assert_eq!(e, 0x1111);

        // Verify DSLogic Plus sets HALF_MODE_BIT at 200 MHz and QUAR_MODE_BIT at 400 MHz.
        let plus = lookup_profile(DS_VENDOR_ID, 0x0020).unwrap();
        let plan_200 = DsLogicCapturePlan::build(
            plus,
            &CaptureConfig {
                sample_rate: 200_000_000,
                sample_count: 65_536,
                mode: CaptureMode::Buffer,
                enabled_channels: vec![0, 1, 2, 3],
                ..CaptureConfig::default()
            },
        )
        .unwrap();
        assert_ne!(plan_200.setting.mode & (1 << HALF_MODE_BIT), 0);
        assert_eq!(plan_200.setting.mode & (1 << QUAR_MODE_BIT), 0);

        let plan_400 = DsLogicCapturePlan::build(
            plus,
            &CaptureConfig {
                sample_rate: 400_000_000,
                sample_count: 65_536,
                mode: CaptureMode::Buffer,
                enabled_channels: vec![0, 1, 2, 3],
                ..CaptureConfig::default()
            },
        )
        .unwrap();
        assert_ne!(plan_400.setting.mode & (1 << QUAR_MODE_BIT), 0);
    }

    #[test]
    fn trigger_pos_header_and_buffer_mode_remain_cnt() {
        let mut raw = [0u8; 512];
        raw[0..4].copy_from_slice(&TRIG_CHECKID.to_le_bytes());
        raw[4..8].copy_from_slice(&4096u32.to_le_bytes()); // real_pos
        raw[8..12].copy_from_slice(&0x1234u32.to_le_bytes()); // ram_saddr
        raw[12..16].copy_from_slice(&2048u32.to_le_bytes()); // remain_cnt_l
        raw[16..20].copy_from_slice(&0u32.to_le_bytes()); // remain_cnt_h
        raw[20..24].copy_from_slice(&1u32.to_le_bytes()); // status (trig_hit = 1)

        let hdr = TriggerPosHeader::parse(&raw).unwrap();
        assert!(hdr.trigger_hit());
        assert_eq!(hdr.real_pos, 4096);
        assert_eq!(hdr.remain_cnt(), 2048);

        let (samples, bytes) = hdr.adjusted_buffer_counts(10_240, 4).unwrap();
        // (10240 - 2048) & !1023 = 8192 samples -> 8192 / 64 * 4 * 8 = 4096 bytes
        assert_eq!(samples, 8192);
        assert_eq!(bytes, 4096);
    }

    #[test]
    fn cross_data_unpacker_handles_arbitrary_fragmented_usb_transfers() {
        // 3 enabled hardware channels: D0, D2, D7 -> 24 bytes per 64-sample group.
        // Build 4 groups = 256 samples = 96 bytes total.
        let ch_words: Vec<[u64; 3]> = vec![
            [0xAAAA_AAAA_AAAA_AAAA, 0x0000_0000_FFFF_FFFF, 0x1234_5678_9ABC_DEF0],
            [0x5555_5555_5555_5555, 0xFFFF_0000_FFFF_0000, 0x0FED_CBA9_8765_4321],
            [0x0F0F_0F0F_0F0F_0F0F, 0x00FF_00FF_00FF_00FF, 0xDEAD_BEEF_CAFE_BABE],
            [0xF0F0_F0F0_F0F0_F0F0, 0xFF00_FF00_FF00_FF00, 0x0123_4567_89AB_CDEF],
        ];
        let mut wire = Vec::new();
        for grp in &ch_words {
            for &w in grp {
                wire.extend_from_slice(&w.to_le_bytes());
            }
        }
        // Append extra trailing junk bytes to verify target_bytes clamping.
        let target_bytes = wire.len() as u64;
        wire.extend_from_slice(&[0xFF; 19]);

        let mut unpacker = CrossDataUnpacker::new(20_000_000, &[0, 2, 7], target_bytes).unwrap();
        unpacker.set_trigger_sample(Some(64));

        // Feed in weird prime-sized chunks (7, 13, 5, 29, ...) that split u64s and channel groups!
        let mut pos = 0;
        for chunk_len in [7, 13, 5, 29, 3, 17, 11, 30] {
            if pos >= wire.len() {
                break;
            }
            let end = (pos + chunk_len).min(wire.len());
            unpacker.push_bytes(&wire[pos..end]).unwrap();
            pos = end;
        }
        assert!(unpacker.is_complete());

        let store = unpacker.finish();
        assert_eq!(store.sample_count(), 256);
        assert_eq!(store.num_channels(), 3);
        assert_eq!(store.channels()[0].name, "D0");
        assert_eq!(store.channels()[1].name, "D2");
        assert_eq!(store.channels()[2].name, "D7");
        assert_eq!(store.trigger_sample(), Some(64));

        for (blk_idx, grp) in ch_words.iter().enumerate() {
            for bit in 0..64u64 {
                let sample = (blk_idx as u64) * 64 + bit;
                for (ch, &word) in grp.iter().enumerate() {
                    let expected = ((word >> bit) & 1) as u8;
                    assert_eq!(
                        store.sample_at(ch, sample).unwrap(),
                        expected,
                        "mismatch at ch={ch} sample={sample}"
                    );
                }
            }
        }
    }

    #[test]
    fn bundled_mit_bitstreams_are_present_and_non_empty() {
        for name in [
            "DSLogicU2Basic.bin",
            "DSLogicU2Basic-pgl12.bin",
            "DSLogicU2Basic-pgl12-2.bin",
            "DSLogicPlus.bin",
            "DSLogicPlus-pgl12.bin",
            "DSLogicPlus-pgl12-2.bin",
        ] {
            let bytes = load_bitstream(name).expect("bundled bitstream should load");
            assert!(
                bytes.len() > 100_000,
                "bitstream {name} unexpectedly small ({} bytes)",
                bytes.len()
            );
        }
    }

    #[test]
    fn mode_selection_sdram_limits_and_multistage_triggers() {
        let u2 = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();

        // U2Basic Stream 100 MHz allows up to 3 channels, rejects 4 channels.
        let ok_3ch = DsLogicCapturePlan::build(
            u2,
            &CaptureConfig {
                sample_rate: 100_000_000,
                sample_count: 10_000,
                mode: CaptureMode::Stream,
                enabled_channels: vec![0, 5, 15],
                ..CaptureConfig::default()
            },
        );
        assert!(ok_3ch.is_ok());

        let err_4ch = DsLogicCapturePlan::build(
            u2,
            &CaptureConfig {
                sample_rate: 100_000_000,
                sample_count: 10_000,
                mode: CaptureMode::Stream,
                enabled_channels: vec![0, 1, 2, 3],
                ..CaptureConfig::default()
            },
        );
        assert!(err_4ch.is_err());

        // U2Basic Buffer Mode has 64 Mbit SDRAM: with 16 channels, max depth = 4,194,304 samples.
        // Without RLE, 5M samples must be rejected; with RLE, 5M samples is accepted.
        let err_buf = DsLogicCapturePlan::build(
            u2,
            &CaptureConfig {
                sample_rate: 100_000_000,
                sample_count: 5_000_000,
                mode: CaptureMode::Buffer,
                rle_compression: false,
                ..CaptureConfig::default()
            },
        );
        assert!(err_buf.is_err());

        let ok_rle = DsLogicCapturePlan::build(
            u2,
            &CaptureConfig {
                sample_rate: 100_000_000,
                sample_count: 5_000_000,
                mode: CaptureMode::Buffer,
                rle_compression: true,
                ..CaptureConfig::default()
            },
        );
        assert!(ok_rle.is_ok());

        // Multi-stage trigger (2 stages, repeat_count=3 on stage 0): trig_glb lower byte = 1.
        let mut s0 = BTreeMap::new();
        s0.insert(0, TriggerCondition::Rising);
        let mut s1 = BTreeMap::new();
        s1.insert(1, TriggerCondition::Falling);
        let plan_multi = DsLogicCapturePlan::build(
            u2,
            &CaptureConfig {
                sample_rate: 10_000_000,
                sample_count: 16_384,
                mode: CaptureMode::Stream,
                enabled_channels: vec![0, 1],
                trigger: Some(TriggerSpec {
                    stages: vec![
                        TriggerStage {
                            conditions: s0,
                            repeat_count: 3,
                        },
                        TriggerStage {
                            conditions: s1,
                            repeat_count: 1,
                        },
                    ],
                    pre_trigger_ratio: 0.1,
                }),
                ..CaptureConfig::default()
            },
        )
        .unwrap();
        assert_eq!(plan_multi.setting.trig_glb & 0x00FF, 1);
        assert_eq!(plan_multi.setting.trig_count[0], 3);
        assert_eq!(plan_multi.setting.trig_count[1], 1);
    }

    #[test]
    fn cross_data_bit_order_preserves_uart_serial_frame() {
        // Synthesize an 8N1 UART byte 0x55 ('U', LSB first: start=0, 1,0,1,0,1,0,1,0, stop=1)
        // at 1 sample/bit on channel D0 inside a 2-channel LA_CROSS_DATA stream (64 samples = 16 bytes).
        // Idle high (1) for bits 0..10, start bit at 10 (0), data bits 11..19 (1,0,1,0,1,0,1,0), stop/idle 19..64 (1).
        let mut ch0_word = u64::MAX;
        let clear_bit = |w: &mut u64, bit: u32| *w &= !(1u64 << bit);
        clear_bit(&mut ch0_word, 10); // start bit = 0
        // 0x55 = 0b0101_0101 -> bits 0,2,4,6 are 1; bits 1,3,5,7 are 0
        clear_bit(&mut ch0_word, 12);
        clear_bit(&mut ch0_word, 14);
        clear_bit(&mut ch0_word, 16);
        clear_bit(&mut ch0_word, 18);
        let ch1_word = 0u64;

        let mut wire = Vec::with_capacity(16);
        wire.extend_from_slice(&ch0_word.to_le_bytes());
        wire.extend_from_slice(&ch1_word.to_le_bytes());

        let mut unpacker = CrossDataUnpacker::new(1_000_000, &[0, 1], 16).unwrap();
        unpacker.push_bytes(&wire).unwrap();
        let store = unpacker.finish();

        // Sample 9 = idle high, Sample 10 = start low, Sample 11..19 = 0x55 LSB-first, Sample 19 = stop high.
        assert_eq!(store.sample_at(0, 9).unwrap(), 1);
        assert_eq!(store.sample_at(0, 10).unwrap(), 0);
        let mut decoded = 0u8;
        for b in 0..8u64 {
            decoded |= store.sample_at(0, 11 + b).unwrap() << b;
        }
        assert_eq!(decoded, 0x55);
        assert_eq!(store.sample_at(0, 19).unwrap(), 1);
    }

    #[test]
    fn trigger_on_a_channel_outside_the_enabled_set_is_rejected() {
        use bus_badger_driver_api::DriverError;
        let profile = lookup_profile(DS_VENDOR_ID, 0x0029).unwrap();
        let trigger_on = |ch: usize| {
            let mut conditions = BTreeMap::new();
            conditions.insert(ch, TriggerCondition::Rising);
            Some(TriggerSpec {
                stages: vec![TriggerStage {
                    conditions,
                    repeat_count: 1,
                }],
                pre_trigger_ratio: 0.1,
            })
        };
        let cfg = |enabled: Vec<usize>, ch: usize| CaptureConfig {
            sample_rate: 10_000_000,
            sample_count: 2048,
            mode: CaptureMode::Stream,
            enabled_channels: enabled,
            trigger: trigger_on(ch),
            ..CaptureConfig::default()
        };

        // D3 is a valid device channel, but it is not captured here: reject with a clear error
        // rather than arming a trigger on a signal the capture will not contain.
        let err = DsLogicCapturePlan::build(profile, &cfg(vec![0, 1], 3)).unwrap_err();
        assert!(matches!(err, DriverError::InvalidConfig(_)), "{err}");
        let msg = err.to_string();
        assert!(msg.contains("D3") && msg.contains("not in the enabled channel set"), "{msg}");

        // Trigger channels are device channel numbers, not compacted store indices: with
        // D0 and D3 enabled, D3 (store channel 1) is addressed as 3 and uses hardware bit 3.
        let plan = DsLogicCapturePlan::build(profile, &cfg(vec![0, 3], 3)).unwrap();
        assert_eq!(plan.enabled_channels, vec![0, 3]);
        assert_ne!(plan.setting.mode & (1 << TRIG_EN_BIT), 0);
        // ...and store index 1 is *not* an alias for it.
        assert!(DsLogicCapturePlan::build(profile, &cfg(vec![0, 3], 1)).is_err());

        // With no explicit channel list every channel of the mode is captured, so any
        // in-range channel is a valid trigger source.
        assert!(DsLogicCapturePlan::build(profile, &cfg(vec![], 3)).is_ok());
    }
}
