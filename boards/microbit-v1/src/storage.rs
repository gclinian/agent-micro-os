use nrf51_pac::NVMC;
use wakeframe_kernel::{Fault, journal::Flash};

unsafe extern "C" {
    static _journal_start: u32;
}

pub struct Storage(pub NVMC);

impl Storage {
    fn address(word: usize) -> *mut u32 {
        assert!(word < 2 * Self::PAGE_WORDS);
        // Linker-reserved, word-aligned pages beyond the firmware image.
        (&raw const _journal_start).cast_mut().wrapping_add(word)
    }

    fn wait(&self) {
        while self.0.ready.read().bits() == 0 {}
    }
}

impl Flash for Storage {
    const PAGE_WORDS: usize = 256;

    fn read(&self, word: usize) -> u32 {
        unsafe { Self::address(word).read_volatile() }
    }

    fn program(&mut self, word: usize, value: u32) -> Result<(), Fault> {
        let address = Self::address(word);
        self.0.config.write(|w| w.wen().wen());
        self.wait();
        unsafe {
            address.write_volatile(value);
        }
        self.wait();
        self.0.config.write(|w| w.wen().ren());
        self.wait();
        if self.read(word) == value {
            Ok(())
        } else {
            Err(Fault::Storage)
        }
    }

    fn erase(&mut self, page: usize) -> Result<(), Fault> {
        assert!(page < 2);
        let first = page * Self::PAGE_WORDS;
        self.0.config.write(|w| w.wen().een());
        self.wait();
        self.0
            .erasepage()
            .write(|w| unsafe { w.bits(Self::address(first) as u32) });
        self.wait();
        self.0.config.write(|w| w.wen().ren());
        self.wait();
        if (first..first + Self::PAGE_WORDS).all(|i| self.read(i) == u32::MAX) {
            Ok(())
        } else {
            Err(Fault::Storage)
        }
    }
}
