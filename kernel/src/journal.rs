//! Two-page append-only checkpoint for the board's durable alarm agent.
//! Words are programmed in order; the CRC-covered payload precedes the commit tag.
use crate::{Fault, State};

const WORDS: usize = 8;
const SCHEMA: u32 = 0x5746_0101; // Wakeframe v1, alarm state schema 1.
const COMMIT: u32 = 0x434d_4954;
const EMPTY: u32 = u32::MAX;

pub trait Flash {
    const PAGE_WORDS: usize;
    fn read(&self, word: usize) -> u32;
    fn program(&mut self, word: usize, value: u32) -> Result<(), Fault>;
    fn erase(&mut self, page: usize) -> Result<(), Fault>;
}

fn crc(words: &[u32]) -> u32 {
    let mut crc = !0u32;
    for byte in words.iter().flat_map(|w| w.to_le_bytes()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

struct Record {
    offset: usize,
    seq: u32,
    state: State,
}

fn latest<F: Flash>(flash: &F) -> Option<Record> {
    assert!(F::PAGE_WORDS >= WORDS && F::PAGE_WORDS.is_multiple_of(WORDS));
    let mut best: Option<Record> = None;
    for offset in (0..2 * F::PAGE_WORDS).step_by(WORDS) {
        if flash.read(offset + 7) != COMMIT {
            continue;
        }
        let data = core::array::from_fn::<_, 4, _>(|i| flash.read(offset + i));
        let [schema, seq, a, b] = data;
        if schema == SCHEMA
            && crc(&data) == flash.read(offset + 4)
            && best
                .as_ref()
                .is_none_or(|r| (seq.wrapping_sub(r.seq) as i32) > 0)
        {
            best = Some(Record {
                offset,
                seq,
                state: [a, b],
            });
        }
    }
    best
}

pub fn recover(flash: &impl Flash) -> Option<State> {
    latest(flash).map(|r| r.state)
}

pub fn save<F: Flash>(flash: &mut F, state: State) -> Result<(), Fault> {
    let last = latest(flash);
    let (seq, page, start) = last.map_or((0, 0, 0), |r| {
        (
            r.seq.wrapping_add(1),
            r.offset / F::PAGE_WORDS,
            r.offset + WORDS,
        )
    });
    let free = (start..(page + 1) * F::PAGE_WORDS)
        .step_by(WORDS)
        .find(|&pos| (0..WORDS).all(|i| flash.read(pos + i) == EMPTY));
    let offset = match free {
        Some(pos) => pos,
        None => {
            let next = 1 - page;
            flash.erase(next)?;
            next * F::PAGE_WORDS
        }
    };
    let data = [SCHEMA, seq, state[0], state[1]];
    for (i, value) in data.iter().copied().enumerate() {
        flash.program(offset + i, value)?;
    }
    flash.program(offset + 4, crc(&data))?;
    flash.program(offset + 7, COMMIT)
}
