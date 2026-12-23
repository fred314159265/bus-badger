use async_trait::async_trait;
use bus_badger_core::{CaptureStore, ChannelInfo};
use bus_badger_driver_api::{
    CaptureConfig, CaptureMode, ChannelModePreset, DeviceCapabilities, DeviceInfo, DriverError,
    LogicDevice, LogicDriver, Result, TriggerCapabilities,
};

/// Synthetic multi-protocol logic analyzer driver for development, automated testing,
/// UI prototyping, and LLM decoder workflows without hardware attached.
pub struct DemoDriver;

impl DemoDriver {
    fn device_info() -> DeviceInfo {
        DeviceInfo {
            id: "demo:default".to_string(),
            driver_id: "demo".to_string(),
            vendor: "Bus Badger".to_string(),
            model: "Synthetic Multi-Protocol Generator".to_string(),
            serial: Some("DEMO-0001".to_string()),
            usb_vid_pid: None,
            capabilities: DeviceCapabilities {
                max_channels: 8,
                presets: vec![ChannelModePreset {
                    id: "demo_stream_8ch".to_string(),
                    label: "Stream 8ch (up to 100 MHz)".to_string(),
                    mode: CaptureMode::Stream,
                    max_channels: 8,
                    max_sample_rate: 100_000_000,
                    supported_rates: vec![
                        100_000,
                        500_000,
                        1_000_000,
                        4_000_000,
                        10_000_000,
                        20_000_000,
                        50_000_000,
                        100_000_000,
                    ],
                    hardware_memory_bits: None,
                    supports_continuous: false,
                    max_samples: None,
                }],
                voltage_threshold: None,
                supports_rle: false,
                supports_external_clock: false,
                supports_glitch_filter: false,
                triggers: TriggerCapabilities {
                    hardware_triggers: false,
                    max_stages: 0,
                    supports_pre_trigger_ratio: false,
                    software_triggers: false,
                },
            },
        }
    }
}

#[async_trait]
impl LogicDriver for DemoDriver {
    fn id(&self) -> &'static str {
        "demo"
    }

    fn name(&self) -> &'static str {
        "Synthetic Demo Generator"
    }

    fn description(&self) -> &'static str {
        "Generates realistic UART, SPI, I2C, PWM, and glitch waveforms for testing without hardware"
    }

    async fn scan(&self) -> Result<Vec<DeviceInfo>> {
        Ok(vec![Self::device_info()])
    }

    async fn open(&self, device_id: &str) -> Result<Box<dyn LogicDevice>> {
        if device_id == "demo:default" || device_id == "demo" {
            Ok(Box::new(DemoDevice {
                info: Self::device_info(),
            }))
        } else {
            Err(DriverError::DeviceNotFound(device_id.to_string()))
        }
    }
}

struct DemoDevice {
    info: DeviceInfo,
}

#[async_trait]
impl LogicDevice for DemoDevice {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    async fn capture(&mut self, config: &CaptureConfig) -> Result<CaptureStore> {
        if config.continuous {
            return Err(DriverError::InvalidConfig(
                "demo generator does not support continuous streaming".into(),
            ));
        }
        let rate = config.sample_rate;
        let samples = config.sample_count;
        if rate == 0 || samples == 0 {
            return Err(DriverError::InvalidConfig(
                "sample_rate and sample_count must be > 0".into(),
            ));
        }

        let scenario = config
            .options
            .get("scenario")
            .and_then(|v| v.as_str())
            .unwrap_or("mixed");

        let channels = vec![
            ChannelInfo::new(0, "UART_TX"),
            ChannelInfo::new(1, "SPI_CLK"),
            ChannelInfo::new(2, "SPI_MOSI"),
            ChannelInfo::new(3, "SPI_MISO"),
            ChannelInfo::new(4, "SPI_CS"),
            ChannelInfo::new(5, "I2C_SCL"),
            ChannelInfo::new(6, "I2C_SDA"),
            ChannelInfo::new(7, "PWM_GLITCH"),
        ];

        let mut store = CaptureStore::allocate(rate, channels, samples)?;

        // Idle levels: UART idle HIGH, SPI CS idle HIGH, I2C SCL/SDA idle HIGH.
        store.fill_range(0, 0, samples, true)?;
        store.fill_range(4, 0, samples, true)?;
        store.fill_range(5, 0, samples, true)?;
        store.fill_range(6, 0, samples, true)?;

