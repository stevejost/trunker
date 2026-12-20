//! An inspected voice channel's recent frames (design §3.4), from the
//! voice events' quality in sample order.

use std::collections::VecDeque;

use trunker_wire::FrameCell;

use crate::decode::quality::{EventQuality, FillFrames};
use crate::vocoder::FrameClass;

/// Frames the strip shows: 16 LDUs, about 2.9 s.
pub(crate) const STRIP_FRAMES: usize = 144;

/// The last [`STRIP_FRAMES`] frames of a voice channel.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct FrameStrip {
    cells: VecDeque<FrameCell>,
}

impl FrameStrip {
    /// Add what a voice event says: frames it proved to be fill or a
    /// source erasure relabel the newest cells of their classes, the
    /// frames it found lost come next, then its own frame.
    pub(crate) fn observe(&mut self, quality: &EventQuality) {
        self.relabel(&quality.fill, FrameCell::Fill);
        self.relabel(&quality.source_erasure, FrameCell::SourceErasure);
        for _ in 0..quality.lost_frames {
            self.push(FrameCell::Lost);
        }
        if let Some(frame) = quality.frame {
            let cell = if frame.encrypted {
                FrameCell::Encrypted
            } else {
                cell(frame.class)
            };
            self.push(cell);
        }
    }

    /// The cells, oldest first.
    pub(crate) fn cells(&self) -> Vec<FrameCell> {
        self.cells.iter().copied().collect()
    }

    fn push(&mut self, cell: FrameCell) {
        self.cells.push_back(cell);
        if self.cells.len() > STRIP_FRAMES {
            self.cells.pop_front();
        }
    }

    /// Relabel `frames` as `label`, walking back from the newest cell
    /// while the cells are of the classes the frames were counted in.
    fn relabel(&mut self, frames: &FillFrames, label: FrameCell) {
        let mut repeated = frames.repeated;
        let mut muted = frames.muted;
        let mut silence = frames.silence;
        for cell in self.cells.iter_mut().rev() {
            let remaining = match cell {
                FrameCell::Repeated => &mut repeated,
                FrameCell::Muted => &mut muted,
                FrameCell::Silence => &mut silence,
                _ => break,
            };
            if *remaining == 0 {
                break;
            }
            *remaining -= 1;
            *cell = label;
        }
    }
}

/// The cell of a frame of `class`.
fn cell(class: FrameClass) -> FrameCell {
    match class {
        FrameClass::Clean => FrameCell::Clean,
        FrameClass::Corrected => FrameCell::Corrected,
        FrameClass::Repeated => FrameCell::Repeated,
        FrameClass::Muted => FrameCell::Muted,
        FrameClass::Silence => FrameCell::Silence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::quality::FrameQuality;

    fn frame(class: FrameClass, encrypted: bool) -> EventQuality {
        EventQuality {
            frame: Some(FrameQuality {
                class,
                corrected_bits: 0,
                encrypted,
            }),
            ..EventQuality::default()
        }
    }

    #[test]
    fn frames_lost_and_moved_become_cells() {
        let mut strip = FrameStrip::default();
        strip.observe(&frame(FrameClass::Clean, false));
        strip.observe(&EventQuality {
            lost_frames: 2,
            ..frame(FrameClass::Corrected, false)
        });
        for _ in 0..3 {
            strip.observe(&frame(FrameClass::Repeated, false));
        }
        // A terminator proves the last two repeats the fill.
        strip.observe(&EventQuality {
            fill: FillFrames {
                repeated: 2,
                ..FillFrames::default()
            },
            ..EventQuality::default()
        });
        use FrameCell::*;
        assert_eq!(
            strip.cells(),
            [Clean, Lost, Lost, Corrected, Repeated, Fill, Fill]
        );
        strip.observe(&frame(FrameClass::Muted, false));
        strip.observe(&EventQuality {
            source_erasure: FillFrames {
                muted: 1,
                ..FillFrames::default()
            },
            ..frame(FrameClass::Clean, false)
        });
        assert_eq!(strip.cells()[7..], [SourceErasure, Clean]);
    }

    #[test]
    fn encrypted_frames_show_nothing_else_and_the_strip_is_bounded() {
        let mut strip = FrameStrip::default();
        for _ in 0..STRIP_FRAMES + 10 {
            strip.observe(&frame(FrameClass::Muted, true));
        }
        let cells = strip.cells();
        assert_eq!(cells.len(), STRIP_FRAMES);
        assert!(cells.iter().all(|&cell| cell == FrameCell::Encrypted));
    }
}
