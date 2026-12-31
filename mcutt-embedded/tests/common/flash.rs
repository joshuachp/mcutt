//! NOR flash in memory, that can lose the power.

use std::sync::{Arc, Mutex, MutexGuard};

use mcutt_embedded::embedded_storage::nor_flash::{
    ErrorType, NorFlash, NorFlashError, NorFlashErrorKind, ReadNorFlash,
};
use mcutt_embedded::embedded_storage_async::nor_flash::{
    NorFlash as AsyncNorFlash, ReadNorFlash as AsyncReadNorFlash,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoPower;

impl NorFlashError for NoPower {
    fn kind(&self) -> NorFlashErrorKind {
        NorFlashErrorKind::Other
    }
}

#[derive(Debug, Clone)]
struct Inner {
    data: Vec<u8>,
    /// For each word, if it was written after the last erase.
    written: Vec<bool>,
    /// Words that can be written before the power is lost.
    left: Option<usize>,
    words: usize,
    erases: usize,
    reads: usize,
    /// How many times the async operations are pending, before each read and each word written.
    pending: usize,
}

/// Flash with words and pages of these sizes, that checks how it's used.
///
/// The clones are the same flash, so it can be opened again without closing it.
#[derive(Debug, Clone)]
pub struct MockFlash<const WORD: usize, const PAGE: usize>(Arc<Mutex<Inner>>);

impl<const WORD: usize, const PAGE: usize> MockFlash<WORD, PAGE> {
    pub fn new(pages: usize) -> Self {
        Self(Arc::new(Mutex::new(Inner {
            data: vec![0xFF; pages * PAGE],
            written: vec![false; pages * PAGE / WORD],
            left: None,
            words: 0,
            erases: 0,
            reads: 0,
            pending: 0,
        })))
    }

    /// Returns another flash with the same content.
    pub fn copy(&self) -> Self {
        Self(Arc::new(Mutex::new(self.lock().clone())))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap()
    }

    /// The async operations are pending for some polls, instead of being always ready.
    pub fn set_pending(&self, polls: usize) {
        self.lock().pending = polls;
    }

    async fn wait(&self) {
        let polls = self.lock().pending;

        for _ in 0..polls {
            mcutt_embedded::embassy_futures::yield_now().await;
        }
    }

    /// The power is lost after some words are written, all the next operations fail.
    pub fn lose_power_after(&self, words: usize) {
        self.lock().left = Some(words);
    }

    /// Returns `true` if the power was lost.
    pub fn power_on(&self) -> bool {
        self.lock().left.take() == Some(0)
    }

    /// Words written since it was created.
    pub fn words(&self) -> usize {
        self.lock().words
    }

    pub fn erases(&self) -> usize {
        self.lock().erases
    }

    pub fn reads(&self) -> usize {
        self.lock().reads
    }

    /// Returns `true` if nothing was written to the page.
    pub fn is_erased(&self, page: usize) -> bool {
        let words = PAGE / WORD;

        self.lock().written[page * words..][..words]
            .iter()
            .all(|written| !written)
    }

    /// Replaces some bytes everywhere, returning how many times.
    pub fn replace(&self, from: &[u8], to: &[u8]) -> usize {
        assert_eq!(from.len(), to.len());
        let mut inner = self.lock();
        let found: Vec<_> = inner
            .data
            .windows(from.len())
            .enumerate()
            .filter(|(_, bytes)| *bytes == from)
            .map(|(start, _)| start)
            .collect();
        for start in &found {
            inner.data[*start..][..to.len()].copy_from_slice(to);
        }

        found.len()
    }
}

impl Inner {
    /// Uses the power to write a word.
    fn step(&mut self) -> Result<(), NoPower> {
        match &mut self.left {
            Some(0) => return Err(NoPower),
            Some(left) => *left -= 1,
            None => {}
        }

        Ok(())
    }
}

impl<const WORD: usize, const PAGE: usize> ErrorType for MockFlash<WORD, PAGE> {
    type Error = NoPower;
}

impl<const WORD: usize, const PAGE: usize> ReadNorFlash for MockFlash<WORD, PAGE> {
    const READ_SIZE: usize = WORD;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), NoPower> {
        let offset = offset as usize;
        assert!(offset.is_multiple_of(WORD) && bytes.len().is_multiple_of(WORD));

        let mut inner = self.lock();
        if inner.left == Some(0) {
            return Err(NoPower);
        }
        inner.reads += 1;
        bytes.copy_from_slice(&inner.data[offset..][..bytes.len()]);

        Ok(())
    }

    fn capacity(&self) -> usize {
        self.lock().data.len()
    }
}

impl<const WORD: usize, const PAGE: usize> NorFlash for MockFlash<WORD, PAGE> {
    const WRITE_SIZE: usize = WORD;
    const ERASE_SIZE: usize = PAGE;

    fn erase(&mut self, from: u32, to: u32) -> Result<(), NoPower> {
        let (from, to) = (from as usize, to as usize);
        assert!(from.is_multiple_of(PAGE) && to.is_multiple_of(PAGE));

        let mut inner = self.lock();
        inner.erases += 1;
        // It can be interrupted in the middle of a page
        for start in (from..to).step_by(PAGE / 4) {
            inner.step()?;
            inner.data[start..][..PAGE / 4].fill(0xFF);
            inner.written[start / WORD..][..PAGE / 4 / WORD].fill(false);
        }

        Ok(())
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NoPower> {
        let offset = offset as usize;
        assert!(offset.is_multiple_of(WORD) && bytes.len().is_multiple_of(WORD));

        let mut inner = self.lock();
        for (idx, word) in bytes.chunks(WORD).enumerate() {
            inner.step()?;

            let start = offset + idx * WORD;
            assert!(!inner.written[start / WORD], "written twice at {start}");
            inner.written[start / WORD] = true;
            inner.data[start..][..WORD].copy_from_slice(word);
            inner.words += 1;
        }

        Ok(())
    }
}

/// If it's dropped, only some of the words are written.
impl<const WORD: usize, const PAGE: usize> AsyncReadNorFlash for MockFlash<WORD, PAGE> {
    const READ_SIZE: usize = WORD;

    async fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), NoPower> {
        self.wait().await;

        ReadNorFlash::read(self, offset, bytes)
    }

    fn capacity(&self) -> usize {
        ReadNorFlash::capacity(self)
    }
}

impl<const WORD: usize, const PAGE: usize> AsyncNorFlash for MockFlash<WORD, PAGE> {
    const WRITE_SIZE: usize = WORD;
    const ERASE_SIZE: usize = PAGE;

    async fn erase(&mut self, from: u32, to: u32) -> Result<(), NoPower> {
        self.wait().await;

        NorFlash::erase(self, from, to)
    }

    async fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), NoPower> {
        for (idx, word) in bytes.chunks(WORD).enumerate() {
            self.wait().await;

            NorFlash::write(self, offset + u32::try_from(idx * WORD).unwrap(), word)?;
        }

        Ok(())
    }
}