        match scenario {
            "uart" => {
                synthesize_uart(&mut store, 0, 115_200, b"Hello Bus Badger!\r\n")?;
            }
            "spi" => {
                synthesize_spi_flash(&mut store, 1, 2, 3, 4)?;
            }
            "i2c" => {
                synthesize_i2c_tmp102(&mut store, 5, 6)?;
            }
            _ => {
                synthesize_uart(&mut store, 0, 115_200, b"Hello Bus Badger!\r\n")?;
                synthesize_spi_flash(&mut store, 1, 2, 3, 4)?;
                synthesize_i2c_tmp102(&mut store, 5, 6)?;
                synthesize_pwm_with_glitch(&mut store, 7)?;
            }
        }

        store.build_pyramids();
        Ok(store)
    }
}

/// Synthesize 8N1 LSB-first UART message starting after a brief idle margin.
fn synthesize_uart(store: &mut CaptureStore, ch: usize, baud: u64, payload: &[u8]) -> Result<()> {
    let rate = store.sample_rate() as f64;
    let bit_samples = (rate / baud as f64).max(1.0);
    let total = store.sample_count();
    let mut cursor = bit_samples * 4.0;

    for &byte in payload {
        let start_s = cursor.round() as u64;
        let end_s = (cursor + bit_samples).round() as u64;
        if end_s >= total {
            break;
        }
        // Start bit (LOW)
        store.fill_range(ch, start_s, end_s.min(total), false)?;
        cursor += bit_samples;

        // 8 data bits LSB-first
        for b in 0..8 {
            let level = ((byte >> b) & 1) != 0;
            let s0 = cursor.round() as u64;
            let s1 = (cursor + bit_samples).round() as u64;
            if s0 >= total {
                break;
            }
            store.fill_range(ch, s0, s1.min(total), level)?;
            cursor += bit_samples;
        }

        // Stop bit (HIGH) + 1 idle bit gap
        let s0 = cursor.round() as u64;
        let s1 = (cursor + bit_samples * 2.0).round() as u64;
        if s0 < total {
            store.fill_range(ch, s0, s1.min(total), true)?;
        }
        cursor += bit_samples * 2.0;
    }

    Ok(())
}

/// Synthesize two Mode-0 (CPOL=0, CPHA=0) MSB-first SPI transactions (e.g. W25Q128 JEDEC ID + status read).
fn synthesize_spi_flash(
    store: &mut CaptureStore,
    clk_ch: usize,
    mosi_ch: usize,
    miso_ch: usize,
    cs_ch: usize,
) -> Result<()> {
    let rate = store.sample_rate();
    let total = store.sample_count();
    // Target ~100 kHz SPI clock (at least 4 samples per period).
    let half_period = (rate / 200_000).max(2);
    let mut t = (rate / 5_000).max(20); // start at ~200 us

    let transactions: [(&[u8], &[u8]); 2] = [
        // JEDEC ID command 0x9F -> Winbond W25Q128 (0xEF, 0x40, 0x18)
        (&[0x9F, 0x00, 0x00, 0x00], &[0xFF, 0xEF, 0x40, 0x18]),
        // Read Status Reg 1 (0x05) -> 0x02 (WEL set)
        (&[0x05, 0x00], &[0xFF, 0x02]),
    ];

    for (mosi_bytes, miso_bytes) in transactions {
        let cs_start = t;
        t += half_period * 2;
        if t >= total {
            break;
        }

        for (&tx, &rx) in mosi_bytes.iter().zip(miso_bytes.iter()) {
            for bit_idx in (0..8).rev() {
                let mosi_bit = ((tx >> bit_idx) & 1) != 0;
                let miso_bit = ((rx >> bit_idx) & 1) != 0;

                // Setup data while CLK is LOW
                let t_rise = t + half_period;
                let t_fall = t_rise + half_period;
                if t_fall >= total {
                    break;
                }
                store.fill_range(mosi_ch, t, t_fall, mosi_bit)?;
                store.fill_range(miso_ch, t, t_fall, miso_bit)?;
                store.fill_range(clk_ch, t_rise, t_fall, true)?;
                t = t_fall;
            }
            // Small inter-byte gap
            t += half_period * 2;
        }

        let cs_end = (t + half_period).min(total);
        if cs_start < cs_end {
            store.fill_range(cs_ch, cs_start, cs_end, false)?;
        }
        t = cs_end + half_period * 8;
    }

    Ok(())
}

