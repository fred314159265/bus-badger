//! Bit-clock helpers for protocols that carry no clock line: where to sample each bit, and
//! how to stay in step with the transmitter.
//!
//! [`BitClock`] knows the nominal bit time and the sample point within a bit, and tracks
//! where the current bit cell starts. It serves two styles of decoder:
//!
//! * frame-anchored (UART): anchor on the start edge with [`BitClock::start_at`] and ask for
//!   the sample point of bit *n* with [`BitClock::sample_index_of`];
//! * cell-by-cell with resynchronisation (CAN and CAN FD): step with
//!   [`BitClock::advance_with_resync`], which re-anchors the cell boundary on a nearby edge;
//!   [`BitClock::switch_timing_at_sample_point`] changes the bit rate in the middle of a
//!   frame (CAN FD).
//!
//! [`BitSampler`] reads the bus level at a sample index, with optional inversion.

use bus_badger_core::{CaptureStore, EdgeWindow};

/// How a fractional sample position is turned into a sample index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleRounding {
    /// The sample that contains the position (sample `i` spans `[i, i + 1)`). Right for
    /// low oversampling, where "nearest" can land in the next bit cell.
    Floor,
    /// The nearest sample boundary.
    Nearest,
}

/// Which edges a bit clock may resynchronise on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncEdges {
    /// Only edges to this raw level (CAN: recessive to dominant).
    ToLevel(u8),
    /// Every edge (NRZI-style encodings).
    Any,
}

/// Tracks bit cells of a fixed nominal length on an asynchronous line.
#[derive(Debug, Clone)]
pub struct BitClock {
    bit_samples: f64,
    sample_point: f64,
    rounding: SampleRounding,
    cell_start: f64,
}

impl BitClock {
    /// `bit_samples` is the nominal bit time in samples (may be fractional), `sample_point`
    /// the position of the sample point within a bit (`0.5` = centre).
    pub fn new(bit_samples: f64, sample_point: f64, rounding: SampleRounding) -> Self {
        Self {
            bit_samples,
            sample_point,
            rounding,
            cell_start: 0.0,
        }
    }

    /// Nominal bit time in samples.
    pub fn bit_samples(&self) -> f64 {
        self.bit_samples
    }

    /// Change the bit time (a bit-rate switch in the middle of a frame).
    pub fn set_bit_samples(&mut self, bit_samples: f64) {
        self.bit_samples = bit_samples;
    }

    /// Position of the sample point within a bit (`0.5` = centre).
    pub fn sample_point(&self) -> f64 {
        self.sample_point
    }

    /// Switch to another bit time and sample point at the sample point of the current bit
    /// cell, the way CAN FD switches bit rate inside the BRS and CRC delimiter bits: the
    /// cell keeps its sample point, and what is left of it is the part of a *new* bit that
    /// follows the new sample point. The next cell therefore starts
    /// `(1 - sample_point) * bit_samples` (new values) after the current sample point.
    pub fn switch_timing_at_sample_point(&mut self, bit_samples: f64, sample_point: f64) {
        let at = self.cell_start + self.bit_samples * self.sample_point;
        self.bit_samples = bit_samples;
        self.sample_point = sample_point;
        self.cell_start = at - bit_samples * sample_point;
    }

    /// Hard synchronisation: the current bit cell starts at `sample`.
    pub fn start_at(&mut self, sample: u64) {
        self.cell_start = sample as f64;
    }

    /// Where the current bit cell starts (fractional sample position).
    pub fn cell_start(&self) -> f64 {
        self.cell_start
    }

    fn index(&self, position: f64) -> u64 {
        match self.rounding {
            SampleRounding::Floor => position.floor() as u64,
            SampleRounding::Nearest => position.round() as u64,
        }
    }

    /// Sample index of the sample point of the current bit cell.
    pub fn sample_index(&self) -> u64 {
        self.sample_index_of(0.0)
    }

    /// Sample index of the sample point of the cell `cells_ahead` cells after the current
    /// one, assuming nominal bit times and no resynchronisation in between.
    pub fn sample_index_of(&self, cells_ahead: f64) -> u64 {
        self.index(self.cell_start + self.bit_samples * (cells_ahead + self.sample_point))
    }

    /// Sample index of the boundary `cells_ahead` bit times after the start of the current
    /// cell (`1.0` = the end of the current cell).
    pub fn boundary_index_of(&self, cells_ahead: f64) -> u64 {
        self.index(self.cell_start + self.bit_samples * cells_ahead)
    }

