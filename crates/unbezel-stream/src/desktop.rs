//! Desktop admission after FEC reassembly. Mirrors formal/usp/Desktop.tla.
//! No clocks, decoder, I/O or pixels here. Only a successfully decoded block
//! advances the watermark. An abort invalidates the base, never the watermark.
use unbezel_stream_core::{frame_id_diff, frame_id_wrapping_add};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DesktopCommit {
    pub next: Option<u32>,
    pub open: Option<u32>, // capture timestamp shared by blocks of one image
    pub base: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    Stale,
    Wait,
    Start,
    Continue,
    Broken,
}

impl DesktopCommit {
    pub(crate) fn stale(self, fid: u32) -> bool {
        self.next.is_some_and(|next| frame_id_diff(fid, next) < 0)
    }

    pub(crate) fn admit(self, fid: u32, capture: u32, key: bool) -> Admission {
        if self.stale(fid) {
            Admission::Stale
        } else if key {
            Admission::Start
        } else if self.next != Some(fid) {
            Admission::Wait
        } else if let Some(open) = self.open {
            if open == capture {
                Admission::Continue
            } else {
                Admission::Broken
            }
        } else if self.base {
            Admission::Start
        } else {
            Admission::Wait
        }
    }

    pub(crate) fn decoded(&mut self, fid: u32, capture: u32, key: bool, end: bool) {
        self.next = Some(frame_id_wrapping_add(fid, 1));
        self.open = (!end).then_some(capture);
        self.base = end || (self.base && !key);
    }

    pub(crate) fn invalidate(&mut self) {
        self.open = None;
        self.base = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_tail_or_capture_change_never_seeds_a_delta() {
        let mut state = DesktopCommit::default();
        state.decoded(0xFF_FFFF, 100, true, false);
        assert_eq!(state.admit(0, 101, false), Admission::Broken);
        assert_eq!(state.admit(0, 100, false), Admission::Continue);
        state.invalidate();
        assert_eq!(state.admit(0, 100, false), Admission::Wait);
        assert_eq!(state.admit(0xFF_FFFF, 100, true), Admission::Stale);
        assert_eq!(state.admit(0, 101, true), Admission::Start);
    }

    #[test]
    #[ignore = "scripts/verify-usp.py supplies the TLC transition relation"]
    fn tlc_transitions() {
        let rows = std::fs::read_to_string(std::env::var("USP_TLC_TABLE").unwrap()).unwrap();
        let mut covered = [false; 5];
        for row in rows.lines() {
            let fields: Vec<u32> = row.split(',').map(|x| x.parse().unwrap()).collect();
            let [
                next,
                open,
                base,
                fid,
                ts,
                key,
                end,
                decision,
                after,
                staged,
                valid,
            ] = fields[..]
            else {
                panic!("invalid TLC row {row}")
            };
            let mut state = DesktopCommit {
                next: (next < 1 << 24).then_some(next),
                open: (open != 0).then_some(open),
                base: base != 0,
            };
            let expected = [
                Admission::Stale,
                Admission::Wait,
                Admission::Start,
                Admission::Continue,
                Admission::Broken,
            ][decision as usize];
            assert_eq!(state.admit(fid, ts, key != 0), expected, "{row}");
            covered[decision as usize] = true;
            match expected {
                Admission::Start | Admission::Continue => {
                    state.decoded(fid, ts, key != 0, end != 0);
                }
                Admission::Broken => state.invalidate(),
                Admission::Wait | Admission::Stale => {}
            }
            assert_eq!(
                state,
                DesktopCommit {
                    next: (after < 1 << 24).then_some(after),
                    open: (staged != 0).then_some(staged),
                    base: valid != 0
                },
                "{row}"
            );
        }
        assert_eq!(covered, [true; 5]);
        println!(
            "Checked {} TLC decisions against DesktopCommit",
            rows.lines().count()
        );
    }
}
