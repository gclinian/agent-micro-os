use wakeframe_kernel::{
    Fault,
    journal::{Flash, recover, save},
};

// Two records per page to exercise rollover with short traces.
#[derive(Clone)]
struct Memory {
    words: [u32; 32],
    writes_left: usize,
}
impl Default for Memory {
    fn default() -> Self {
        Self {
            words: [u32::MAX; 32],
            writes_left: usize::MAX,
        }
    }
}
impl Memory {
    fn write(&mut self, word: usize, value: u32) -> Result<(), Fault> {
        self.writes_left = self.writes_left.checked_sub(1).ok_or(Fault::Storage)?;
        self.words[word] = value;
        Ok(())
    }
}
impl Flash for Memory {
    const PAGE_WORDS: usize = 16;
    fn read(&self, i: usize) -> u32 {
        self.words[i]
    }
    fn program(&mut self, i: usize, v: u32) -> Result<(), Fault> {
        assert_eq!(self.words[i] & v, v);
        self.write(i, v)
    }
    fn erase(&mut self, p: usize) -> Result<(), Fault> {
        for i in p * 16..(p + 1) * 16 {
            self.write(i, u32::MAX)?;
        }
        Ok(())
    }
}

#[test]
fn reset_after_each_word_including_partial_erase_and_retry() {
    let mut baseline = Memory::default();
    for n in 1..=7 {
        let previous = recover(&baseline);
        for cut in 0..=22 {
            let mut flash = baseline.clone();
            flash.writes_left = cut;
            let new = [n, !n];
            let result = save(&mut flash, new);
            assert_eq!(
                recover(&flash),
                if result.is_ok() { Some(new) } else { previous }
            );
            flash.writes_left = usize::MAX;
            save(&mut flash, new).unwrap();
            assert_eq!(recover(&flash), Some(new));
        }
        save(&mut baseline, [n, !n]).unwrap();
    }
}

#[test]
fn corrupted_payload_falls_back_to_previous_commit() {
    let mut flash = Memory::default();
    save(&mut flash, [1, 0]).unwrap();
    save(&mut flash, [2, 0]).unwrap();
    flash.words[8 + 2] ^= 1;
    assert_eq!(recover(&flash), Some([1, 0]));
}