    /// Move to the next bit cell, one nominal bit time on.
    pub fn advance(&mut self) {
        self.cell_start += self.bit_samples;
    }

    /// Move to the next bit cell and resynchronise: if a qualifying edge lies within
    /// `slack_bits` bit times of the expected cell boundary, the cell starts at that edge.
    ///
    /// The search window is never narrower than one sample either side (otherwise no
    /// resynchronisation would be possible at two or three samples per bit), never reaches
    /// back to the previous sample point, and stops at `limit` (the end of the capture).
    pub fn advance_with_resync(
        &mut self,
        edges: &mut EdgeWindow<'_>,
        sync: SyncEdges,
        slack_bits: f64,
        limit: u64,
    ) -> bus_badger_core::Result<()> {
        let prev_sample_point = self.sample_index();
        let expected_boundary = self.cell_start + self.bit_samples;
        let slack = (self.bit_samples * slack_bits).max(1.0);
        let lo = ((expected_boundary - slack).floor().max(0.0) as u64).max(prev_sample_point + 1);
        let hi = ((expected_boundary + slack).floor() as u64 + 1).min(limit);
        let level = match sync {
            SyncEdges::ToLevel(level) => Some(level),
            SyncEdges::Any => None,
        };
        self.cell_start = match edges.first_in(lo, hi, level)? {
            Some(edge) => edge.sample as f64,
            None => expected_boundary,
        };
        Ok(())
    }
}

/// Reads the level of one channel at a sample index, as seen by the protocol (after
/// optional inversion), within a decode range.
pub struct BitSampler<'a> {
    capture: &'a CaptureStore,
    channel: usize,
    invert: bool,
    end: u64,
}

impl<'a> BitSampler<'a> {
    /// A sampler for `channel` that reads nothing at or beyond `end`.
    pub fn new(capture: &'a CaptureStore, channel: usize, invert: bool, end: u64) -> Self {
        Self {
            capture,
            channel,
            invert,
            end,
        }
    }

    /// End of the range this sampler reads (exclusive).
    pub fn end(&self) -> u64 {
        self.end
    }

    /// The logical level at `sample`, or `None` at or beyond the end of the range.
    pub fn level_at(&self, sample: u64) -> bus_badger_core::Result<Option<u8>> {
        if sample >= self.end {
            return Ok(None);
        }
        let raw = self.capture.sample_at(self.channel, sample)?;
        Ok(Some(if self.invert { raw ^ 1 } else { raw }))
    }

