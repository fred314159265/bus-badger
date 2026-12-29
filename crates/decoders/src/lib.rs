pub mod bitclock;
pub mod can;
mod clocked;
pub mod i2c;
pub mod i2s;
pub mod onewire;
pub mod registry;
pub mod spi;
pub mod stream;
pub mod swd;
pub mod uart;

pub use bitclock::{BitClock, BitSampler, SampleRounding, SyncEdges};
pub use registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, DecoderRegistry, OptionDecl,
    ProtocolDecoder, Result,
};
pub use stream::{
    DecodeControl, DecodeProgress, DecodeSummary, FnSink, FrameSink, SinkControl, StopReason,
};

/// Build a `DecoderRegistry` populated with all Tier-1 compiled Rust decoders.
pub fn default_registry() -> DecoderRegistry {
    let mut reg = DecoderRegistry::new();
    reg.register(uart::UartDecoder);
    reg.register(spi::SpiDecoder);
    reg.register(i2c::I2cDecoder);
    reg.register(can::CanDecoder);
    reg.register(onewire::OneWireDecoder);
    reg.register(i2s::I2sDecoder);
    reg.register(swd::SwdDecoder);
    reg
}

#[cfg(test)]
mod tests {
    use super::*;
    use bus_badger_core::{CaptureStore, FrameSeverity};
    use serde_json::json;

    // -------------------------------------------------------------------------
    // Signal synthesis helpers
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn synthesize_uart(
        sample_rate: u64,
        baud: u64,
        bytes: &[u16],
        data_bits: u32,
        parity: Option<bool>, // None = none, Some(false) = even, Some(true) = odd
        corrupt_parity_idx: Option<usize>,
        corrupt_stop_idx: Option<usize>,
        msb_first: bool,
        invert: bool,
        inject_glitch_at: Option<u64>,
    ) -> CaptureStore {
        let bit_len = (sample_rate / baud).max(8);
        let idle = !invert;
        let total = bit_len * 20 * (bytes.len() as u64 + 2);
        let mut store = CaptureStore::with_default_channels(sample_rate, 1).unwrap();
        store.fill_range(0, 0, total, idle).unwrap();

        if let Some(g) = inject_glitch_at {
            // 1-sample noise spike shorter than half a bit period must be rejected.
            store.set_sample(0, g, !idle).unwrap();
        }

        let mut cursor = bit_len * 4;
        for (idx, &val) in bytes.iter().enumerate() {
            let mut emit_bit = |logical_high: bool| {
                let level = if invert { !logical_high } else { logical_high };
                store.fill_range(0, cursor, cursor + bit_len, level).unwrap();
                cursor += bit_len;
            };

            // Start bit (logical 0)
            emit_bit(false);

            // Data bits
            let mut ones = 0u32;
            for i in 0..data_bits {
                let shift = if msb_first { data_bits - 1 - i } else { i };
                let bit = ((val >> shift) & 1) != 0;
                if bit {
                    ones += 1;
                }
                emit_bit(bit);
            }

            // Optional parity bit
            if let Some(is_odd) = parity {
                let mut pbit = if is_odd {
                    ones.is_multiple_of(2)
                } else {
                    !ones.is_multiple_of(2)
                };
                if corrupt_parity_idx == Some(idx) {
                    pbit = !pbit;
                }
                emit_bit(pbit);
            }

            // Stop bit (logical 1 unless intentionally corrupted)
            let stop_high = corrupt_stop_idx != Some(idx);
            emit_bit(stop_high);
            // Extra idle bit between frames so framing-error recovery resynchronizes cleanly.
            emit_bit(true);
            cursor += bit_len;
        }

        store
    }

    fn synthesize_spi(
        cpol: u8,
        cpha: u8,
        word_size: u32,
        lsb_first: bool,
        cs_active_low: bool,
        mosi_words: &[u32],
        miso_words: &[u32],
    ) -> CaptureStore {
        let half = 4u64;
        let total = 64 + (mosi_words.len() as u64) * (word_size as u64) * half * 2 + 64;
        let mut store = CaptureStore::with_default_channels(1_000_000, 4).unwrap();
        // ch0=CLK, ch1=MOSI, ch2=MISO, ch3=CS
        let clk_idle = cpol != 0;
        let cs_idle = cs_active_low;
        store.fill_range(0, 0, total, clk_idle).unwrap();
        store.fill_range(1, 0, total, false).unwrap();
        store.fill_range(2, 0, total, false).unwrap();
        store.fill_range(3, 0, total, cs_idle).unwrap();

        let mut t = 16u64;
        // Assert CS
        let cs_start = t;
        t += half;

        for (&mw, &sw) in mosi_words.iter().zip(miso_words.iter()) {
            for b in 0..word_size {
                let shift = if lsb_first { b } else { word_size - 1 - b };
                let mosi_bit = ((mw >> shift) & 1) != 0;
                let miso_bit = ((sw >> shift) & 1) != 0;

                if cpha == 0 {
                    // Drive data before leading edge; leading edge samples.
                    store.fill_range(1, t, t + half * 2, mosi_bit).unwrap();
                    store.fill_range(2, t, t + half * 2, miso_bit).unwrap();
                    // Leading edge at t + half/2 -> toggle from idle to !idle
                    store
                        .fill_range(0, t + half / 2, t + half + half / 2, !clk_idle)
                        .unwrap();
                } else {
                    // Leading edge shifts data out; trailing edge samples.
                    store
                        .fill_range(0, t, t + half, !clk_idle)
                        .unwrap();
                    store.fill_range(1, t + 1, t + half * 2, mosi_bit).unwrap();
                    store.fill_range(2, t + 1, t + half * 2, miso_bit).unwrap();
                }
                t += half * 2;
            }
        }

        let cs_end = t + half;
        store.fill_range(3, cs_start, cs_end, !cs_idle).unwrap();
        store
    }

    fn synthesize_i2c_sequence() -> CaptureStore {
        // Synthesizes:
        //   START -> 0x50 W ACK -> 0xAA ACK -> REPEATED START -> 0x50 R ACK -> 0x55 NACK -> STOP
        //   START -> 0x3C W NACK -> STOP (to test Address NACK warning severity)
        let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        // ch0=SCL, ch1=SDA (both idle high)
        store.fill_range(0, 0, 4000, true).unwrap();
        store.fill_range(1, 0, 4000, true).unwrap();

        let q = 8u64; // quarter-clock period
        let mut t = 32u64;

        let start = |store: &mut CaptureStore, t: &mut u64| {
            // Ensure SCL=1, SDA=1 first, then SDA falls while SCL=1, then SCL falls.
            store.fill_range(0, *t, *t + q * 2, true).unwrap();
            store.fill_range(1, *t, *t + q, true).unwrap();
            store.fill_range(1, *t + q, *t + q * 3, false).unwrap();
            store.fill_range(0, *t + q * 2, *t + q * 3, false).unwrap();
            *t += q * 3;
        };

        let stop = |store: &mut CaptureStore, t: &mut u64| {
            // SCL=0, SDA=0 -> SCL rises -> SDA rises while SCL=1.
            store.fill_range(0, *t, *t + q, false).unwrap();
            store.fill_range(1, *t, *t + q * 2, false).unwrap();
            store.fill_range(0, *t + q, *t + q * 3, true).unwrap();
            store.fill_range(1, *t + q * 2, *t + q * 3, true).unwrap();
            *t += q * 4;
        };

        let send_byte = |store: &mut CaptureStore, t: &mut u64, byte: u8, ack: bool| {
            for bit_idx in (0..8).rev() {
                let bit = ((byte >> bit_idx) & 1) != 0;
                store.fill_range(0, *t, *t + q, false).unwrap();
                store.fill_range(1, *t, *t + q * 3, bit).unwrap();
                store.fill_range(0, *t + q, *t + q * 2, true).unwrap();
                store.fill_range(0, *t + q * 2, *t + q * 3, false).unwrap();
                *t += q * 3;
            }
            // 9th clock: ACK = SDA low, NACK = SDA high
            let sda = !ack;
            store.fill_range(0, *t, *t + q, false).unwrap();
            store.fill_range(1, *t, *t + q * 3, sda).unwrap();
            store.fill_range(0, *t + q, *t + q * 2, true).unwrap();
            store.fill_range(0, *t + q * 2, *t + q * 3, false).unwrap();
            *t += q * 3;
        };

        // Transaction 1: Write register 0xAA, repeated start, read 0x55 with NACK
        start(&mut store, &mut t);
        send_byte(&mut store, &mut t, 0x50 << 1, true);
        send_byte(&mut store, &mut t, 0xAA, true);
        // Repeated start: release SDA high while SCL low, then raise SCL, then drop SDA
        store.fill_range(0, t, t + q, false).unwrap();
        store.fill_range(1, t, t + q, true).unwrap();
        t += q;
        start(&mut store, &mut t);
        send_byte(&mut store, &mut t, (0x50 << 1) | 1, true);
        send_byte(&mut store, &mut t, 0x55, false);
        stop(&mut store, &mut t);

        // Transaction 2: Missing device at 0x3C -> address NACK
        t += q * 4;
        start(&mut store, &mut t);
        send_byte(&mut store, &mut t, 0x3C << 1, false);
        stop(&mut store, &mut t);

        store
    }

    // -------------------------------------------------------------------------
    // UART tests
    // -------------------------------------------------------------------------

    #[test]
    fn uart_8n1_decodes_ascii_and_rejects_narrow_start_glitch() {
        let msg = b"OK\r\n";
        let words: Vec<u16> = msg.iter().map(|&b| b as u16).collect();
        let store = synthesize_uart(1_000_000, 50_000, &words, 8, None, None, None, false, false, Some(10));

        let reg = default_registry();
        let req = DecodeRequest::new()
            .with_channel("rx", 0)
            .with_option("baud", json!(50_000));
        let frames = reg.decode("uart", &store, &req).unwrap();

        assert_eq!(frames.len(), 4);
        let decoded: Vec<u8> = frames
            .iter()
            .map(|f| f.fields["value"].as_u64().unwrap() as u8)
            .collect();
        assert_eq!(decoded, msg);
        assert_eq!(frames[0].fields["ascii"], json!("O"));
        assert_eq!(frames[2].fields["ascii"], json!("\\r"));
        assert_eq!(frames[3].fields["ascii"], json!("\\n"));
        assert!(frames.iter().all(|f| f.frame_type == "data" && f.severity == FrameSeverity::Normal));
    }

