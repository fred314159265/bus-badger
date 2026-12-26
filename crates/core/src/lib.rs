pub mod bitplane;
mod block_reader;
pub mod capture;
pub mod compactor;
pub mod diagnostics;
pub mod edge_cursor;
pub mod error;
pub mod io;
pub mod memory;
pub mod pyramid;
pub mod spool;
pub mod types;

pub use bitplane::{BitChunk, BitPlane, ResolvedChunk, BITPLANE_CHUNK_WORDS};
pub use capture::{CaptureStorageStats, CaptureStore, GLITCH_COUNT_LIMIT};
pub use compactor::{CaptureCompactor, CompactorConfig, DEFAULT_SPOOL_TRIGGER_CAP_BYTES};
pub use diagnostics::{
    atomic_write_bytes, default_crashes_dir, default_desktop_log_path, default_diagnostics_dir,
    dismiss_crash_report, install_panic_hook, is_valid_crash_id, list_pending_crash_reports,
    mark_crash_report_telemetry_sent, read_sanitized_log_tail, sanitize_diagnostic_text,
    sanitize_json_value, sanitize_session_json_for_slice, write_crash_report,
    write_diagnostic_bundle_zip, CrashReport, DiagnosticBundleInput, DiagnosticBundleResult,
};
pub use edge_cursor::{EdgeCursor, EdgeWindow, DEFAULT_EDGE_BATCH};
pub use error::{CoreError, Result};
pub use io::{
    export_csv, export_csv_range, export_vcd, format_sr_samplerate, load_sr,
    load_sr_bytes_with_options, load_sr_bytes_with_session, load_sr_bytes_with_session_progress,
    load_sr_with_options, load_sr_with_session, load_sr_with_session_progress, parse_sr_samplerate,
    save_sr, save_sr_bytes_with_session, save_sr_with_session, save_sr_with_session_to_writer,
    sync_dir, sync_file, SrLoadOptions, SrLoadProgress, SrLoadWarning,
};
pub use memory::{
    disk_available_bytes, host_memory_info, recommended_capture_budget_bytes,
    recommended_disk_spool_budget_bytes, CaptureMemoryGuard, HostMemoryInfo,
    MIN_DISK_FREE_HEADROOM_BYTES,
};
pub use pyramid::{
    pack_bins, summarize_const_chunk, summarize_sealed_chunk, ChannelPyramid, ChunkL0Summary,
    ChunkPyramidL0, SummaryBin, L0_BINS_PER_CHUNK, PYRAMID_FANOUT,
};
pub use spool::{
    cleanup_stale_spool_files, compress_words_lz4, decompress_words_lz4, default_spool_dir,
    ChunkReadCache, ChunkSpool, DEFAULT_CHUNK_CACHE_SLOTS,
};
pub use types::{
    ChannelActivityBounds, ChannelInfo, ChannelStats, DecodedFrame, Edge, FrameSeverity,
    GlitchChannelCount, GlitchMode, GlitchPulse, GlitchScan, PulseMeasurement, TriggerCondition,
    TriggerSpec, TriggerStage,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planar_storage_and_edge_scan_across_word_boundaries() {
        let mut store = CaptureStore::with_default_channels(1_000_000, 4).unwrap();
        // Create 200 samples with transitions at 63->64, 64->65 (1-sample glitch!), and 130->131.
        store.fill_range(0, 0, 200, false).unwrap();
        store.set_sample(0, 64, true).unwrap();
        store.fill_range(0, 130, 145, true).unwrap();

        let edges = store.edges_in_range(0, 0, 200, None).unwrap();
        assert_eq!(
            edges,
            vec![
                Edge { sample: 64, level: 1 },
                Edge { sample: 65, level: 0 },
                Edge { sample: 130, level: 1 },
                Edge { sample: 145, level: 0 },
            ]
        );
    }

    #[test]
    fn summary_pyramid_preserves_single_sample_glitch_when_zoomed_out() {
        let mut store = CaptureStore::with_default_channels(10_000_000, 1).unwrap();
        store.fill_range(0, 0, 100_000, false).unwrap();
        // Inject a single 1-sample glitch at sample 54,321
        store.set_sample(0, 54_321, true).unwrap();
        store.build_pyramids();

        // Zoom all the way out to 100 bins (1,000 samples/bin)
        let bins = store.query_bins(0, 0, 100_000, 100).unwrap();
        assert_eq!(bins.len(), 100);
        // Bin 54 covers [54_000, 55_000) and MUST preserve the glitch!
        assert_eq!(bins[54].min, 0);
        assert_eq!(bins[54].max, 1);
        assert!(bins[54].has_transition());
        assert_eq!(bins[54].edge_count, 2);
        // Neighboring bins remain cleanly 0
        assert_eq!(bins[53].max, 0);
        assert_eq!(bins[55].max, 0);
    }

    #[test]
    fn sr_archive_roundtrip_preserves_data_and_metadata() {
        let mut store = CaptureStore::new(
            2_000_000,
            vec![
                ChannelInfo::new(0, "TX"),
                ChannelInfo::new(1, "CLK"),
                ChannelInfo::new(2, "SDA"),
            ],
        )
        .unwrap();
        let samples: Vec<u64> = (0..1024).map(|i| (i % 8) as u64).collect();
        store.push_interleaved_samples(&samples);

        let tmp = std::env::temp_dir().join("bus_badger_test_roundtrip.sr");
        save_sr(&store, &tmp).unwrap();
        let loaded = load_sr(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(loaded.sample_rate(), 2_000_000);
        assert_eq!(loaded.sample_count(), 1024);
        assert_eq!(loaded.num_channels(), 3);
        assert_eq!(loaded.channels()[0].name, "TX");
        assert_eq!(loaded.channels()[1].name, "CLK");
        assert_eq!(loaded.channels()[2].name, "SDA");
        for i in 0..1024 {
            assert_eq!(loaded.sample_mask_at(i), i % 8);
        }
    }

    #[test]
    fn planar_block_append_aligned_and_unaligned_and_validation() {
        let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        // Fast path: 64-sample aligned block
        let w0 = 0xAAAA_AAAA_AAAA_AAAAu64;
        let w1 = 0x0F0F_0F0F_0F0F_0F0Fu64;
        store.push_planar_block(&[w0, w1], 64).unwrap();
        assert_eq!(store.sample_count(), 64);

        // Partial block of 10 samples (high bits beyond bit 9 must be masked off)
        store.push_planar_block(&[u64::MAX, 0b10101], 10).unwrap();
        assert_eq!(store.sample_count(), 74);

        // Unaligned tail append (sample_count == 74 % 64 != 0)
        store.push_planar_block(&[0b0101, 0b1100], 4).unwrap();
        assert_eq!(store.sample_count(), 78);

        for s in 0..64 {
            assert_eq!(store.sample_at(0, s).unwrap(), ((w0 >> s) & 1) as u8);
            assert_eq!(store.sample_at(1, s).unwrap(), ((w1 >> s) & 1) as u8);
        }
        for s in 64..74 {
            assert_eq!(store.sample_at(0, s).unwrap(), 1);
            assert_eq!(store.sample_at(1, s).unwrap(), ((0b10101u64 >> (s - 64)) & 1) as u8);
        }
        for s in 74..78 {
            assert_eq!(store.sample_at(0, s).unwrap(), ((0b0101u64 >> (s - 74)) & 1) as u8);
            assert_eq!(store.sample_at(1, s).unwrap(), ((0b1100u64 >> (s - 74)) & 1) as u8);
        }

        // Validation errors
        assert!(matches!(
            store.push_planar_block(&[0], 64),
            Err(CoreError::InvalidConfig(_))
        ));
        assert!(matches!(
            store.push_planar_block(&[0, 0], 0),
            Err(CoreError::InvalidConfig(_))
        ));
        assert!(matches!(
            store.push_planar_block(&[0, 0], 65),
            Err(CoreError::InvalidConfig(_))
        ));
    }

    #[test]
    fn channel_stats_computes_duty_cycle_pulses_and_frequency() {
        // 1 MHz capture, 100 kHz square wave (period = 10 samples, 30% high / 70% low)
        let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        let empty = store.channel_stats(0).unwrap();
        assert_eq!(empty.sample_count, 0);
        assert_eq!(empty.edge_count, 0);
        assert_eq!(empty.estimated_freq_hz, None);

        store.fill_range(0, 0, 1000, false).unwrap();
        for period in 0..100u64 {
            let base = period * 10;
            store.fill_range(0, base, base + 3, true).unwrap();
        }
        let stats = store.channel_stats(0).unwrap();
        assert_eq!(stats.sample_count, 1000);
        assert_eq!(stats.high_samples, 300);
        assert!((stats.duty_cycle - 0.30).abs() < 1e-6);
        assert_eq!(stats.min_pulse_samples, Some(3));
        assert_eq!(stats.max_pulse_samples, Some(7));
        assert!((stats.min_pulse_us.unwrap() - 3.0).abs() < 1e-6);
        assert!((stats.max_pulse_us.unwrap() - 7.0).abs() < 1e-6);
        assert!((stats.estimated_freq_hz.unwrap() - 100_000.0).abs() < 1.0);
    }

    #[test]
    fn export_vcd_and_csv_produce_valid_output() {
        let mut store = CaptureStore::new(
            1_000_000,
            vec![ChannelInfo::new(0, "CLK"), ChannelInfo::new(1, "DATA/0")],
        )
        .unwrap();
        store.push_interleaved_samples(&[0b00, 0b01, 0b11, 0b10]);

        let vcd_path = std::env::temp_dir().join("bus_badger_test_export.vcd");
        let csv_path = std::env::temp_dir().join("bus_badger_test_export.csv");
        export_vcd(&store, &vcd_path).unwrap();
        export_csv(&store, &csv_path).unwrap();

        let vcd = std::fs::read_to_string(&vcd_path).unwrap();
        let csv = std::fs::read_to_string(&csv_path).unwrap();
        let _ = std::fs::remove_file(&vcd_path);
        let _ = std::fs::remove_file(&csv_path);

        assert!(vcd.contains("$timescale 1us $end"));
        assert!(vcd.contains("$var wire 1 ! CLK $end"));
        assert!(vcd.contains("$var wire 1 \" DATA_0 $end"));
        assert!(vcd.contains("#0\n$dumpvars\n0!\n0\"\n$end\n"));
        assert!(vcd.contains("#1\n1!\n"));
        assert!(vcd.contains("#2\n1\"\n"));
        assert!(vcd.contains("#3\n0!\n"));

        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], "sample,time_s,CLK,DATA/0");
        assert!(lines[1].ends_with(",0,0"));
        assert!(lines[2].ends_with(",1,0"));
        assert!(lines[3].ends_with(",1,1"));
        assert!(lines[4].ends_with(",0,1"));
    }

    #[test]
    fn pack_bins_and_samplerate_parsing_and_error_bounds() {
        let bins = vec![
            SummaryBin {
                min: 0,
                max: 1,
                first: 0,
                last: 1,
                edge_count: 5,
            },
            SummaryBin {
                min: 1,
                max: 1,
                first: 1,
                last: 1,
                edge_count: 0,
            },
        ];
        let packed = pack_bins(&bins);
        assert_eq!(packed.len(), 8);
        assert_eq!(packed[0], 0b0001_1010); // max=1 (bit1), last=1 (bit3), has_transition=1 (bit4)
        assert_eq!(u16::from_le_bytes([packed[1], packed[2]]), 5);
        assert_eq!(packed[3], 0);
        assert_eq!(packed[4], 0b0000_1111); // min=max=first=last=1, has_transition=0
        assert_eq!(u16::from_le_bytes([packed[5], packed[6]]), 0);
        assert_eq!(packed[7], 0);

        for (rate, text) in [
            (500u64, "500 Hz"),
            (50_000, "50 kHz"),
            (25_000_000, "25 MHz"),
            (1_000_000_000, "1 GHz"),
        ] {
            assert_eq!(format_sr_samplerate(rate), text);
            assert_eq!(parse_sr_samplerate(text), Some(rate));
        }
        assert_eq!(parse_sr_samplerate("12.5 MHz"), Some(12_500_000));
        assert_eq!(parse_sr_samplerate("invalid"), None);

        // Validation & trigger_sample metadata
        assert!(matches!(
            CaptureStore::with_default_channels(0, 1),
            Err(CoreError::InvalidConfig(_))
        ));
        assert!(matches!(
            CaptureStore::with_default_channels(1_000_000, 0),
            Err(CoreError::InvalidConfig(_))
        ));
        let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        assert_eq!(store.trigger_sample(), None);
        store.set_trigger_sample(Some(1234));
        assert_eq!(store.trigger_sample(), Some(1234));
        assert!(matches!(
            store.sample_at(2, 0),
            Err(CoreError::ChannelOutOfRange(2, 2))
        ));
    }

    #[test]
    fn sr_session_sidecar_roundtrip_and_runt_glitch_filter() {
        let mut store = CaptureStore::new(
            1_000_000,
            vec![ChannelInfo::new(0, "SPI_CLK"), ChannelInfo::new(1, "PWM")],
        )
        .unwrap();
        store.fill_range(0, 0, 2000, false).unwrap();
        store.fill_range(1, 0, 2000, false).unwrap();
        // Fast uniform clock on ch0 (2-sample pulses) — must NOT be flagged by RuntRatio!
        for i in (0..2000u64).step_by(4) {
            store.fill_range(0, i, i + 2, true).unwrap();
        }
        // Normal 100-sample PWM pulses on ch1 + one 1-sample glitch during low phase at 1150!
        for i in (0..2000u64).step_by(200) {
            store.fill_range(1, i, i + 100, true).unwrap();
        }
        store.set_sample(1, 1150, true).unwrap();

        let glitches = store
            .find_glitches(&[], GlitchMode::RuntRatio { ratio: 0.20 }, 100)
            .unwrap();
        assert_eq!(glitches.len(), 1);
        assert_eq!(glitches[0].channel, 1);
        assert_eq!(glitches[0].start_sample, 1150);
        assert_eq!(glitches[0].width_samples, 1);

        let tmp = std::env::temp_dir().join("bus_badger_session_sidecar.sr");
        let sidecar = r#"{"version":1,"markers":[{"id":"M1","sample":1050}]}"#;
        save_sr_with_session(&store, &tmp, Some(sidecar)).unwrap();
        let (loaded, loaded_session) = load_sr_with_session(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(loaded.sample_count(), 2000);
        assert_eq!(loaded_session.as_deref(), Some(sidecar));
    }

    #[test]
    fn bit_parallel_edge_neighbors_and_high_low_pulse_inspection() {
        let mut store = CaptureStore::new(
            1_000_000, // 1 µs per sample
            vec![ChannelInfo::new(0, "SIG"), ChannelInfo::new(1, "FLAT")],
        )
        .unwrap();
        store.fill_range(0, 0, 500, false).unwrap();
        store.fill_range(1, 0, 500, true).unwrap();
        // Edges at 64 (R), 104 (F) [40us HIGH], 164 (R) [60us LOW], 194 (F) [30us HIGH]
        // Specifically exercises the 64-bit word boundary at sample 64.
        store.fill_range(0, 64, 104, true).unwrap();
        store.fill_range(0, 164, 194, true).unwrap();

        // Word-boundary neighbor checks
        assert_eq!(store.find_prev_edge(0, 63).unwrap(), None);
        assert_eq!(
            store.find_prev_edge(0, 64).unwrap(),
            Some(Edge { sample: 64, level: 1 })
        );
        assert_eq!(
            store.find_next_edge(0, 0).unwrap(),
            Some(Edge { sample: 64, level: 1 })
        );
        assert_eq!(
            store.find_next_edge(0, 64).unwrap(),
            Some(Edge { sample: 64, level: 1 })
        );
        assert_eq!(
            store.find_next_edge(0, 65).unwrap(),
            Some(Edge { sample: 104, level: 0 })
        );

        // HIGH pulse [64..104): 40us width, period 164-64 = 100us (10 kHz), 40% duty
        let hi = store.inspect_pulse_at(0, 80).unwrap().unwrap();
        assert_eq!(hi.level, 1);
        assert!(hi.bounded);
        assert_eq!(hi.start_sample, 64);
        assert_eq!(hi.end_sample, 104);
        assert_eq!(hi.width_samples, 40);
        assert!((hi.width_us - 40.0).abs() < 1e-6);
        assert!((hi.period_us.unwrap() - 100.0).abs() < 1e-6);
        assert!((hi.freq_hz.unwrap() - 10_000.0).abs() < 1e-3);
        assert!((hi.duty_percent.unwrap() - 40.0).abs() < 1e-6);

        // Hovering right ON the rising edge measures the pulse starting at that edge
        let on_edge = store.inspect_pulse_at(0, 64).unwrap().unwrap();
        assert_eq!(on_edge.start_sample, 64);
        assert_eq!(on_edge.end_sample, 104);
        assert_eq!(on_edge.level, 1);

        // LOW pulse [104..164): 60us width, period 194-104 = 90us, duty = 60/90 = 66.67%
        let lo = store.inspect_pulse_at(0, 120).unwrap().unwrap();
        assert_eq!(lo.level, 0);
        assert!(lo.bounded);
        assert_eq!(lo.start_sample, 104);
        assert_eq!(lo.end_sample, 164);
        assert_eq!(lo.width_samples, 60);
        assert!((lo.width_us - 60.0).abs() < 1e-6);
        assert!((lo.period_us.unwrap() - 90.0).abs() < 1e-6);
        assert!((lo.duty_percent.unwrap() - (60.0 / 90.0 * 100.0)).abs() < 1e-4);

        // Final HIGH pulse [164..194): falls back to previous same-polarity cycle (194 - 104 = 90us)
        let last_hi = store.inspect_pulse_at(0, 180).unwrap().unwrap();
        assert_eq!(last_hi.level, 1);
        assert!(last_hi.bounded);
        assert_eq!(last_hi.width_samples, 30);
        assert!((last_hi.period_us.unwrap() - 90.0).abs() < 1e-6);

        // Unbounded leading/trailing regions still measure accurately with bounded = false
        let lead = store.inspect_pulse_at(0, 10).unwrap().unwrap();
        assert_eq!(lead.level, 0);
        assert!(!lead.bounded);
        assert_eq!(lead.start_sample, 0);
        assert_eq!(lead.end_sample, 64);
        assert_eq!(lead.period_us, None);

        let trail = store.inspect_pulse_at(0, 300).unwrap().unwrap();
        assert_eq!(trail.level, 0);
        assert!(!trail.bounded);
        assert_eq!(trail.start_sample, 194);
        assert_eq!(trail.end_sample, 500);

        // Completely flat channel returns None
        assert_eq!(store.inspect_pulse_at(1, 250).unwrap(), None);
    }

    #[test]
    fn channel_viewport_activity_finds_visible_and_sparse_offscreen_bursts() {
        let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        store.fill_range(0, 0, 10_000, false).unwrap();
        store.fill_range(1, 0, 10_000, false).unwrap();
        // Three sparse bursts on ch0: [100..150), [2_000..2_080), [8_500..8_560)
        store.fill_range(0, 100, 150, true).unwrap();
        store.fill_range(0, 2_000, 2_080, true).unwrap();
        store.fill_range(0, 8_500, 8_560, true).unwrap();

        // Viewport framing burst 2 with idle space on both sides
        let bounds = store.channel_viewport_activity(&[0, 1], 1_800, 2_500).unwrap();
        assert_eq!(
            bounds[0],
            ChannelActivityBounds {
                channel: 0,
                first_visible_edge: Some(2_000),
                last_visible_edge: Some(2_080),
                prev_offscreen_edge: Some(150),
                next_offscreen_edge: Some(8_500),
            }
        );
        assert_eq!(
            bounds[1],
            ChannelActivityBounds {
                channel: 1,
                first_visible_edge: None,
                last_visible_edge: None,
                prev_offscreen_edge: None,
                next_offscreen_edge: None,
            }
        );

        // Viewport parked in the flat idle gap between burst 2 and burst 3
        let idle = store.channel_viewport_activity(&[0], 3_000, 4_000).unwrap();
        assert_eq!(
            idle[0],
            ChannelActivityBounds {
                channel: 0,
                first_visible_edge: None,
                last_visible_edge: None,
                prev_offscreen_edge: Some(2_080),
                next_offscreen_edge: Some(8_500),
            }
        );
    }

    #[test]
    fn sr_metadata_channel_names_and_bytes_loader() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::<u8>::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("version", opts).unwrap();
            zip.write_all(b"2").unwrap();
            zip.start_file("metadata", opts).unwrap();
            zip.write_all(
                b"[global]\nsigrok version=0.5.2\n\n[device 1]\ncapturefile=logic-1\ntotal probes=5\nsamplerate=2 MHz\nunitsize=1\nprobe1=CLK\nProbe 2=MOSI\nchannel3=CS_N\nprobe4=\n",
            )
            .unwrap();
            zip.start_file("logic-1-1", opts).unwrap();
            zip.write_all(&[0x01, 0x03, 0x05, 0x00]).unwrap();
            zip.finish().unwrap();
        }
        let mut events: Vec<SrLoadProgress> = Vec::new();
        let (store, session) =
            load_sr_bytes_with_session_progress(buf.get_ref(), |p| events.push(p)).unwrap();
        assert!(session.is_none());
        assert_eq!(store.sample_rate(), 2_000_000);
        assert_eq!(store.sample_count(), 4);
        assert_eq!(store.num_channels(), 5);
        let names: Vec<&str> = store.channels().iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["CLK", "MOSI", "CS_N", "D3", "D4"]);
        assert!(events.len() >= 2);
        assert_eq!(events.first().unwrap().phase, "reading");
        assert_eq!(events.last().unwrap().phase, "decompressing");
        assert_eq!(events.last().unwrap().chunks_done, 1);
        assert_eq!(events.last().unwrap().chunks_total, 1);
        assert_eq!(events.last().unwrap().percent, 80);
        for w in events.windows(2) {
            assert!(w[1].percent >= w[0].percent);
        }
    }

    #[test]
    fn push_interleaved_bytes_matches_scalar_across_unit_sizes_and_alignment() {
        for (unit_bytes, n_ch) in [(1usize, 8usize), (2, 16), (3, 20)] {
            // Mix constant 64-sample runs, pseudo-random active blocks, and odd tail lengths.
            let total_samples = 277usize;
            let mut raw = Vec::with_capacity(total_samples * unit_bytes);
            let mut masks = Vec::with_capacity(total_samples);
            for i in 0..total_samples {
                let val: u64 = if (64..128).contains(&i) {
                    0x00A5_5A5A
                } else if (128..192).contains(&i) {
                    0
                } else {
                    ((i as u64).wrapping_mul(2654435761) >> 13) & ((1u64 << (unit_bytes * 8)) - 1)
                };
                let le = val.to_le_bytes();
                raw.extend_from_slice(&le[..unit_bytes]);
                masks.push(val);
            }

            let mut fast = CaptureStore::with_default_channels(1_000_000, n_ch).unwrap();
            let split = 19 * unit_bytes;
            fast.push_interleaved_bytes(&raw[..split], unit_bytes);
            fast.push_interleaved_bytes(&raw[split..], unit_bytes);

            let mut ref_store = CaptureStore::with_default_channels(1_000_000, n_ch).unwrap();
            ref_store.push_interleaved_samples(&masks);

            assert_eq!(fast.sample_count(), ref_store.sample_count());
            for ch in 0..n_ch {
                assert_eq!(
                    fast.channel_words(ch).unwrap(),
                    ref_store.channel_words(ch).unwrap(),
                    "mismatch on unit_bytes={unit_bytes}, ch={ch}"
                );
            }
        }
    }

    #[test]
    fn pyramid_accelerated_edge_search_and_quick_summary_match_linear_scan() {
        let mut store = CaptureStore::with_default_channels(1_000_000, 3).unwrap();
        let total = 100_000u64;
        for ch in 0..3 {
            store.fill_range(ch, 0, total, false).unwrap();
        }
        // Ch 0: edges right on L0 (1024) and L1 (32768) boundaries + sparse islands
        store.fill_range(0, 1024, 2048, true).unwrap();
        store.fill_range(0, 32_768, 32_769, true).unwrap();
        store.fill_range(0, 80_000, 99_999, true).unwrap();
        // Ch 1: stuck HIGH (0 edges)
        store.fill_range(1, 0, total, true).unwrap();
        // Ch 2: stuck LOW (0 edges)

        let probes = [
            0, 1, 500, 1023, 1024, 1025, 2047, 2048, 2049, 32_767, 32_768, 32_769, 50_000, 79_999,
            80_000, 99_998, 99_999,
        ];
        let mut expected_next = Vec::new();
        let mut expected_prev = Vec::new();
        for ch in 0..3 {
            for &p in &probes {
                expected_next.push((ch, p, store.find_next_edge(ch, p).unwrap()));
                expected_prev.push((ch, p, store.find_prev_edge(ch, p).unwrap()));
            }
        }

        store.build_pyramids();

        for (ch, p, exp) in expected_next {
            assert_eq!(
                store.find_next_edge(ch, p).unwrap(),
                exp,
                "find_next_edge mismatch on ch={ch} at probe={p}"
            );
        }
        for (ch, p, exp) in expected_prev {
            assert_eq!(
                store.find_prev_edge(ch, p).unwrap(),
                exp,
                "find_prev_edge mismatch on ch={ch} at probe={p}"
            );
        }

        for ch in 0..3 {
            let stats = store.channel_stats(ch).unwrap();
            let (init, fin, edges) = store.quick_channel_summary(ch).unwrap();
            assert_eq!(
                (init, fin, edges),
                (stats.initial_level, stats.final_level, stats.edge_count)
            );
        }
    }

    #[test]
    fn bitplane_chunk_boundary_supports_pyramids_edges_and_planar_and_interleaved_ingest() {
        let chunk_samples = (BITPLANE_CHUNK_WORDS as u64) * 64; // 8,388,608
        let total = chunk_samples + 4096;

        // 1. Planar ingest crossing the 1 MiB chunk boundary with an exact transition at chunk_samples - 1 -> chunk_samples.
        let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        let total_words = (total as usize) / 64;
        for w in 0..total_words {
            let in_second_chunk = (w as u64) >= (BITPLANE_CHUNK_WORDS as u64);
            let ch0 = if in_second_chunk { u64::MAX } else { 0 };
            let ch1 = if w == BITPLANE_CHUNK_WORDS - 1 {
                1u64 << 63
            } else {
                0
            };
            store.push_planar_block(&[ch0, ch1], 64).unwrap();
        }
        assert_eq!(store.sample_count(), total);
        assert_eq!(store.channel_chunks(0).unwrap().len(), 2);
        assert_eq!(store.sample_at(0, chunk_samples - 1).unwrap(), 0);
        assert_eq!(store.sample_at(0, chunk_samples).unwrap(), 1);
        assert_eq!(store.sample_at(1, chunk_samples - 1).unwrap(), 1);
        assert_eq!(store.sample_at(1, chunk_samples).unwrap(), 0);

        // Check unindexed edge queries across chunk boundary.
        assert_eq!(
            store.find_next_edge(0, chunk_samples - 128).unwrap(),
            Some(Edge {
                sample: chunk_samples,
                level: 1
            })
        );
        assert_eq!(
            store.find_prev_edge(0, chunk_samples + 128).unwrap(),
            Some(Edge {
                sample: chunk_samples,
                level: 1
            })
        );
        let boundary_edges = store
            .edges_in_range(1, chunk_samples - 16, chunk_samples + 16, None)
            .unwrap();
        assert_eq!(
            boundary_edges,
            vec![
                Edge {
                    sample: chunk_samples - 1,
                    level: 1
                },
                Edge {
                    sample: chunk_samples,
                    level: 0
                },
            ]
        );
        let (_, _, raw_edges_ch0) = store.quick_channel_summary(0).unwrap();
        assert_eq!(raw_edges_ch0, 1);
        let (_, _, raw_edges_ch1) = store.quick_channel_summary(1).unwrap();
        assert_eq!(raw_edges_ch1, 2);

        // Build pyramids and verify indexed queries match across chunk boundary.
        store.build_pyramids();
        assert_eq!(store.quick_channel_summary(0).unwrap(), (0, 1, 1));
        assert_eq!(store.quick_channel_summary(1).unwrap(), (0, 0, 2));
        assert_eq!(
            store.find_next_edge(0, 1).unwrap(),
            Some(Edge {
                sample: chunk_samples,
                level: 1
            })
        );
        assert_eq!(
            store.find_prev_edge(0, total - 1).unwrap(),
            Some(Edge {
                sample: chunk_samples,
                level: 1
            })
        );
        let bins = store
            .query_bins(1, chunk_samples - 1024, chunk_samples + 1024, 2)
            .unwrap();
        assert_eq!(bins.len(), 2);
        assert_eq!(bins[0].max, 1);
        assert_eq!(bins[1].max, 0);

        // 2. Interleaved ingest crossing chunk boundary.
        let mut il = CaptureStore::with_default_channels(1_000_000, 8).unwrap();
        let zero_block = vec![0u8; 65_536];
        let mut written = 0u64;
        while written + 65_536 <= chunk_samples {
            il.try_push_interleaved_bytes(&zero_block, 1).unwrap();
            written += 65_536;
        }
        let rem = (chunk_samples - written) as usize;
        if rem > 0 {
            il.try_push_interleaved_bytes(&vec![0u8; rem], 1).unwrap();
        }
        let ones = vec![0x01u8; 128];
        il.try_push_interleaved_bytes(&ones, 1).unwrap();
        assert_eq!(il.sample_count(), chunk_samples + 128);
        assert_eq!(il.channel_chunks(0).unwrap().len(), 2);
        assert_eq!(il.sample_at(0, chunk_samples - 1).unwrap(), 0);
        assert_eq!(il.sample_at(0, chunk_samples).unwrap(), 1);
        assert_eq!(il.quick_channel_summary(0).unwrap(), (0, 1, 1));
    }
}