    /// The raw level a logical level corresponds to on the wire.
    pub fn raw_level(&self, logical: u8) -> u8 {
        if self.invert {
            logical ^ 1
        } else {
            logical
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_anchored_sample_points() {
        // 8.68 samples per bit (115200 baud at 1 MHz), sampled mid-bit, nearest sample.
        let mut clock = BitClock::new(1_000_000.0 / 115_200.0, 0.5, SampleRounding::Nearest);
        clock.start_at(1000);
        assert_eq!(clock.sample_index(), 1004);
        assert_eq!(clock.sample_index_of(1.0), 1013);
        assert_eq!(clock.sample_index_of(9.0), 1082);
        assert_eq!(clock.boundary_index_of(10.0), 1087);
    }

    #[test]
    fn switching_timing_keeps_the_sample_point_and_shortens_the_rest_of_the_cell() {
        // CAN FD at 100 samples per nominal bit (75 % sample point) switching to 50 samples
        // per data bit (80 % sample point), as in the BRS bit.
        let mut clock = BitClock::new(100.0, 0.75, SampleRounding::Floor);
        clock.start_at(1000);
        assert_eq!(clock.sample_index(), 1075);
        clock.switch_timing_at_sample_point(50.0, 0.8);
        assert_eq!(clock.bit_samples(), 50.0);
        assert_eq!(clock.sample_point(), 0.8);
        assert_eq!(clock.sample_index(), 1075, "the current cell keeps its sample point");
        // The BRS bit ends 20 % of a data bit after its sample point.
        assert_eq!(clock.boundary_index_of(1.0), 1085);
        clock.advance();
        assert_eq!(clock.cell_start(), 1085.0);
        assert_eq!(clock.sample_index(), 1125);
        clock.advance();
        assert_eq!(clock.cell_start(), 1135.0);

        // And back, as in the CRC delimiter: sampled at 80 % of a data bit, followed by the
        // last 25 % of a nominal bit.
        clock.switch_timing_at_sample_point(100.0, 0.75);
        assert_eq!(clock.sample_index(), 1175);
        clock.advance();
        assert_eq!(clock.cell_start(), 1200.0);
        assert_eq!(clock.sample_index(), 1275);
    }

    #[test]
    fn floor_keeps_the_sample_point_inside_the_cell_at_two_samples_per_bit() {
        let mut floor = BitClock::new(2.0, 0.75, SampleRounding::Floor);
        floor.start_at(10);
        // The cell is samples 10 and 11; 75 % of the way through is inside sample 11.
        assert_eq!(floor.sample_index(), 11);
        floor.advance();
        assert_eq!(floor.cell_start(), 12.0);
        assert_eq!(floor.sample_index(), 13);

        let mut nearest = BitClock::new(2.0, 0.75, SampleRounding::Nearest);
        nearest.start_at(10);
        assert_eq!(nearest.sample_index(), 12, "nearest lands in the next cell");
    }

    #[test]
    fn resync_follows_edges_near_the_boundary_only() {
        // Line: high, with falling edges at 100 (frame start), at 148 (two samples early
        // for a 10-samples-per-bit clock whose fifth boundary is expected at 150) and at
        // 206 (two samples early for the boundary expected at 208).
        let mut store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        store.fill_range(0, 0, 400, true).unwrap();
        store.fill_range(0, 100, 120, false).unwrap();
        store.fill_range(0, 148, 160, false).unwrap();
        store.fill_range(0, 206, 216, false).unwrap();
        let mut edges = EdgeWindow::new(&store, 0, 0, 400).unwrap();
        let sampler = BitSampler::new(&store, 0, false, 400);

        let mut clock = BitClock::new(10.0, 0.7, SampleRounding::Floor);
        clock.start_at(100);
        let mut starts = vec![clock.cell_start()];
        let mut levels = vec![sampler.level_at(clock.sample_index()).unwrap().unwrap()];
        for _ in 0..11 {
            clock
                .advance_with_resync(&mut edges, SyncEdges::ToLevel(0), 0.4, 400)
                .unwrap();
            starts.push(clock.cell_start());
            levels.push(sampler.level_at(clock.sample_index()).unwrap().unwrap());
        }
        // Boundaries are nominal until an early falling edge pulls the clock in (148, 206).
        // The rising edges (120, 160, 216) are not followed.
        assert_eq!(
            starts,
            [100.0, 110.0, 120.0, 130.0, 140.0, 148.0, 158.0, 168.0, 178.0, 188.0, 198.0, 206.0]
        );
        assert_eq!(levels, [0, 0, 1, 1, 1, 0, 1, 1, 1, 1, 1, 0]);

        // An edge at or before the previous sample point belongs to the previous bit and
        // is not followed, even though it is within the slack of the boundary: with a cell
        // that starts at 198 the sample point is 205, so a falling edge at 205 is ignored.
        let mut store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        store.fill_range(0, 0, 400, true).unwrap();
        store.fill_range(0, 205, 215, false).unwrap();
        let mut edges = EdgeWindow::new(&store, 0, 0, 400).unwrap();
        let mut clock = BitClock::new(10.0, 0.7, SampleRounding::Floor);
        clock.start_at(198);
        clock
            .advance_with_resync(&mut edges, SyncEdges::ToLevel(0), 0.4, 400)
            .unwrap();
        assert_eq!(clock.cell_start(), 208.0);

        let mut store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        store.fill_range(0, 0, 400, true).unwrap();
        store.fill_range(0, 100, 120, false).unwrap();
        store.fill_range(0, 148, 160, false).unwrap();

        // With `Any`, rising edges count too.
        let mut edges = EdgeWindow::new(&store, 0, 0, 400).unwrap();
        let mut clock = BitClock::new(10.0, 0.7, SampleRounding::Floor);
        clock.start_at(101);
        clock.advance_with_resync(&mut edges, SyncEdges::Any, 0.4, 400).unwrap();
        assert_eq!(clock.cell_start(), 111.0, "no edge near 111");
        clock.advance_with_resync(&mut edges, SyncEdges::Any, 0.4, 400).unwrap();
        assert_eq!(clock.cell_start(), 120.0, "rising edge at 120 near the boundary at 121");

        // The sampler stops at the end of its range and applies inversion.
        assert_eq!(sampler.level_at(400).unwrap(), None);
        let inverted = BitSampler::new(&store, 0, true, 150);
        assert_eq!(inverted.level_at(110).unwrap(), Some(1));
        assert_eq!(inverted.level_at(150).unwrap(), None);
        assert_eq!(inverted.raw_level(0), 1);
    }
}