/// Synthesize an I2C register write + repeated-start read from a TMP102 temperature sensor at 0x48:
/// START -> 0x48 W (ACK) -> 0x00 (ACK) -> RESTART -> 0x48 R (ACK) -> 0x19 (ACK) -> 0x80 (NACK) -> STOP
/// (0x1980 >> 4 = 0x198 = 408 * 0.0625 = 25.5°C).
fn synthesize_i2c_tmp102(store: &mut CaptureStore, scl_ch: usize, sda_ch: usize) -> Result<()> {
    let rate = store.sample_rate();
    let total = store.sample_count();
    // ~100 kHz I2C => quarter-bit = rate / 400_000 (min 2 samples)
    let q = (rate / 400_000).max(2);
    let mut t = (rate / 2_000).max(40); // start at ~500 us

    if t + q * 200 >= total {
        t = 16;
    }

    let emit_start = |store: &mut CaptureStore, t: &mut u64| -> Result<()> {
        if *t + q * 4 >= total {
            return Ok(());
        }
        // SCL high, SDA high -> SDA falls -> SCL falls
        store.fill_range(scl_ch, *t, *t + q * 3, true)?;
        store.fill_range(sda_ch, *t, *t + q, true)?;
        store.fill_range(sda_ch, *t + q, *t + q * 4, false)?;
        store.fill_range(scl_ch, *t + q * 3, *t + q * 4, false)?;
        *t += q * 4;
        Ok(())
    };

    let emit_bit = |store: &mut CaptureStore, t: &mut u64, bit: bool| -> Result<()> {
        if *t + q * 4 >= total {
            return Ok(());
        }
        // Data set while SCL low; SCL pulses high in middle 2 quarters.
        store.fill_range(sda_ch, *t, *t + q * 4, bit)?;
        store.fill_range(scl_ch, *t, *t + q, false)?;
        store.fill_range(scl_ch, *t + q, *t + q * 3, true)?;
        store.fill_range(scl_ch, *t + q * 3, *t + q * 4, false)?;
        *t += q * 4;
        Ok(())
    };

    let emit_byte = |store: &mut CaptureStore, t: &mut u64, byte: u8, ack: bool| -> Result<()> {
        for bit_idx in (0..8).rev() {
            emit_bit(store, t, ((byte >> bit_idx) & 1) != 0)?;
        }
        // ACK = SDA low (false), NACK = SDA high (true)
        emit_bit(store, t, !ack)?;
        Ok(())
    };

    let emit_stop = |store: &mut CaptureStore, t: &mut u64| -> Result<()> {
        if *t + q * 4 >= total {
            return Ok(());
        }
        // SCL low, SDA low -> SCL rises -> SDA rises
        store.fill_range(scl_ch, *t, *t + q, false)?;
        store.fill_range(sda_ch, *t, *t + q * 2, false)?;
        store.fill_range(scl_ch, *t + q, *t + q * 4, true)?;
        store.fill_range(sda_ch, *t + q * 2, *t + q * 4, true)?;
        *t += q * 4;
        Ok(())
    };

    // Transaction: Write register pointer 0x00 to 0x48, then Repeated Start Read 2 bytes (25.5°C)
    emit_start(store, &mut t)?;
    emit_byte(store, &mut t, 0x48 << 1, true)?; // 0x48 Write, ACK
    emit_byte(store, &mut t, 0x00, true)?; // Reg 0x00 (Temp), ACK
    // Repeated START: release SDA high while SCL low, then raise SCL and pull SDA low
    if t + q * 6 < total {
        store.fill_range(scl_ch, t, t + q * 2, false)?;
        store.fill_range(sda_ch, t, t + q * 3, true)?;
        store.fill_range(scl_ch, t + q * 2, t + q * 5, true)?;
        store.fill_range(sda_ch, t + q * 3, t + q * 6, false)?;
        store.fill_range(scl_ch, t + q * 5, t + q * 6, false)?;
        t += q * 6;
    }
    emit_byte(store, &mut t, (0x48 << 1) | 1, true)?; // 0x48 Read, ACK
    emit_byte(store, &mut t, 0x19, true)?; // MSB 0x19, ACK
    emit_byte(store, &mut t, 0x80, false)?; // LSB 0x80, NACK
    emit_stop(store, &mut t)?;

    Ok(())
}

/// Synthesize a 10 kHz 25% duty cycle PWM wave plus a 1-sample glitch pulse to test pyramid visibility.
fn synthesize_pwm_with_glitch(store: &mut CaptureStore, ch: usize) -> Result<()> {
    let rate = store.sample_rate();
    let total = store.sample_count();
    let period = (rate / 10_000).max(8);
    let high_len = (period / 4).max(2);

    let mut t = 0u64;
    while t < total {
        store.fill_range(ch, t, (t + high_len).min(total), true)?;
        t += period;
    }

    // Inject a sharp 1-sample glitch in the middle of a LOW phase.
    let glitch_sample = (period / 2).min(total.saturating_sub(1));
    if glitch_sample > high_len {
        store.set_sample(ch, glitch_sample, true)?;
    }

    Ok(())
}