    #[test]
    fn uart_detects_even_and_odd_parity_errors_and_framing_errors() {
        let reg = default_registry();

        // Even parity: byte 1 has corrupted parity bit
        let store_even =
            synthesize_uart(1_000_000, 50_000, &[0x41, 0x42], 8, Some(false), Some(1), None, false, false, None);
        let frames = reg
            .decode(
                "uart",
                &store_even,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("baud", json!(50_000))
                    .with_option("parity", json!("even")),
            )
            .unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].frame_type, "data");
        assert_eq!(frames[0].fields["parity_ok"], json!(true));
        assert_eq!(frames[1].frame_type, "parity_error");
        assert_eq!(frames[1].severity, FrameSeverity::Error);
        assert_eq!(frames[1].fields["parity_ok"], json!(false));

        // Odd parity valid + framing error on second byte
        let store_odd =
            synthesize_uart(1_000_000, 50_000, &[0x55, 0xAA], 8, Some(true), None, Some(1), false, false, None);
        let frames = reg
            .decode(
                "uart",
                &store_odd,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("baud", json!(50_000))
                    .with_option("parity", json!("odd")),
            )
            .unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].frame_type, "data");
        assert_eq!(frames[0].fields["framing_ok"], json!(true));
        assert_eq!(frames[1].frame_type, "framing_error");
        assert_eq!(frames[1].severity, FrameSeverity::Error);
        assert_eq!(frames[1].fields["framing_ok"], json!(false));
    }

    #[test]
    fn uart_supports_inverted_polarity_and_msb_first_7bit() {
        let store =
            synthesize_uart(1_000_000, 50_000, &[0x5A, 0x2F], 7, None, None, None, true, true, None);
        let reg = default_registry();
        let frames = reg
            .decode(
                "uart",
                &store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("baud", json!(50_000))
                    .with_option("data_bits", json!(7))
                    .with_option("bit_order", json!("msb"))
                    .with_option("invert", json!(true)),
            )
            .unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].fields["value"], json!(0x5A));
        assert_eq!(frames[1].fields["value"], json!(0x2F));
    }

    #[test]
    fn uart_rejects_invalid_options_and_missing_channel() {
        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        let reg = default_registry();

        assert!(matches!(
            reg.decode("uart", &store, &DecodeRequest::new()),
            Err(DecoderError::MissingChannel(_))
        ));
        assert!(matches!(
            reg.decode(
                "uart",
                &store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("baud", json!(0)),
            ),
            Err(DecoderError::InvalidOption(_, _))
        ));
        assert!(matches!(
            reg.decode(
                "uart",
                &store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("data_bits", json!(10)),
            ),
            Err(DecoderError::InvalidOption(_, _))
        ));
        assert!(matches!(
            reg.decode(
                "uart",
                &store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("parity", json!("invalid")),
            ),
            Err(DecoderError::InvalidOption(_, _))
        ));
        assert!(matches!(
            reg.decode(
                "uart",
                &store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("bit_order", json!("middle")),
            ),
            Err(DecoderError::InvalidOption(_, _))
        ));
    }

    /// UART line from `(logical level, length in bit times)` runs at 10 samples per bit
    /// (1 MHz, 100 kBd), idle before and after.
    fn uart_capture_from_runs(runs: &[(bool, f64)], invert: bool) -> CaptureStore {
        let mut store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        let total_bits: f64 = runs.iter().map(|(_, n)| n).sum();
        let total = 40 + (total_bits * 10.0).round() as u64 + 400;
        store.fill_range(0, 0, total, !invert).unwrap();
        let mut pos = 40.0;
        for &(level, bits) in runs {
            let next = pos + bits * 10.0;
            store
                .fill_range(0, pos.round() as u64, next.round() as u64, level != invert)
                .unwrap();
            pos = next;
        }
        store
    }

    /// Runs for one 8-bit frame: start bit, data LSB first, `stop_bits` stop bits.
    fn uart_frame_runs(byte: u8, stop_bits: usize) -> Vec<(bool, f64)> {
        let mut runs = vec![(false, 1.0)];
        runs.extend((0..8).map(|i| ((byte >> i) & 1 != 0, 1.0)));
        runs.extend(std::iter::repeat_n((true, 1.0), stop_bits));
        runs
    }

    fn decode_uart_100k(store: &CaptureStore, options: &[(&str, serde_json::Value)]) -> Vec<bus_badger_core::DecodedFrame> {
        let mut request = DecodeRequest::new()
            .with_channel("rx", 0)
            .with_option("baud", json!(100_000));
        for (key, value) in options {
            request = request.with_option(*key, value.clone());
        }
        default_registry().decode("uart", store, &request).unwrap()
    }

    #[test]
    fn uart_rejects_unsupported_stop_bit_counts() {
        let store = uart_capture_from_runs(&uart_frame_runs(0x55, 1), false);
        for bad in [0, 3, 100] {
            let result = default_registry().decode(
                "uart",
                &store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("baud", json!(100_000))
                    .with_option("stop_bits", json!(bad)),
            );
            match result {
                Err(DecoderError::InvalidOption(option, message)) => {
                    assert_eq!(option, "stop_bits");
                    assert_eq!(message, "must be 0.5, 1, 1.5 or 2");
                }
                other => panic!("stop_bits={bad}: expected InvalidOption, got {other:?}"),
            }
        }
        for good in [1, 2] {
            let frames = decode_uart_100k(&store, &[("stop_bits", json!(good))]);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].frame_type, "data");
        }
    }

    #[test]
    fn uart_checks_the_second_stop_bit() {
        // Two frames sent with one stop bit, back to back: where a second stop bit should
        // be, the next start bit already pulls the line low.
        let mut runs = uart_frame_runs(0x41, 1);
        runs.extend(uart_frame_runs(0x42, 1));
        runs.push((true, 5.0));
        let store = uart_capture_from_runs(&runs, false);

        let one = decode_uart_100k(&store, &[("stop_bits", json!(1))]);
        assert_eq!(frame_types(&one), ["data", "data"]);

        let two = decode_uart_100k(&store, &[("stop_bits", json!(2))]);
        assert_eq!(two[0].frame_type, "framing_error", "{two:#?}");
        assert_eq!(two[0].severity, FrameSeverity::Error);
        assert_eq!(two[0].fields["value"], json!(0x41));
        assert_eq!(two[0].fields["framing_ok"], json!(false));

        // Sent with two stop bits: fine either way, and the frame spans both stop bits.
        let mut runs = uart_frame_runs(0x41, 2);
        runs.extend(uart_frame_runs(0x42, 2));
        let store = uart_capture_from_runs(&runs, false);
        let two = decode_uart_100k(&store, &[("stop_bits", json!(2))]);
        assert_eq!(frame_types(&two), ["data", "data"]);
        assert_eq!(two[0].end_sample - two[0].start_sample, 110);
        assert_eq!(two[1].start_sample, two[0].end_sample);
        assert_eq!(two[1].fields["value"], json!(0x42));
    }

    #[test]
    fn uart_rejects_a_baud_rate_the_sample_rate_cannot_resolve() {
        let store = uart_capture_from_runs(&uart_frame_runs(0x55, 1), false);
        // 1 MHz capture: 500 kBd is two samples per bit (accepted), above that is not.
        for (baud, ok) in [(100_000u64, true), (500_000, true), (500_001, false), (4_000_000, false)] {
            let result = default_registry().decode(
                "uart",
                &store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("baud", json!(baud)),
            );
            match result {
                Ok(_) => assert!(ok, "{baud} baud should have been rejected"),
                Err(DecoderError::InvalidOption(option, message)) => {
                    assert!(!ok, "{baud} baud should have been accepted: {message}");
                    assert_eq!(option, "baud");
                    assert!(
                        message.contains("sample rate 1000000 Hz is too low")
                            && message.contains(&baud.to_string()),
                        "{message}"
                    );
                }
                Err(other) => panic!("{baud} baud: unexpected error {other:?}"),
            }
        }
    }

    #[test]
    fn uart_reports_a_break_condition_as_a_break() {
        for invert in [false, true] {
            // 'A', then the line held low for 25 bit times, then 'B'.
            let mut runs = uart_frame_runs(0x41, 1);
            runs.push((true, 3.0));
            runs.push((false, 25.0));
            runs.push((true, 3.0));
            runs.extend(uart_frame_runs(0x42, 1));
            let store = uart_capture_from_runs(&runs, invert);
            let frames = decode_uart_100k(&store, &[("invert", json!(invert))]);

            assert_eq!(frame_types(&frames), ["data", "break", "data"], "invert={invert}: {frames:#?}");
            let brk = &frames[1];
            assert_eq!(brk.label, "BREAK");
            assert_eq!(brk.severity, FrameSeverity::Warning);
            // From the falling edge to the edge where the line is released.
            assert_eq!(brk.start_sample, 40 + 130);
            assert_eq!(brk.end_sample, 40 + 130 + 250);
            assert_eq!(brk.fields["duration_samples"], json!(250));
            assert_eq!(brk.fields["duration_bits"], json!(25.0));
            assert!(!brk.fields.contains_key("value"), "a break carries no data byte");
            assert_eq!(frames[2].fields["value"], json!(0x42));
        }

        // Exactly one frame time (10 bits for 8N1) is the shortest break.
        let store = uart_capture_from_runs(&[(false, 10.0), (true, 5.0)], false);
        assert_eq!(frame_types(&decode_uart_100k(&store, &[])), ["break"]);

        // Shorter than a frame: a NUL byte whose stop bit is low is a framing error, as before.
        let store = uart_capture_from_runs(&[(false, 9.7), (true, 5.0)], false);
        let frames = decode_uart_100k(&store, &[]);
        assert_eq!(frame_types(&frames), ["framing_error"]);
        assert_eq!(frames[0].fields["value"], json!(0));

        // With parity and two stop bits a frame is 12 bits long, so 11 low bits are not yet
        // a break.
        let options = [("parity", json!("even")), ("stop_bits", json!(2))];
        let store = uart_capture_from_runs(&[(false, 11.6), (true, 5.0)], false);
        assert_eq!(frame_types(&decode_uart_100k(&store, &options)), ["framing_error"]);
        let store = uart_capture_from_runs(&[(false, 12.0), (true, 5.0)], false);
        assert_eq!(frame_types(&decode_uart_100k(&store, &options)), ["break"]);

        // A break that lasts until the end of the capture.
        let store = uart_capture_from_runs(&[(false, 100.0)], false);
        let mut request = DecodeRequest::new()
            .with_channel("rx", 0)
            .with_option("baud", json!(100_000));
        request.end_sample = Some(40 + 600);
        let frames = default_registry().decode("uart", &store, &request).unwrap();
        assert_eq!(frame_types(&frames), ["break"]);
        assert_eq!((frames[0].start_sample, frames[0].end_sample), (40, 640));
    }

    // -------------------------------------------------------------------------
    // SPI tests
    // -------------------------------------------------------------------------

    #[test]
    fn spi_decodes_all_four_cpol_cpha_modes() {
        let reg = default_registry();
        let mosi = [0x9F, 0xA5, 0x00, 0xFF];
        let miso = [0xFF, 0xEF, 0x40, 0x18];

        for (cpol, cpha) in [(0u8, 0u8), (0, 1), (1, 0), (1, 1)] {
            let store = synthesize_spi(cpol, cpha, 8, false, true, &mosi, &miso);
            let req = DecodeRequest::new()
                .with_channel("clk", 0)
                .with_channel("mosi", 1)
                .with_channel("miso", 2)
                .with_channel("cs", 3)
                .with_option("cpol", json!(cpol))
                .with_option("cpha", json!(cpha));

            let frames = reg.decode("spi", &store, &req).unwrap();
            let transfers: Vec<_> = frames.iter().filter(|f| f.frame_type == "transfer").collect();
            let txs: Vec<_> = frames.iter().filter(|f| f.frame_type == "transaction").collect();

            assert_eq!(transfers.len(), 4, "mode ({cpol},{cpha}) transfer count");
            assert_eq!(txs.len(), 1, "mode ({cpol},{cpha}) transaction summary");
            assert_eq!(txs[0].fields["mosi_words"], json!(mosi), "mode ({cpol},{cpha}) MOSI");
            assert_eq!(txs[0].fields["miso_words"], json!(miso), "mode ({cpol},{cpha}) MISO");
        }
    }

    #[test]
    fn spi_supports_active_high_cs_lsb_first_16bit_and_no_cs() {
        let reg = default_registry();
        let mosi = [0xCAFE, 0x1234];
        let miso = [0xBEEF, 0x5678];
        let store = synthesize_spi(0, 0, 16, true, false, &mosi, &miso);

        // With active-high CS
        let frames = reg
            .decode(
                "spi",
                &store,
                &DecodeRequest::new()
                    .with_channel("clk", 0)
                    .with_channel("mosi", 1)
                    .with_channel("miso", 2)
                    .with_channel("cs", 3)
                    .with_option("word_size", json!(16))
                    .with_option("bit_order", json!("lsb"))
                    .with_option("cs_active_low", json!(false)),
            )
            .unwrap();
        let tx = frames.iter().find(|f| f.frame_type == "transaction").unwrap();
        assert_eq!(tx.fields["mosi_words"], json!(mosi));
        assert_eq!(tx.fields["miso_words"], json!(miso));

        // Without CS channel (MOSI-only)
        let no_cs_frames = reg
            .decode(
                "spi",
                &store,
                &DecodeRequest::new()
                    .with_channel("clk", 0)
                    .with_channel("mosi", 1)
                    .with_option("word_size", json!(16))
                    .with_option("bit_order", json!("lsb")),
            )
            .unwrap();
        assert_eq!(no_cs_frames.len(), 2);
        assert!(no_cs_frames.iter().all(|f| f.frame_type == "transfer"));
        assert_eq!(no_cs_frames[0].fields["mosi"], json!(0xCAFE));
        assert_eq!(no_cs_frames[1].fields["mosi"], json!(0x1234));
    }

    /// Mode-0 SPI capture from raw bits: ch0 = CLK, ch1 = MOSI, ch2 = MISO (inverted MOSI),
    /// ch3 = CS (active low). Each transaction is a list of MOSI bits; `cs_low_from_start`
    /// makes the capture begin with CS already asserted, `release_last_cs` controls whether
    /// CS is deasserted after the last transaction.
    fn spi_capture_from_bits(
        transactions: &[&[u8]],
        cs_low_from_start: bool,
        release_last_cs: bool,
    ) -> (CaptureStore, Vec<(u64, u64)>) {
        let half = 4u64;
        let bits_total: u64 = transactions.iter().map(|t| t.len() as u64).sum();
        let total = 64 + bits_total * half * 2 + transactions.len() as u64 * 32 + 64;
        let mut store = CaptureStore::with_default_channels(1_000_000, 4).unwrap();
        store.fill_range(0, 0, total, false).unwrap();
        store.fill_range(1, 0, total, false).unwrap();
        store.fill_range(2, 0, total, true).unwrap();
        store.fill_range(3, 0, total, true).unwrap();

        let mut cs_windows = Vec::new();
        let mut t = 16u64;
        for (idx, bits) in transactions.iter().enumerate() {
            let cs_start = if idx == 0 && cs_low_from_start { 0 } else { t };
            t += half;
            for &bit in *bits {
                store.fill_range(1, t, t + half * 2, bit != 0).unwrap();
                store.fill_range(2, t, t + half * 2, bit == 0).unwrap();
                store.fill_range(0, t + half, t + half * 2, true).unwrap();
                t += half * 2;
            }
            t += half;
            let last = idx + 1 == transactions.len();
            let cs_end = if last && !release_last_cs { total } else { t };
            store.fill_range(3, cs_start, cs_end, false).unwrap();
            cs_windows.push((cs_start, cs_end));
            t += 16;
        }
        (store, cs_windows)
    }

    fn byte_bits(bytes: &[u8]) -> Vec<u8> {
        bytes
            .iter()
            .flat_map(|byte| (0..8).rev().map(move |i| (byte >> i) & 1))
            .collect()
    }

    fn decode_spi_mode0(store: &CaptureStore, with_cs: bool) -> Vec<bus_badger_core::DecodedFrame> {
        let mut request = DecodeRequest::new()
            .with_channel("clk", 0)
            .with_channel("mosi", 1)
            .with_channel("miso", 2);
        if with_cs {
            request = request.with_channel("cs", 3);
        }
        default_registry().decode("spi", store, &request).unwrap()
    }

    #[test]
    fn spi_bits_left_over_at_cs_deassert_are_reported() {
        let mut first = byte_bits(&[0xA5, 0x3C]);
        first.extend([1, 0, 1]); // three clock pulses too many
        let second = byte_bits(&[0x77]);
        let (store, cs) = spi_capture_from_bits(&[&first, &second], false, true);
        let frames = decode_spi_mode0(&store, true);

        let words: Vec<u64> = frames
            .iter()
            .filter(|f| f.frame_type == "transfer")
            .map(|f| f.fields["mosi"].as_u64().unwrap())
            .collect();
        assert_eq!(words, [0xA5, 0x3C, 0x77]);

        let warnings: Vec<_> = frames.iter().filter(|f| f.frame_type == "incomplete_word").collect();
        assert_eq!(warnings.len(), 1, "{frames:#?}");
        let warning = warnings[0];
        assert_eq!(warning.severity, FrameSeverity::Warning);
        assert_eq!(warning.label, "Incomplete word: 3 bits of 8 at CS deassert");
        assert_eq!(warning.fields["bits"], json!(3));
        assert_eq!(warning.fields["word_size"], json!(8));
        assert_eq!(warning.fields["mosi_bits"], json!("101"));
        assert_eq!(warning.fields["miso_bits"], json!("010"));
        assert_eq!(warning.fields["transaction"], json!(0));
        assert_eq!(warning.fields["began_before_range"], json!(false));
        // From the first leftover sampling edge (16 clock periods of 8 samples after the
        // first one) to the CS rising edge.
        let first_sampling_edge = cs[0].0 + 4 + 4;
        assert_eq!(warning.start_sample, first_sampling_edge + 16 * 8);
        assert_eq!(warning.end_sample, cs[0].1);
        // Frames stay sorted by start sample.
        assert!(frames.windows(2).all(|w| w[0].start_sample <= w[1].start_sample));

        // Whole words only: nothing to report.
        let (clean, _) = spi_capture_from_bits(&[&byte_bits(&[0xA5, 0x3C]), &second], false, true);
        assert!(decode_spi_mode0(&clean, true).iter().all(|f| f.frame_type != "incomplete_word"));

        // Bits left over because the capture ended while CS was still asserted, or with no
        // CS line at all, are not a bus problem.
        let (cut, _) = spi_capture_from_bits(&[&first], false, false);
        assert!(decode_spi_mode0(&cut, true).iter().all(|f| f.frame_type != "incomplete_word"));
        assert!(decode_spi_mode0(&store, false).iter().all(|f| f.frame_type != "incomplete_word"));

        // A transaction that was already under way when the capture started.
        let (late, _) = spi_capture_from_bits(&[&first, &second], true, true);
        let frames = decode_spi_mode0(&late, true);
        let warning = frames
            .iter()
            .find(|f| f.frame_type == "incomplete_word")
            .expect("leftover bits reported");
        assert_eq!(warning.fields["began_before_range"], json!(true));
        assert_eq!(
            warning.label,
            "Incomplete word: 3 bits of 8 at CS deassert (CS was already asserted at the start: word alignment unknown)"
        );
    }

    #[test]
    fn spi_validates_channels_and_options() {
        let store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        let reg = default_registry();

        // Missing both MOSI and MISO
        assert!(matches!(
            reg.decode("spi", &store, &DecodeRequest::new().with_channel("clk", 0)),
            Err(DecoderError::MissingChannel(_))
        ));
        // Invalid CPOL
        assert!(matches!(
            reg.decode(
                "spi",
                &store,
                &DecodeRequest::new()
                    .with_channel("clk", 0)
                    .with_channel("mosi", 1)
                    .with_option("cpol", json!(2)),
            ),
            Err(DecoderError::InvalidOption(_, _))
        ));
        // Invalid word_size
        assert!(matches!(
            reg.decode(
                "spi",
                &store,
                &DecodeRequest::new()
                    .with_channel("clk", 0)
                    .with_channel("mosi", 1)
                    .with_option("word_size", json!(3)),
            ),
            Err(DecoderError::InvalidOption(_, _))
        ));
    }

    // -------------------------------------------------------------------------
    // I2C tests
    // -------------------------------------------------------------------------

    #[test]
    fn i2c_decodes_write_repeated_start_read_and_nack_warning() {
        let store = synthesize_i2c_sequence();
        let reg = default_registry();
        let frames = reg
            .decode(
                "i2c",
                &store,
                &DecodeRequest::new()
                    .with_channel("scl", 0)
                    .with_channel("sda", 1),
            )
            .unwrap();

        let types: Vec<&str> = frames.iter().map(|f| f.frame_type.as_str()).collect();
        assert_eq!(
            types,
            vec![
                "start",
                "address",
                "data",
                "repeated_start",
                "address",
                "data",
                "stop",
                "start",
                "address",
                "stop",
            ]
        );

        // Write address 0x50 ACK
        assert_eq!(frames[1].fields["address"], json!(0x50));
        assert_eq!(frames[1].fields["rw"], json!("write"));
        assert_eq!(frames[1].fields["ack"], json!(true));
        assert_eq!(frames[1].severity, FrameSeverity::Normal);

        // Write data 0xAA ACK
        assert_eq!(frames[2].fields["value"], json!(0xAA));
        assert_eq!(frames[2].fields["ack"], json!(true));

        // Repeated START
        assert_eq!(frames[3].label, "Sr");

        // Read address 0x50 ACK
        assert_eq!(frames[4].fields["address"], json!(0x50));
        assert_eq!(frames[4].fields["rw"], json!("read"));
        assert_eq!(frames[4].fields["ack"], json!(true));

        // Read data 0x55 NACK
        assert_eq!(frames[5].fields["value"], json!(0x55));
        assert_eq!(frames[5].fields["ack"], json!(false));

        // Missing device at 0x3C -> Address NACK carries Warning severity
        assert_eq!(frames[8].fields["address"], json!(0x3C));
        assert_eq!(frames[8].fields["ack"], json!(false));
        assert_eq!(frames[8].severity, FrameSeverity::Warning);
    }

    /// I2C waveform builder for hand-made bus sequences: ch0 = SCL, ch1 = SDA, 1 MHz, with a
    /// quarter clock period of 8 samples.
    struct I2cWave {
        scl: Vec<bool>,
        sda: Vec<bool>,
    }

    impl I2cWave {
        const Q: usize = 8;

        fn new() -> Self {
            let mut wave = Self {
                scl: Vec::new(),
                sda: Vec::new(),
            };
            wave.push(true, true, 4 * Self::Q);
            wave
        }

        fn push(&mut self, scl: bool, sda: bool, samples: usize) -> &mut Self {
            self.scl.extend(std::iter::repeat_n(scl, samples));
            self.sda.extend(std::iter::repeat_n(sda, samples));
            self
        }

        fn start(&mut self) -> &mut Self {
            self.push(true, true, Self::Q).push(true, false, Self::Q).push(false, false, Self::Q)
        }

        fn repeated_start(&mut self) -> &mut Self {
            self.push(false, true, Self::Q).start()
        }

        fn stop(&mut self) -> &mut Self {
            self.push(false, false, Self::Q)
                .push(true, false, Self::Q)
                .push(true, true, 4 * Self::Q)
        }

        fn bit(&mut self, bit: bool) -> &mut Self {
            self.push(false, bit, Self::Q).push(true, bit, Self::Q).push(false, bit, Self::Q)
        }

        fn bits(&mut self, bits: &[u8]) -> &mut Self {
            for &b in bits {
                self.bit(b != 0);
            }
            self
        }

        fn byte(&mut self, byte: u8, ack: bool) -> &mut Self {
            for i in (0..8).rev() {
                self.bit((byte >> i) & 1 != 0);
            }
            self.bit(!ack)
        }

        fn store(&self) -> CaptureStore {
            let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
            let total = self.scl.len() as u64 + 64;
            store.fill_range(0, 0, total, true).unwrap();
            store.fill_range(1, 0, total, true).unwrap();
            for (ch, line) in [(0, &self.scl), (1, &self.sda)] {
                for (i, &level) in line.iter().enumerate() {
                    if !level {
                        store.set_sample(ch, i as u64, false).unwrap();
                    }
                }
            }
            store
        }
    }

    fn decode_i2c(store: &CaptureStore, options: &[(&str, serde_json::Value)]) -> Vec<bus_badger_core::DecodedFrame> {
        let mut request = DecodeRequest::new().with_channel("scl", 0).with_channel("sda", 1);
        for (key, value) in options {
            request = request.with_option(*key, value.clone());
        }
        default_registry().decode("i2c", store, &request).unwrap()
    }

    fn frame_types(frames: &[bus_badger_core::DecodedFrame]) -> Vec<&str> {
        frames.iter().map(|f| f.frame_type.as_str()).collect()
    }

    #[test]
    fn i2c_sda_change_in_the_same_sample_as_scl_rising_is_data_not_start_or_stop() {
        // A slow capture of a fast bus: SDA is set up so shortly before SCL rises that both
        // edges land in the same sample. SDA did not change while SCL was high.
        let mut wave = I2cWave::new();
        wave.start().byte(0x68 << 1, true);
        let mut sda = false; // the ACK bit that was just sent
        for i in (0..8).rev() {
            let bit = (0xA5u8 >> i) & 1 != 0;
            wave.push(false, sda, I2cWave::Q)
                .push(true, bit, I2cWave::Q)
                .push(false, bit, I2cWave::Q);
            sda = bit;
        }
        wave.bit(false).stop();

        let frames = decode_i2c(&wave.store(), &[]);
        assert_eq!(frame_types(&frames), ["start", "address", "data", "stop"], "{frames:#?}");
        assert_eq!(frames[2].fields["value"], json!(0xA5));
        assert_eq!(frames[2].fields["ack"], json!(true));
    }

    #[test]
    fn i2c_byte_cut_short_by_stop_or_repeated_start_is_reported() {
        // Three data bits, then STOP.
        let mut wave = I2cWave::new();
        wave.start().byte(0x50 << 1, true).byte(0x11, true).bits(&[1, 0, 1]).stop();
        let frames = decode_i2c(&wave.store(), &[]);
        assert_eq!(
            frame_types(&frames),
            ["start", "address", "data", "incomplete_byte", "stop"],
            "{frames:#?}"
        );
        let partial = &frames[3];
        assert_eq!(partial.severity, FrameSeverity::Warning);
        assert_eq!(partial.label, "Incomplete byte: 3 bits before STOP");
        assert_eq!(partial.fields["bits"], json!(3));
        assert_eq!(partial.fields["value"], json!(0b101));
        assert_eq!(partial.fields["before"], json!("stop"));
        assert!(partial.start_sample > frames[2].end_sample - 1);
        assert_eq!(partial.end_sample, frames[4].start_sample, "ends at the STOP condition");

        // Eight data bits but no ACK clock: the clock pulse that sets up the STOP condition
        // must not be taken for an ACK bit.
        let mut wave = I2cWave::new();
        wave.start().byte(0x50 << 1, true).bits(&[1, 1, 0, 0, 0, 0, 1, 1]).stop();
        let frames = decode_i2c(&wave.store(), &[]);
        assert_eq!(
            frame_types(&frames),
            ["start", "address", "incomplete_byte", "stop"],
            "{frames:#?}"
        );
        assert_eq!(frames[2].fields["bits"], json!(8));
        assert_eq!(frames[2].fields["value"], json!(0xC3));
        assert_eq!(
            frames[2].label,
            "Incomplete byte: 0xC3 without ACK/NACK bit before STOP"
        );

        // One data bit, then a repeated START.
        let mut wave = I2cWave::new();
        wave.start()
            .byte(0x50 << 1, true)
            .bits(&[0])
            .repeated_start()
            .byte((0x50 << 1) | 1, true)
            .byte(0x7E, false)
            .stop();
        let frames = decode_i2c(&wave.store(), &[]);
        assert_eq!(
            frame_types(&frames),
            ["start", "address", "incomplete_byte", "repeated_start", "address", "data", "stop"],
            "{frames:#?}"
        );
        assert_eq!(frames[2].label, "Incomplete byte: 1 bit before repeated START");
        assert_eq!(frames[2].fields["before"], json!("repeated_start"));
        assert_eq!(frames[5].fields["value"], json!(0x7E));

        // A complete transfer has nothing to report.
        let clean = decode_i2c(&synthesize_i2c_sequence(), &[]);
        assert!(clean.iter().all(|f| f.frame_type != "incomplete_byte"));
    }

    #[test]
    fn i2c_glitch_filter_ignores_short_sda_and_scl_pulses() {
        let build = |glitches: bool| {
            let mut wave = I2cWave::new();
            wave.start().byte(0x50 << 1, true).byte(0xF0, true).byte(0x0F, true).stop();
            if glitches {
                // Two-sample SDA dip while SCL is high during a 1 bit of the 0xF0 byte
                // (looks like a START followed by a STOP), and a one-sample SCL spike while
                // SCL is low in the 0x0F byte (looks like an extra clock pulse).
                let high_bit_scl_high = 32 + 3 * 8 + 9 * 24 + 8 + 2;
                assert!(wave.scl[high_bit_scl_high] && wave.sda[high_bit_scl_high]);
                wave.sda[high_bit_scl_high] = false;
                wave.sda[high_bit_scl_high + 1] = false;
                let scl_low = 32 + 3 * 8 + 18 * 24 + 4 * 24 + 3;
                assert!(!wave.scl[scl_low] && !wave.scl[scl_low - 1] && !wave.scl[scl_low + 1]);
                wave.scl[scl_low] = true;
            }
            wave.store()
        };
        let clean = build(false);
        let glitchy = build(true);
        let reference = decode_i2c(&clean, &[]);
        assert_eq!(
            frame_types(&reference),
            ["start", "address", "data", "data", "stop"]
        );

        // Filter off (the default): every blip is taken at face value, as before.
        let unfiltered = decode_i2c(&glitchy, &[]);
        assert_ne!(unfiltered, reference);
        assert!(frame_types(&unfiltered).contains(&"repeated_start"), "{unfiltered:#?}");
        assert_eq!(unfiltered, decode_i2c(&glitchy, &[("glitch_filter_ns", json!(0))]));

        // 3 us at 1 MHz: pulses shorter than three samples are ignored.
        let filtered = decode_i2c(&glitchy, &[("glitch_filter_ns", json!(3000))]);
        // The decoded data and timings survive filtering. Keep the evidence
        // of both suppressed pulses in the returned frames.
        assert_eq!(filtered[2].fields["filtered_sda"], 1);
        assert_eq!(filtered[3].fields["filtered_scl"], 1);
        let mut payload = filtered;
        for frame in &mut payload[2..4] {
            assert_eq!(frame.severity, FrameSeverity::Info);
            assert_eq!(frame.fields["issues"][0]["kind"], "filter");
            frame.fields.remove("filtered_scl");
            frame.fields.remove("filtered_sda");
            frame.fields.remove("issues");
            frame.severity = FrameSeverity::Normal;
        }
        assert_eq!(payload, reference);

        // On a clean capture the filter changes nothing.
        assert_eq!(decode_i2c(&clean, &[("glitch_filter_ns", json!(3000))]), reference);
        assert_eq!(
            decode_i2c(&synthesize_i2c_sequence(), &[("glitch_filter_ns", json!(3000))]),
            decode_i2c(&synthesize_i2c_sequence(), &[])
        );

        // A filter wider than the two-sample dip but not the real pulses still works; one
        // narrower than the dip does not remove it.
        assert_ne!(decode_i2c(&glitchy, &[("glitch_filter_ns", json!(2000))]), reference);
    }

    #[test]
    fn i2c_decodes_10bit_addresses() {
        // 10-bit address 0x2A5: first byte 11110 + A9 A8 + R/W, second byte A7..A0.
        let mut wave = I2cWave::new();
        wave.start()
            .byte(0xF0 | (0x2 << 1), true)
            .byte(0xA5, true)
            .byte(0x42, true)
            .repeated_start()
            .byte(0xF0 | (0x2 << 1) | 1, true)
            .byte(0x99, false)
            .stop();
        let frames = decode_i2c(&wave.store(), &[]);
        assert_eq!(
            frame_types(&frames),
            ["start", "address", "data", "repeated_start", "address", "data", "stop"],
            "{frames:#?}"
        );
        let write = &frames[1];
        assert_eq!(write.label, "0x2A5 W ACK");
        assert_eq!(write.fields["address"], json!(0x2A5));
        assert_eq!(write.fields["hex"], json!("0x2A5"));
        assert_eq!(write.fields["rw"], json!("write"));
        assert_eq!(write.fields["ten_bit"], json!(true));
        // Spans both address bytes: 2 x 9 clock periods of 24 samples, from the first SCL
        // rising edge to just after the 18th.
        assert_eq!(write.end_sample - write.start_sample, 17 * 24 + 1);
        assert_eq!(frames[2].fields["value"], json!(0x42));

        let read = &frames[4];
        assert_eq!(read.label, "0x2A5 R ACK");
        assert_eq!(read.fields["address"], json!(0x2A5));
        assert_eq!(read.fields["rw"], json!("read"));
        assert_eq!(read.fields["ten_bit"], json!(true));
        assert_eq!(frames[5].fields["value"], json!(0x99));
        assert_eq!(frames[5].fields["ack"], json!(false));

        // A NACKed probe of 0x78 (what a full 7-bit bus scan produces) stays a plain address
        // frame, and so does a 10-bit read prefix with no matching write before it.
        let mut wave = I2cWave::new();
        wave.start().byte(0x78 << 1, false).stop();
        wave.start().byte((0x79 << 1) | 1, true).byte(0x01, false).stop();
        // First address byte acknowledged, then STOP instead of the second byte.
        wave.start().byte(0x7A << 1, true).stop();
        let frames = decode_i2c(&wave.store(), &[]);
        assert_eq!(
            frame_types(&frames),
            ["start", "address", "stop", "start", "address", "data", "stop", "start", "address", "stop"],
            "{frames:#?}"
        );
        for (idx, addr, label) in [(1, 0x78, "0x78 W NACK"), (4, 0x79, "0x79 R ACK"), (8, 0x7A, "0x7A W ACK")] {
            assert_eq!(frames[idx].fields["address"], json!(addr));
            assert_eq!(frames[idx].label, label);
            assert!(!frames[idx].fields.contains_key("ten_bit"));
        }
    }

    #[test]
    fn registry_lists_builtin_decoders_and_errors_on_unknown_id() {
        let reg = default_registry();
        let ids: Vec<String> = reg.list().into_iter().map(|m| m.id).collect();
        assert!(ids.contains(&"uart".to_string()));
        assert!(ids.contains(&"spi".to_string()));
        assert!(ids.contains(&"i2c".to_string()));
        assert!(ids.contains(&"can".to_string()));
        assert!(ids.contains(&"onewire".to_string()));
        assert!(ids.contains(&"i2s".to_string()));
        assert!(ids.contains(&"swd".to_string()));

        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        assert!(matches!(
            reg.decode("nonexistent", &store, &DecodeRequest::new()),
            Err(DecoderError::NotFound(_))
        ));
    }

    #[test]
    fn unknown_option_keys_are_reported_instead_of_silently_ignored() {
        let reg = default_registry();
        let store = uart_capture_from_runs(&uart_frame_runs(0x55, 1), false);
        let good = DecodeRequest::new()
            .with_channel("rx", 0)
            .with_option("baud", json!(100_000));
        // `baudrate` is a typo for `baud`; `cpol` belongs to another decoder.
        let bad = good
            .clone()
            .with_option("baudrate", json!(9600))
            .with_option("cpol", json!(1));

        let expected = reg.decode("uart", &store, &good).unwrap();
        assert_eq!(frame_types(&expected), ["data"]);

        // Through the registry and through the decoder object (the path the MCP server and
        // the desktop backend use).
        let via_registry = reg.decode("uart", &store, &bad).unwrap();
        let via_object = reg.get("uart").unwrap().decode(&store, &bad).unwrap();
        assert_eq!(via_registry, via_object);

        assert_eq!(frame_types(&via_registry), ["unknown_option", "unknown_option", "data"]);
        let valid = "valid options: baud, data_bits, parity, stop_bits, bit_order, invert, auto_baud, invert_tx, sample_point, detail";
        assert_eq!(
            via_registry[0].label,
            format!("Unknown option 'baudrate' ignored ({valid})")
        );
        assert_eq!(via_registry[1].label, format!("Unknown option 'cpol' ignored ({valid})"));
        for warning in &via_registry[..2] {
            assert_eq!(warning.severity, FrameSeverity::Warning);
            assert_eq!((warning.start_sample, warning.end_sample), (0, 1));
            assert_eq!(
                warning.fields["valid_options"],
                json!(["baud", "data_bits", "parity", "stop_bits", "bit_order", "invert", "auto_baud", "invert_tx", "sample_point", "detail"])
            );
        }
        assert_eq!(via_registry[0].fields["option"], json!("baudrate"));
        // The decode itself is unaffected by the unknown keys.
        assert_eq!(&via_registry[2..], &expected[..]);

        // The warning sits on the first sample of the decoded range.
        let mut windowed = bad.clone();
        windowed.start_sample = Some(20);
        let frames = reg.decode("uart", &store, &windowed).unwrap();
        assert_eq!(frames[0].frame_type, "unknown_option");
        assert_eq!((frames[0].start_sample, frames[0].end_sample), (20, 21));

        // Strict check for callers that prefer a hard failure.
        assert!(reg.check_options("uart", &good).is_ok());
        match reg.check_options("uart", &bad) {
            Err(DecoderError::InvalidOption(key, message)) => {
                assert_eq!(key, "baudrate");
                assert_eq!(message, format!("unknown option for decoder 'uart' ({valid})"));
            }
            other => panic!("expected InvalidOption, got {other:?}"),
        }
        assert!(matches!(
            reg.check_options("nonexistent", &good),
            Err(DecoderError::NotFound(_))
        ));
        // An invalid value for a known option is still a hard error from decode.
        assert!(matches!(
            reg.decode("uart", &store, &bad.clone().with_option("data_bits", json!(12))),
            Err(DecoderError::InvalidOption(_, _))
        ));
    }

    #[test]
    fn every_declared_option_is_accepted_by_every_decoder() {
        // Passing each declared option with its default value must be a no-op: no
        // `unknown_option` warning, and the same frames as passing nothing.
        let reg = default_registry();
        let store = synthesize_i2c_sequence();
        for meta in reg.list() {
            let mut bare = DecodeRequest::new();
            for (index, channel) in meta.channels.iter().enumerate() {
                bare = bare.with_channel(channel.id.clone(), index % 2);
            }
            let mut with_defaults = bare.clone();
            for option in &meta.options {
                with_defaults = with_defaults.with_option(option.id.clone(), option.default.clone());
            }
            assert!(with_defaults.unknown_option_keys(&meta).is_empty());
            assert!(reg.check_options(&meta.id, &with_defaults).is_ok());

            // Not every decoder can run on this capture (e.g. UART at the default baud rate
            // needs a faster one); when it can, the defaults must change nothing.
            if let Ok(frames) = reg.decode(&meta.id, &store, &bare) {
                assert_eq!(reg.decode(&meta.id, &store, &with_defaults).unwrap(), frames, "{}", meta.id);
                assert!(frames.iter().all(|f| f.frame_type != "unknown_option"));
            }

            let unknown = bare.clone().with_option("no_such_option", json!(1));
            assert_eq!(unknown.unknown_option_keys(&meta), ["no_such_option"], "{}", meta.id);
            assert!(reg.check_options(&meta.id, &unknown).is_err(), "{}", meta.id);
        }
    }

    // -------------------------------------------------------------------------
    // CAN 2.0A/B synthesis & tests
    // -------------------------------------------------------------------------

    struct CanFrameSpec<'a> {
        id: u32,
        extended: bool,
        rtr: bool,
        dlc: u8,
        data: &'a [u8],
        ack: bool,
        corrupt_crc: bool,
        inject_stuff_error: bool,
    }

    /// CRC-15 of a CAN 2.0 frame, written as textbook polynomial long division so that it
    /// shares nothing with `can::can_crc15_step`: append 15 zero bits to the message and
    /// subtract (XOR) the generator x^15 + x^14 + x^10 + x^8 + x^7 + x^4 + x^3 + 1 wherever a
    /// leading 1 remains. What is left in the appended 15 bits is the CRC.
    fn reference_crc15(message_bits: &[u8]) -> u16 {
        const GENERATOR: [u8; 16] = [1, 1, 0, 0, 0, 1, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1];
        let mut work: Vec<u8> = message_bits.to_vec();
        work.extend([0u8; 15]);
        for i in 0..message_bits.len() {
            if work[i] == 1 {
                for (j, g) in GENERATOR.iter().enumerate() {
                    work[i + j] ^= g;
                }
            }
        }
        work[message_bits.len()..]
            .iter()
            .fold(0u16, |crc, &bit| (crc << 1) | u16::from(bit))
    }

    fn build_can_wire_bits(spec: &CanFrameSpec<'_>) -> Vec<u8> {
        let mut raw_stuffed_region = Vec::new();
        // SOF = 0
        raw_stuffed_region.push(0u8);
        if !spec.extended {
            for i in (0..11).rev() {
                raw_stuffed_region.push(((spec.id >> i) & 1) as u8);
            }
            raw_stuffed_region.push(u8::from(spec.rtr)); // RTR
            raw_stuffed_region.push(0); // IDE = 0
            raw_stuffed_region.push(0); // r0
        } else {
            let base = (spec.id >> 18) & 0x7FF;
            let ext = spec.id & 0x3FFFF;
            for i in (0..11).rev() {
                raw_stuffed_region.push(((base >> i) & 1) as u8);
            }
            raw_stuffed_region.push(1); // SRR = 1
            raw_stuffed_region.push(1); // IDE = 1
            for i in (0..18).rev() {
                raw_stuffed_region.push(((ext >> i) & 1) as u8);
            }
            raw_stuffed_region.push(u8::from(spec.rtr)); // RTR
            raw_stuffed_region.push(0); // r1
            raw_stuffed_region.push(0); // r0
        }
        for i in (0..4).rev() {
            raw_stuffed_region.push((spec.dlc >> i) & 1);
        }
        if !spec.rtr {
            for &byte in spec.data {
                for i in (0..8).rev() {
                    raw_stuffed_region.push((byte >> i) & 1);
                }
            }
        }

        // ISO 11898-1 CRC-15 over SOF..data, computed without the decoder's own CRC code.
        let mut crc = reference_crc15(&raw_stuffed_region);
        if spec.corrupt_crc {
            crc ^= 0x0001;
        }
        for i in (0..15).rev() {
            raw_stuffed_region.push(((crc >> i) & 1) as u8);
        }

        // Apply CAN 2.0 5-bit stuffing
        let mut wire = Vec::new();
        let mut run_bit = 2u8;
        let mut run_len = 0u8;
        let mut stuffed_error_done = false;
        for &b in &raw_stuffed_region {
            wire.push(b);
            if b == run_bit {
                run_len += 1;
            } else {
                run_bit = b;
                run_len = 1;
            }
            if run_len == 5 {
                let stuff = if spec.inject_stuff_error && !stuffed_error_done {
                    stuffed_error_done = true;
                    run_bit // Deliberate 6th identical bit -> stuff error!
                } else {
                    run_bit ^ 1
                };
                wire.push(stuff);
                run_bit = stuff;
                run_len = 1;
            }
        }

        // Fixed-form unstuffed trailer: CRC delim (1), ACK slot (0=ACK), ACK delim (1), 7x EOF (1), 3x IFS (1)
        wire.push(1);
        wire.push(u8::from(!spec.ack));
        wire.push(1);
        wire.extend(std::iter::repeat_n(1u8, 10));
        wire
    }

    fn synthesize_can(sample_rate: u64, bitrate: u64, frames: &[CanFrameSpec<'_>], invert: bool) -> CaptureStore {
        let bit_len = (sample_rate / bitrate).max(4);
        let mut all_bits = vec![1u8; 16]; // Initial recessive idle
        for f in frames {
            all_bits.extend(build_can_wire_bits(f));
            all_bits.extend(std::iter::repeat_n(1u8, 12)); // Inter-frame space
        }
        let total = (all_bits.len() as u64) * bit_len + 64;
        let mut store = CaptureStore::with_default_channels(sample_rate, 1).unwrap();
        let idle = !invert;
        store.fill_range(0, 0, total, idle).unwrap();

        for (idx, &b) in all_bits.iter().enumerate() {
            let level = if invert { b == 0 } else { b != 0 };
            let s = (idx as u64) * bit_len;
            store.fill_range(0, s, s + bit_len, level).unwrap();
        }
        store
    }

    #[test]
    fn can_decodes_standard_extended_rtr_and_bit_stuffing() {
        // Find a standard ID whose ISO 11898-1 CRC-15 ends with 5 identical bits (00000 or 11111),
        // exercising the trailing stuff bit right before the unstuffed CRC delimiter.
        let trailing_stuff_id = (0u32..=0x7FF)
            .find(|&candidate_id| {
                let mut bits = vec![0u8]; // SOF
                for i in (0..11).rev() {
                    bits.push(((candidate_id >> i) & 1) as u8);
                }
                bits.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1]); // RTR=0, IDE=0, r0=0, DLC=1
                for i in (0..8).rev() {
                    bits.push((0xA5u8 >> i) & 1);
                }
                let mut crc = 0u16;
                for &b in &bits {
                    crc = can::can_crc15_step(crc, b);
                }
                let tail5 = crc & 0x1F;
                tail5 == 0x00 || tail5 == 0x1F
            })
            .expect("must find CAN ID whose CRC ends with 5 identical bits");

        let specs = [
            // Standard 11-bit with 0x00 and 0xFF to exercise bit-stuffing heavily
            CanFrameSpec {
                id: 0x123,
                extended: false,
                rtr: false,
                dlc: 4,
                data: &[0x00, 0xFF, 0xA5, 0x5A],
                ack: true,
                corrupt_crc: false,
                inject_stuff_error: false,
            },
            // Extended 29-bit OBD-II / J1939 style frame
            CanFrameSpec {
                id: 0x18DA_F110,
                extended: true,
                rtr: false,
                dlc: 3,
                data: &[0x02, 0x01, 0x0C],
                ack: true,
                corrupt_crc: false,
                inject_stuff_error: false,
            },
            // Standard RTR frame (DLC=6, 0 wire data bytes)
            CanFrameSpec {
                id: 0x7DF,
                extended: false,
                rtr: true,
                dlc: 6,
                data: &[],
                ack: true,
                corrupt_crc: false,
                inject_stuff_error: false,
            },
            // Standard frame whose 15-bit CRC ends in 5 identical bits (trailing stuff bit before CRC delim)
            CanFrameSpec {
                id: trailing_stuff_id,
                extended: false,
                rtr: false,
                dlc: 1,
                data: &[0xA5],
                ack: true,
                corrupt_crc: false,
                inject_stuff_error: false,
            },
        ];

        let store = synthesize_can(10_000_000, 500_000, &specs, false);
        let reg = default_registry();
        let decoded = reg
            .decode(
                "can",
                &store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("bitrate", json!(500_000)),
            )
            .unwrap();

        assert_eq!(decoded.len(), 4);

        assert_eq!(decoded[0].frame_type, "can_frame");
        assert_eq!(decoded[0].severity, FrameSeverity::Normal);
        assert_eq!(decoded[0].fields["id"], json!(0x123));
        assert_eq!(decoded[0].fields["extended"], json!(false));
        assert_eq!(decoded[0].fields["data"], json!([0x00, 0xFF, 0xA5, 0x5A]));
        assert_eq!(decoded[0].fields["crc_ok"], json!(true));
        assert!(decoded[0].fields["stuff_bits"].as_u64().unwrap() >= 2);

        assert_eq!(decoded[1].fields["id"], json!(0x18DA_F110));
        assert_eq!(decoded[1].fields["extended"], json!(true));
        assert_eq!(decoded[1].fields["data"], json!([0x02, 0x01, 0x0C]));
        assert_eq!(decoded[1].fields["crc_ok"], json!(true));

        assert_eq!(decoded[2].fields["id"], json!(0x7DF));
        assert_eq!(decoded[2].fields["rtr"], json!(true));
        assert_eq!(decoded[2].fields["dlc"], json!(6));
        assert_eq!(decoded[2].fields["data"], json!([]));

        assert_eq!(decoded[3].frame_type, "can_frame");
        assert_eq!(decoded[3].severity, FrameSeverity::Normal);
        assert_eq!(decoded[3].fields["id"], json!(trailing_stuff_id));
        assert_eq!(decoded[3].fields["data"], json!([0xA5]));
        assert_eq!(decoded[3].fields["crc_ok"], json!(true));
        assert_eq!(decoded[3].fields["form_ok"], json!(true));
        assert_eq!(decoded[3].fields["ack"], json!(true));
    }

    #[test]
    fn can_flags_nack_crc_error_stuff_error_and_supports_invert() {
        let specs = [
            // Unacknowledged frame -> Warning
            CanFrameSpec {
                id: 0x201,
                extended: false,
                rtr: false,
                dlc: 2,
                data: &[0x11, 0x22],
                ack: false,
                corrupt_crc: false,
                inject_stuff_error: false,
            },
            // Corrupted CRC -> Error
            CanFrameSpec {
                id: 0x202,
                extended: false,
                rtr: false,
                dlc: 1,
                data: &[0x42],
                ack: true,
                corrupt_crc: true,
                inject_stuff_error: false,
            },
            // Bit-stuff error -> Error, followed by recovery on next valid frame
            CanFrameSpec {
                id: 0x000,
                extended: false,
                rtr: false,
                dlc: 2,
                data: &[0x00, 0x00],
                ack: true,
                corrupt_crc: false,
                inject_stuff_error: true,
            },
            // Valid recovery frame after stuff error
            CanFrameSpec {
                id: 0x333,
                extended: false,
                rtr: false,
                dlc: 1,
                data: &[0x99],
                ack: true,
                corrupt_crc: false,
                inject_stuff_error: false,
            },
        ];

        let store = synthesize_can(10_000_000, 500_000, &specs, true);
        let reg = default_registry();
        let decoded = reg
            .decode(
                "can",
                &store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("bitrate", json!(500_000))
                    .with_option("invert", json!(true)),
            )
            .unwrap();

        assert_eq!(decoded.len(), 4);
        assert_eq!(decoded[0].frame_type, "can_frame");
        assert_eq!(decoded[0].severity, FrameSeverity::Warning);
        assert_eq!(decoded[0].fields["ack"], json!(false));

        assert_eq!(decoded[1].frame_type, "crc_error");
        assert_eq!(decoded[1].severity, FrameSeverity::Error);
        assert_eq!(decoded[1].fields["crc_ok"], json!(false));

        assert_eq!(decoded[2].frame_type, "stuff_error");
        assert_eq!(decoded[2].severity, FrameSeverity::Error);

        assert_eq!(decoded[3].frame_type, "can_frame");
        assert_eq!(decoded[3].severity, FrameSeverity::Normal);
        assert_eq!(decoded[3].fields["id"], json!(0x333));
        assert_eq!(decoded[3].fields["data"], json!([0x99]));
    }

    #[test]
    fn can_validates_options() {
        let store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        let reg = default_registry();

        assert!(matches!(
            reg.decode(
                "can",
                &store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("bitrate", json!(0)),
            ),
            Err(DecoderError::InvalidOption(_, _))
        ));
        assert!(matches!(
            reg.decode(
                "can",
                &store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("sample_point", json!(99.0)),
            ),
            Err(DecoderError::InvalidOption(_, _))
        ));
        // 1 MHz sample rate cannot sample 1 Mbps CAN (< 2x Nyquist)
        assert!(matches!(
            reg.decode(
                "can",
                &store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("bitrate", json!(1_000_000)),
            ),
            Err(DecoderError::InvalidOption(_, _))
        ));
    }

    /// Destuffed bits SOF..data of a CAN 2.0 data frame (what the CRC is computed over).
    fn can_crc_input_bits(id: u32, extended: bool, dlc: u8, data: &[u8]) -> Vec<u8> {
        let mut bits = vec![0u8];
        if extended {
            bits.extend((0..11).rev().map(|i| ((id >> (18 + i)) & 1) as u8));
            bits.extend([1, 1]); // SRR, IDE
            bits.extend((0..18).rev().map(|i| ((id >> i) & 1) as u8));
            bits.extend([0, 0, 0]); // RTR, r1, r0
        } else {
            bits.extend((0..11).rev().map(|i| ((id >> i) & 1) as u8));
            bits.extend([0, 0, 0]); // RTR, IDE, r0
        }
        bits.extend((0..4).rev().map(|i| (dlc >> i) & 1));
        for byte in data {
            bits.extend((0..8).rev().map(|i| (byte >> i) & 1));
        }
        bits
    }

    /// Known answers for CRC-15/CAN that come from outside this code base, checked against
    /// the decoder's CRC and against the test generator's reference CRC.
    #[test]
    fn can_crc15_matches_known_answers() {
        let decoder_crc = |bits: &[u8]| bits.iter().fold(0u16, |crc, &b| can::can_crc15_step(crc, b));

        // The "check" value of CRC-15/CAN in the catalogue of parametrised CRC algorithms
        // (poly 0x4599, init 0, no reflection, no final XOR): the ASCII string "123456789".
        let check_bits: Vec<u8> = b"123456789"
            .iter()
            .flat_map(|byte| (0..8).rev().map(move |i| (byte >> i) & 1))
            .collect();
        assert_eq!(decoder_crc(&check_bits), 0x059E);
        assert_eq!(reference_crc15(&check_bits), 0x059E);

        // CRC fields transmitted by a real MCP2515 controller, read off the wire in the
        // sigrok-dumps captures mcp2515dm-bm-125kbits_msg_222_5bytes.sr and
        // ..._extmsg_11223344_7bytes.sr (see tests/fixtures/README.md).
        let std_frame = can_crc_input_bits(0x222, false, 5, &[0x00, 0x11, 0x22, 0x33, 0x44]);
        assert_eq!(decoder_crc(&std_frame), 0x66DA);
        assert_eq!(reference_crc15(&std_frame), 0x66DA);

        let ext_frame = can_crc_input_bits(
            0x1122_3344,
            true,
            7,
            &[0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66],
        );
        assert_eq!(decoder_crc(&ext_frame), 0x0D30);
        assert_eq!(reference_crc15(&ext_frame), 0x0D30);
    }

    /// Render raw wire bits (1 = recessive) with a fixed number of samples per bit.
    fn can_capture_from_bits(sample_rate: u64, samples_per_bit: u64, bits: &[u8]) -> CaptureStore {
        let runs: Vec<(u8, u64)> = bits.iter().map(|&b| (b, samples_per_bit)).collect();
        can_capture_from_runs(sample_rate, &runs)
    }

    /// Render `(level, length in samples)` runs, followed by a recessive tail.
    fn can_capture_from_runs(sample_rate: u64, runs: &[(u8, u64)]) -> CaptureStore {
        let total: u64 = runs.iter().map(|(_, n)| n).sum::<u64>() + 64;
        let mut store = CaptureStore::with_default_channels(sample_rate, 1).unwrap();
        store.fill_range(0, 0, total, true).unwrap();
        let mut pos = 0;
        for &(level, len) in runs {
            store.fill_range(0, pos, pos + len, level != 0).unwrap();
            pos += len;
        }
        store
    }

    fn plain_can_frame(id: u32, data: &[u8]) -> CanFrameSpec<'_> {
        CanFrameSpec {
            id,
            extended: false,
            rtr: false,
            dlc: data.len() as u8,
            data,
            ack: true,
            corrupt_crc: false,
            inject_stuff_error: false,
        }
    }

    fn decode_can(store: &CaptureStore, bitrate: u64) -> Vec<bus_badger_core::DecodedFrame> {
        default_registry()
            .decode(
                "can",
                store,
                &DecodeRequest::new()
                    .with_channel("rx", 0)
                    .with_option("bitrate", json!(bitrate)),
            )
            .unwrap()
    }

    /// Apply CAN bit stuffing to a destuffed bit sequence.
    fn can_stuff(bits: &[u8]) -> Vec<u8> {
        let mut wire = Vec::new();
        let (mut run_bit, mut run_len) = (2u8, 0u8);
        for &b in bits {
            wire.push(b);
            if b == run_bit {
                run_len += 1;
            } else {
                run_bit = b;
                run_len = 1;
            }
            if run_len == 5 {
                run_bit ^= 1;
                run_len = 1;
                wire.push(run_bit);
            }
        }
        wire
    }

    /// The arbitration and control field of a CAN FD frame, plus enough of a body to look
    /// like one on the wire. The body is not a valid FD frame (no stuff count, CRC-17 or
    /// fixed stuff bits). With `res_recessive` the bit after FDF is recessive, which marks
    /// a frame format later than CAN FD (CAN XL): the decoder must give up there and not
    /// look at the body. (Valid CAN FD frames are tested in `tests/can_fd.rs` and against
    /// real captures in `tests/golden_corpus.rs`.)
    fn can_fd_wire_bits(id: u32, extended: bool, res_recessive: bool) -> Vec<u8> {
        let mut bits = vec![0u8]; // SOF
        if extended {
            bits.extend((0..11).rev().map(|i| ((id >> (18 + i)) & 1) as u8));
            bits.extend([1, 1]); // SRR, IDE
            bits.extend((0..18).rev().map(|i| ((id >> i) & 1) as u8));
            bits.push(0); // RRS
        } else {
            bits.extend((0..11).rev().map(|i| ((id >> i) & 1) as u8));
            bits.extend([0, 0]); // RRS, IDE
        }
        bits.extend([1, u8::from(res_recessive), 0, 0]); // FDF (recessive), res, BRS, ESI
        bits.extend([1, 0, 0, 1]); // DLC 9 = 12 data bytes
        for byte in [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC] {
            bits.extend((0..8).rev().map(|i| (byte >> i) & 1));
        }
        bits.extend([1, 0, 1, 1, 0, 1, 0, 0, 1, 1, 0, 1, 0, 1, 1, 0, 0, 1, 0, 1, 0]); // "CRC"
        let mut wire = can_stuff(&bits);
        wire.extend([1, 0, 1]); // CRC delimiter, ACK, ACK delimiter
        wire.extend([1u8; 10]); // EOF + intermission
        wire
    }

    #[test]
    fn frames_of_an_unsupported_format_are_reported_as_such_and_decoding_resumes() {
        let follow_up = plain_can_frame(0x321, &[0xDE, 0xAD]);
        for (id, extended) in [(0x555u32, false), (0x1ABC_DEF0, true)] {
            let mut bits = vec![1u8; 16];
            bits.extend(can_fd_wire_bits(id, extended, true));
            bits.extend([1u8; 4]);
            bits.extend(build_can_wire_bits(&follow_up));
            let store = can_capture_from_bits(10_000_000, 20, &bits);
            let decoded = decode_can(&store, 500_000);

            let types: Vec<&str> = decoded.iter().map(|f| f.frame_type.as_str()).collect();
            assert_eq!(types, ["can_fd", "can_frame"], "id {id:#X}: {decoded:#?}");

            let fd = &decoded[0];
            assert_eq!(fd.severity, FrameSeverity::Warning);
            assert!(
                fd.label.contains("the bit after FDF is recessive")
                    && fd.label.contains("not supported by this decoder"),
                "{}",
                fd.label
            );
            assert_eq!(fd.fields["id"], json!(id));
            assert_eq!(fd.fields["extended"], json!(extended));
            assert_eq!(fd.fields["fd"], json!(true));
            assert_eq!(fd.fields["supported"], json!(false));
            assert_eq!(fd.fields["reason"], json!("reserved_bit_recessive"));
            assert_eq!(fd.start_sample, 16 * 20, "starts at SOF");
            // Ends with the frame: after EOF, before the next frame's SOF.
            let fd_bits = can_fd_wire_bits(id, extended, true).len() as u64;
            let frame_end = (16 + fd_bits - 3) * 20;
            assert!(
                fd.end_sample.abs_diff(frame_end) <= 20,
                "end {} vs end of EOF {frame_end}",
                fd.end_sample
            );
            assert!(fd.end_sample <= decoded[1].start_sample);

            assert_eq!(decoded[1].severity, FrameSeverity::Normal);
            assert_eq!(decoded[1].fields["id"], json!(0x321));
            assert_eq!(decoded[1].fields["data"], json!([0xDE, 0xAD]));
        }
    }

    #[test]
    fn can_fd_frame_with_a_bogus_crc_field_is_an_error_and_decoding_resumes() {
        // CAN FD frames are decoded. This one has a CAN FD header and data field followed
        // by 21 arbitrary bits where the stuff count, CRC-17 and fixed stuff bits belong.
        let follow_up = plain_can_frame(0x321, &[0xDE, 0xAD]);
        for (id, extended) in [(0x555u32, false), (0x1ABC_DEF0, true)] {
            let mut bits = vec![1u8; 16];
            bits.extend(can_fd_wire_bits(id, extended, false));
            bits.extend([1u8; 4]);
            bits.extend(build_can_wire_bits(&follow_up));
            let store = can_capture_from_bits(10_000_000, 20, &bits);
            let decoded = decode_can(&store, 500_000);

            let types: Vec<&str> = decoded.iter().map(|f| f.frame_type.as_str()).collect();
            assert_eq!(types, ["crc_error", "can_frame"], "id {id:#X}: {decoded:#?}");
            let fd = &decoded[0];
            assert_eq!(fd.severity, FrameSeverity::Error);
            assert_eq!(fd.fields["fd"], json!(true));
            assert_eq!(fd.fields["id"], json!(id));
            assert_eq!(fd.fields["extended"], json!(extended));
            assert_eq!(fd.fields["dlc"], json!(9));
            assert_eq!(
                fd.fields["data"],
                json!([0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC])
            );
            assert_eq!(fd.fields["crc_ok"], json!(false));
            assert_eq!(fd.start_sample, 16 * 20, "starts at SOF");
            assert!(fd.end_sample <= decoded[1].start_sample);
            assert_eq!(decoded[1].severity, FrameSeverity::Normal);
            assert_eq!(decoded[1].fields["data"], json!([0xDE, 0xAD]));
        }
    }

    #[test]
    fn can_capture_or_window_starting_inside_a_frame_reports_no_false_error() {
        let first = plain_can_frame(0x123, &[0x00, 0xFF, 0xA5, 0x5A, 0x12, 0x34, 0x56, 0x78]);
        let second = plain_can_frame(0x456, &[0xC0, 0xFF, 0xEE]);
        let first_bits = build_can_wire_bits(&first);
        let second_bits = build_can_wire_bits(&second);

        // Cut the first frame at every bit position: whatever is left of it must never show
        // up as a frame or as an error, and the next frame must always be decoded.
        for cut in 1..first_bits.len() - 10 {
            let mut bits = first_bits[cut..].to_vec();
            bits.extend(&second_bits);
            let store = can_capture_from_bits(10_000_000, 20, &bits);
            let decoded = decode_can(&store, 500_000);
            assert_eq!(decoded.len(), 1, "cut at bit {cut}: {decoded:#?}");
            assert_eq!(decoded[0].frame_type, "can_frame", "cut at bit {cut}");
            assert_eq!(decoded[0].fields["id"], json!(0x456), "cut at bit {cut}");
            assert_eq!(decoded[0].severity, FrameSeverity::Normal);
        }

        // The same through a decode window (`start_sample`) on a complete capture.
        let mut bits = vec![1u8; 16];
        bits.extend(&first_bits);
        bits.extend(&second_bits);
        let store = can_capture_from_bits(10_000_000, 20, &bits);
        for cut in 1..first_bits.len() - 10 {
            let mut request = DecodeRequest::new()
                .with_channel("rx", 0)
                .with_option("bitrate", json!(500_000));
            request.start_sample = Some((16 + cut as u64) * 20 + 7);
            let decoded = default_registry().decode("can", &store, &request).unwrap();
            assert_eq!(decoded.len(), 1, "window from bit {cut}: {decoded:#?}");
            assert_eq!(decoded[0].fields["id"], json!(0x456), "window from bit {cut}");
        }
    }

    #[test]
    fn can_frame_right_at_the_start_of_a_capture_is_still_decoded() {
        // Less than seven recessive bit times before SOF: the bus was not seen idle, but a
        // frame that passes every check is accepted anyway.
        let frame = plain_can_frame(0x2A5, &[0x01, 0x02, 0x03]);
        for idle_bits in 0..7 {
            let mut bits = vec![1u8; idle_bits];
            bits.extend(build_can_wire_bits(&frame));
            let store = can_capture_from_bits(10_000_000, 20, &bits);
            let decoded = decode_can(&store, 500_000);
            if idle_bits == 0 {
                // The capture starts dominant: SOF's falling edge is not in the capture, so
                // there is nothing to find. No frame, and no error either.
                assert!(decoded.is_empty(), "{decoded:#?}");
                continue;
            }
            assert_eq!(decoded.len(), 1, "{idle_bits} idle bits: {decoded:#?}");
            assert_eq!(decoded[0].frame_type, "can_frame");
            assert_eq!(decoded[0].fields["id"], json!(0x2A5));
            assert_eq!(decoded[0].fields["data"], json!([0x01, 0x02, 0x03]));
        }
    }

    #[test]
    fn can_error_frame_is_reported_as_an_error_frame() {
        let good = plain_can_frame(0x321, &[0x42]);
        // A frame that is destroyed by an active error flag in its data field: six dominant
        // bits (lengthened to up to twelve when other nodes react with flags of their own),
        // then the eight recessive bits of the error delimiter and three of intermission.
        for flag_bits in [6usize, 7, 9, 12] {
            let victim = build_can_wire_bits(&plain_can_frame(0x155, &[0xAA, 0x55, 0xAA]));
            let mut bits = vec![1u8; 16];
            bits.extend(&victim[..30]);
            assert_eq!(victim[29], 1, "flag must start after a recessive bit in this test");
            bits.extend(vec![0u8; flag_bits]);
            bits.extend([1u8; 8 + 3]);
            bits.extend(build_can_wire_bits(&good));
            let store = can_capture_from_bits(10_000_000, 20, &bits);
            let decoded = decode_can(&store, 500_000);

            let types: Vec<&str> = decoded.iter().map(|f| f.frame_type.as_str()).collect();
            assert_eq!(types, ["error_frame", "can_frame"], "{flag_bits}-bit flag: {decoded:#?}");
            let err = &decoded[0];
            assert_eq!(err.severity, FrameSeverity::Error);
            assert_eq!(err.label, "CAN ERROR FRAME");
            assert_eq!(err.start_sample, 16 * 20, "starts at the SOF of the destroyed frame");
            assert_eq!(err.fields["flag_start_sample"], json!((16 + 30) * 20));
            assert_eq!(err.fields["flag_bits"], json!(flag_bits));
            // Ends with the error delimiter.
            assert_eq!(err.end_sample, (16 + 30 + flag_bits as u64 + 8) * 20);
            assert_eq!(decoded[1].fields["id"], json!(0x321));
        }
    }

    #[test]
    fn can_overload_frame_is_reported_as_an_overload_frame() {
        let first = build_can_wire_bits(&plain_can_frame(0x100, &[0x01]));
        let second = build_can_wire_bits(&plain_can_frame(0x200, &[0x02]));
        // `build_can_wire_bits` ends with 7 EOF bits and 3 intermission bits. An overload
        // flag starts at the first or second bit of the intermission.
        for intermission_bits_before_flag in [0usize, 1] {
            let mut bits = vec![1u8; 16];
            bits.extend(&first[..first.len() - 3 + intermission_bits_before_flag]);
            let flag_start = bits.len() as u64 * 20;
            bits.extend([0u8; 6]);
            bits.extend([1u8; 8 + 3]);
            bits.extend(&second);
            let store = can_capture_from_bits(10_000_000, 20, &bits);
            let decoded = decode_can(&store, 500_000);

            let types: Vec<&str> = decoded.iter().map(|f| f.frame_type.as_str()).collect();
            assert_eq!(
                types,
                ["can_frame", "overload_frame", "can_frame"],
                "flag after {intermission_bits_before_flag} intermission bits: {decoded:#?}"
            );
            assert_eq!(decoded[0].severity, FrameSeverity::Normal, "the frame before is intact");
            let overload = &decoded[1];
            assert_eq!(overload.severity, FrameSeverity::Warning);
            assert_eq!(overload.label, "CAN OVERLOAD FRAME");
            assert_eq!(overload.start_sample, flag_start);
            assert_eq!(overload.end_sample, flag_start + (6 + 8) * 20);
            assert_eq!(decoded[2].fields["id"], json!(0x200));
        }

        // Six dominant bits that begin a frame after a normal, complete intermission are an
        // error frame (a stuff error at the start of a frame), not an overload frame.
        let mut bits = vec![1u8; 16];
        bits.extend(&first);
        bits.extend([0u8; 6]);
        bits.extend([1u8; 8 + 3]);
        bits.extend(&second);
        let store = can_capture_from_bits(10_000_000, 20, &bits);
        let types: Vec<String> = decode_can(&store, 500_000)
            .into_iter()
            .map(|f| f.frame_type)
            .collect();
        assert_eq!(types, ["can_frame", "error_frame", "can_frame"]);
    }

    #[test]
    fn can_decodes_at_two_samples_per_bit() {
        // 250 kbit/s captured at 500 kHz. The 75 % sample point of a bit that starts at
        // sample n is at n + 1.5, which is inside sample n + 1 (not n + 2, the next bit).
        let frames = [
            plain_can_frame(0x123, &[0x00, 0xFF, 0xA5, 0x5A]),
            plain_can_frame(0x7F0, &[0x0F, 0xF0, 0x00, 0x00, 0xFF]),
        ];
        let mut bits = vec![1u8; 16];
        for frame in &frames {
            bits.extend(build_can_wire_bits(frame));
            bits.extend([1u8; 12]);
        }
        let store = can_capture_from_bits(500_000, 2, &bits);
        let decoded = decode_can(&store, 250_000);
        assert_eq!(decoded.len(), 2, "{decoded:#?}");
        for (frame, spec) in decoded.iter().zip(&frames) {
            assert_eq!(frame.frame_type, "can_frame");
            assert_eq!(frame.severity, FrameSeverity::Normal);
            assert_eq!(frame.fields["id"], json!(spec.id));
            assert_eq!(frame.fields["data"], json!(spec.data));
        }
    }

    #[test]
    fn can_follows_a_transmitter_whose_clock_is_three_percent_slow() {
        // The decoder is told 10 kbit/s (100 samples per bit); the node sends 103 samples
        // per bit. The data makes the wire alternate five dominant and five recessive bits,
        // so the recessive -> dominant edges the clock synchronises on are ten bits apart
        // and each arrives 0.3 bit times late. The clock has to follow an edge that far
        // out: once it lets one pass, the error only grows until a bit is read twice.
        let frames = [
            plain_can_frame(0x555, &[0x83, 0xE0, 0xF8, 0x3E, 0x0F, 0x83, 0xE0, 0xF8]),
            plain_can_frame(0x2AA, &[0x0F, 0x83, 0xE0, 0xF8]),
        ];
        let mut bits = vec![1u8; 16];
        let mut longest_gap = 0;
        for frame in &frames {
            let wire = build_can_wire_bits(frame);
            let falls: Vec<usize> = (1..wire.len()).filter(|&i| wire[i - 1] == 1 && wire[i] == 0).collect();
            longest_gap = longest_gap.max(falls.windows(2).map(|w| w[1] - w[0]).max().unwrap());
            bits.extend(wire);
            bits.extend([1u8; 12]);
        }
        assert_eq!(longest_gap, 10, "the test data must contain ten-bit gaps between falling edges");

        let store = can_capture_from_bits(1_000_000, 103, &bits);
        let decoded = decode_can(&store, 10_000);
        assert_eq!(decoded.len(), 2, "{decoded:#?}");
        for (frame, spec) in decoded.iter().zip(&frames) {
            assert_eq!(frame.frame_type, "can_frame", "{frame:#?}");
            assert_eq!(frame.severity, FrameSeverity::Normal);
            assert_eq!(frame.fields["id"], json!(spec.id));
            assert_eq!(frame.fields["data"], json!(spec.data));
        }
    }

    #[test]
    fn can_recovers_a_stuff_bit_captured_as_a_single_sample() {
        // Seen in a real NMEA 2000 capture at two samples per bit: a recessive stuff bit
        // between two dominant runs is only one sample wide (slow rising edge), and the
        // following bits arrive one sample early. The sample point never sees the stuff bit,
        // but the edges show it. This must decode, not be reported as a stuff error.
        let spec = plain_can_frame(0x123, &[0x00, 0x00, 0x00, 0x7F]);
        let wire = build_can_wire_bits(&spec);
        // Find a recessive stuff bit: a 1 between two runs of five 0s.
        let stuff_idx = (5..wire.len() - 5)
            .find(|&i| {
                wire[i] == 1
                    && wire[i - 5..i].iter().all(|&b| b == 0)
                    && wire[i + 1..i + 6].iter().all(|&b| b == 0)
            })
            .expect("frame has a recessive stuff bit between dominant runs");

        let mut runs: Vec<(u8, u64)> = vec![(1, 32)];
        for (i, &bit) in wire.iter().enumerate() {
            runs.push((bit, if i == stuff_idx { 1 } else { 2 }));
        }
        let store = can_capture_from_runs(500_000, &runs);
        let decoded = decode_can(&store, 250_000);
        assert_eq!(decoded.len(), 1, "{decoded:#?}");
        assert_eq!(decoded[0].frame_type, "can_frame", "{}", decoded[0].label);
        assert_eq!(decoded[0].severity, FrameSeverity::Normal);
        assert_eq!(decoded[0].fields["id"], json!(0x123));
        assert_eq!(decoded[0].fields["data"], json!([0x00, 0x00, 0x00, 0x7F]));

        // A real stuff error (no opposite-level pulse at all) is still an error.
        let mut runs: Vec<(u8, u64)> = vec![(1, 32)];
        for (i, &bit) in wire.iter().enumerate() {
            runs.push((if i == stuff_idx { 0 } else { bit }, 2));
        }
        let store = can_capture_from_runs(500_000, &runs);
        let decoded = decode_can(&store, 250_000);
        assert_eq!(decoded[0].frame_type, "stuff_error", "{decoded:#?}");
    }

    // -------------------------------------------------------------------------
    // 1-Wire synthesis & tests
    // -------------------------------------------------------------------------

    enum OwEvent {
        Reset { presence: bool },
        Byte(u8),
        Glitch,
    }

    fn synthesize_onewire(sample_rate: u64, overdrive: bool, events: &[OwEvent]) -> CaptureStore {
        let us = |v: f64| -> u64 { ((v * 1e-6) * (sample_rate as f64)).round() as u64 };
        let mut pulses: Vec<(u64, u64)> = Vec::new();
        let mut t = us(50.0);

        for ev in events {
            match *ev {
                OwEvent::Glitch => {
                    pulses.push((t, t + 1)); // 1-sample spike
                    t += us(20.0);
                }
                OwEvent::Reset { presence } => {
                    let reset_len = us(if overdrive { 56.0 } else { 500.0 });
                    pulses.push((t, t + reset_len));
                    t += reset_len;
                    if presence {
                        let gap = us(if overdrive { 4.0 } else { 30.0 });
                        let pres_len = us(if overdrive { 12.0 } else { 100.0 });
                        t += gap;
                        pulses.push((t, t + pres_len));
                        t += pres_len + us(if overdrive { 30.0 } else { 300.0 });
                    } else {
                        t += us(if overdrive { 60.0 } else { 480.0 });
                    }
                }
                OwEvent::Byte(byte) => {
                    for bit_idx in 0..8 {
                        let bit = (byte >> bit_idx) & 1;
                        let low = us(if overdrive {
                            if bit == 1 { 1.5 } else { 9.0 }
                        } else if bit == 1 {
                            6.0
                        } else {
                            65.0
                        });
                        let slot = us(if overdrive { 14.0 } else { 80.0 });
                        pulses.push((t, t + low));
                        t += slot;
                    }
                }
            }
        }

        let total = t + us(100.0);
        let mut store = CaptureStore::with_default_channels(sample_rate, 1).unwrap();
        store.fill_range(0, 0, total, true).unwrap();
        for (s, e) in pulses {
            store.fill_range(0, s, e, false).unwrap();
        }
        store
    }

    #[test]
    fn onewire_decodes_standard_reset_presence_rom_commands_and_data() {
        let store = synthesize_onewire(
            4_000_000,
            false,
            &[
                OwEvent::Glitch,
                OwEvent::Reset { presence: true },
                OwEvent::Byte(0xCC), // SKIP ROM
                OwEvent::Byte(0x44), // DS18B20 Convert T
                OwEvent::Reset { presence: false },
                OwEvent::Reset { presence: true },
                OwEvent::Byte(0x33), // READ ROM
                OwEvent::Byte(0x28), // DS18B20 family code
            ],
        );

        let reg = default_registry();
        let frames = reg
            .decode("onewire", &store, &DecodeRequest::new().with_channel("owr", 0))
            .unwrap();

        assert_eq!(frames.len(), 7);
        assert_eq!(frames[0].frame_type, "reset");
        assert_eq!(frames[0].fields["presence"], json!(true));
        // This fixture gives 30 + 100 + 300 = 430 µs from reset release
        // to the command. Preserve the bytes but report the short recovery.
        assert_eq!(frames[0].severity, FrameSeverity::Warning);
        assert_eq!(frames[0].fields["issues"][0]["code"], "reset_recovery");

        assert_eq!(frames[1].frame_type, "rom_command");
        assert_eq!(frames[1].fields["value"], json!(0xCC));
        assert_eq!(frames[1].fields["command"], json!("SKIP ROM"));

        assert_eq!(frames[2].frame_type, "data");
        assert_eq!(frames[2].fields["value"], json!(0x44));

        // Reset with no slave presence -> Warning
        assert_eq!(frames[3].frame_type, "reset");
        assert_eq!(frames[3].fields["presence"], json!(false));
        assert_eq!(frames[3].severity, FrameSeverity::Warning);

        assert_eq!(frames[4].frame_type, "reset");
        assert_eq!(frames[4].fields["presence"], json!(true));

        assert_eq!(frames[5].frame_type, "rom_command");
        assert_eq!(frames[5].fields["command"], json!("READ ROM"));

        assert_eq!(frames[6].frame_type, "data");
        assert_eq!(frames[6].fields["value"], json!(0x28));
    }

    /// Build a 1-Wire capture from explicit time slots. Each slot is a list of
    /// `(low_start_us, low_len_us)` pulses relative to the slot start, plus the slot length.
    fn synthesize_onewire_slots(
        sample_rate: u64,
        reset_us: f64,
        presence: (f64, f64),
        slots: &[(&[(f64, f64)], f64)],
    ) -> CaptureStore {
        let us = |v: f64| -> u64 { ((v * 1e-6) * (sample_rate as f64)).round() as u64 };
        let mut pulses: Vec<(u64, u64)> = Vec::new();
        let mut t = us(50.0);
        pulses.push((t, t + us(reset_us)));
        t += us(reset_us) + us(presence.0);
        pulses.push((t, t + us(presence.1)));
        t += us(presence.1) + us(reset_us);
        for (lows, slot_len) in slots {
            for (start, len) in *lows {
                pulses.push((t + us(*start), t + us(*start) + us(*len)));
            }
            t += us(*slot_len);
        }
        let mut store = CaptureStore::with_default_channels(sample_rate, 1).unwrap();
        store.fill_range(0, 0, t + us(200.0), true).unwrap();
        for (s, e) in pulses {
            store.fill_range(0, s, e, false).unwrap();
        }
        store
    }

    /// Regression: a slave answers a read slot with 0 by holding the bus low only until
    /// shortly after the master sample point (15 us). Real DS18B20s hold for 26-30 us (see the
    /// golden corpus). The decoder used to call every low pulse under 30 us a 1.
    #[test]
    fn onewire_standard_slave_read_zero_slots_decode_as_zero() {
        // 0xCC written by the master, then a byte read from the slave: bits (LSB first)
        // 1,0,1,0,0,1,1,0 = 0x65, where each 0 is a short slave-held low.
        let w1: &[(f64, f64)] = &[(0.0, 6.0)];
        let w0: &[(f64, f64)] = &[(0.0, 65.0)];
        let r1: &[(f64, f64)] = &[(0.0, 10.0)];
        let r0_short: &[(f64, f64)] = &[(0.0, 17.0)];
        let r0_typ: &[(f64, f64)] = &[(0.0, 28.0)];
        let slots: Vec<(&[(f64, f64)], f64)> = vec![
            // 0xCC = 0,0,1,1,0,0,1,1 LSB first
            (w0, 80.0), (w0, 80.0), (w1, 80.0), (w1, 80.0),
            (w0, 80.0), (w0, 80.0), (w1, 80.0), (w1, 80.0),
            (r1, 70.0), (r0_short, 70.0), (r1, 70.0), (r0_typ, 70.0),
            (r0_typ, 70.0), (r1, 70.0), (r1, 70.0), (r0_short, 70.0),
        ];
        let store = synthesize_onewire_slots(2_000_000, 500.0, (30.0, 100.0), &slots);
        let frames = default_registry()
            .decode("onewire", &store, &DecodeRequest::new().with_channel("owr", 0))
            .unwrap();
        let values: Vec<u64> = frames
            .iter()
            .filter(|f| f.frame_type != "reset")
            .map(|f| f.fields["value"].as_u64().unwrap())
            .collect();
        assert_eq!(values, vec![0xCC, 0x65], "{frames:?}");
    }

    /// Regression: same defect at overdrive speed, where the master samples within 2 us and
    /// the old threshold treated every low pulse under 4 us as a 1.
    #[test]
    fn onewire_overdrive_slave_read_zero_slots_decode_as_zero() {
        let w1: &[(f64, f64)] = &[(0.0, 1.0)];
        let w0: &[(f64, f64)] = &[(0.0, 8.0)];
        let r0: &[(f64, f64)] = &[(0.0, 3.2)];
        let slots: Vec<(&[(f64, f64)], f64)> = vec![
            // 0x3C = 0,0,1,1,1,1,0,0 LSB first
            (w0, 12.0), (w0, 12.0), (w1, 12.0), (w1, 12.0),
            (w1, 12.0), (w1, 12.0), (w0, 12.0), (w0, 12.0),
            // 0x0F read back: 1,1,1,1 then four slave zeros
            (w1, 12.0), (w1, 12.0), (w1, 12.0), (w1, 12.0),
            (r0, 12.0), (r0, 12.0), (r0, 12.0), (r0, 12.0),
        ];
        let store = synthesize_onewire_slots(20_000_000, 56.0, (4.0, 12.0), &slots);
        let frames = default_registry()
            .decode(
                "onewire",
                &store,
                &DecodeRequest::new()
                    .with_channel("owr", 0)
                    .with_option("speed", json!("overdrive")),
            )
            .unwrap();
        let values: Vec<u64> = frames
            .iter()
            .filter(|f| f.frame_type != "reset")
            .map(|f| f.fields["value"].as_u64().unwrap())
            .collect();
        assert_eq!(values, vec![0x3C, 0x0F], "{frames:?}");
    }

    /// Regression: chatter on the slow rising edge of a slot (a 1-sample high/low glitch, as
    /// seen in the OWFS DS18B20 capture of the golden corpus) used to count as an extra bit.
    #[test]
    fn onewire_rising_edge_chatter_inside_a_slot_is_not_an_extra_bit() {
        let clean1: &[(f64, f64)] = &[(0.0, 12.0)];
        let chatter1: &[(f64, f64)] = &[(0.0, 10.0), (11.0, 1.0)];
        let w0: &[(f64, f64)] = &[(0.0, 60.0)];
        let slots: Vec<(&[(f64, f64)], f64)> = vec![
            // 0xF5 = 1,0,1,0,1,1,1,1 LSB first, three of the ones with edge chatter
            (chatter1, 67.0), (w0, 67.0), (clean1, 67.0), (w0, 67.0),
            (chatter1, 67.0), (chatter1, 67.0), (clean1, 67.0), (clean1, 67.0),
            // 0xFF so a spurious extra bit would shift into a second byte
            (clean1, 67.0), (clean1, 67.0), (clean1, 67.0), (clean1, 67.0),
            (clean1, 67.0), (clean1, 67.0), (clean1, 67.0), (clean1, 67.0),
        ];
        let store = synthesize_onewire_slots(1_000_000, 500.0, (30.0, 100.0), &slots);
        let frames = default_registry()
            .decode("onewire", &store, &DecodeRequest::new().with_channel("owr", 0))
            .unwrap();
        let values: Vec<u64> = frames
            .iter()
            .filter(|f| f.frame_type != "reset")
            .map(|f| f.fields["value"].as_u64().unwrap())
            .collect();
        assert_eq!(values, vec![0xF5, 0xFF], "{frames:?}");
    }

    #[test]
    fn onewire_rejects_sample_rates_that_cannot_resolve_the_sample_point() {
        // 15 us sample point needs at least two samples: 100 kHz (10 us/sample) is too slow.
        let store = CaptureStore::with_default_channels(100_000, 1).unwrap();
        let err = default_registry()
            .decode("onewire", &store, &DecodeRequest::new().with_channel("owr", 0))
            .unwrap_err();
        assert!(matches!(err, DecoderError::InvalidOption(_, _)), "{err}");
        assert!(err.to_string().contains("sample rate"), "{err}");
    }

    #[test]
    fn onewire_decodes_overdrive_and_validates_speed_option() {
        let store = synthesize_onewire(
            10_000_000,
            true,
            &[
                OwEvent::Reset { presence: true },
                OwEvent::Byte(0x3C), // OVERDRIVE SKIP ROM
                OwEvent::Byte(0xBE), // Read scratchpad
            ],
        );
        let reg = default_registry();
        let frames = reg
            .decode(
                "onewire",
                &store,
                &DecodeRequest::new()
                    .with_channel("owr", 0)
                    .with_option("speed", json!("overdrive")),
            )
            .unwrap();

        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].frame_type, "reset");
        assert_eq!(frames[0].fields["presence"], json!(true));
        assert_eq!(frames[1].fields["command"], json!("OVERDRIVE SKIP ROM"));
        assert_eq!(frames[2].fields["value"], json!(0xBE));

        assert!(matches!(
            reg.decode(
                "onewire",
                &store,
                &DecodeRequest::new()
                    .with_channel("owr", 0)
                    .with_option("speed", json!("warp")),
            ),
            Err(DecoderError::InvalidOption(_, _))
        ));
    }
}

