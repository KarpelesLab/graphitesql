//! A new database file that stays empty until a transaction writes it.
//!
//! SQLite creates a database file empty and writes nothing to it until a
//! write transaction commits (`newDatabase` initializes page 1 when the
//! first write transaction begins). graphitesql's pager always holds a page
//! 1, which [`Connection::create_vfs`](super::Connection::create_vfs)
//! commits as soon as the database is created. [`DeferredFile`] keeps the
//! bytes of such commits in memory instead, as long as page 1 still carries
//! the change counter 0 [`fresh_pager`] gives it — no transaction of the
//! connection has committed yet — and writes them out, then passes every
//! access through, from the first commit that changes it. A file left
//! untouched (a session that only reads, or only uses TEMP and attached
//! databases) stays empty, as with sqlite3. While the database has no schema,
//! the file format and text encoding of its header stay 0, as sqlite3 leaves
//! them.

use crate::error::Result;
use crate::pager::WritePager;
use crate::vfs::{File, LockLevel};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::RefCell;

/// A file whose content stays in memory (`pending`) while it is the image of
/// a database no transaction has written (see the module docs).
pub(super) struct DeferredFile {
    inner: Box<dyn File>,
    /// The image the pager wrote, not on disk yet (`None`: pass through).
    pending: RefCell<Option<Vec<u8>>>,
}

impl DeferredFile {
    /// Wrap the empty file `inner`.
    pub(super) fn new(inner: Box<dyn File>) -> DeferredFile {
        DeferredFile {
            inner,
            pending: RefCell::new(Some(Vec::new())),
        }
    }

    /// Whether the image is still held in memory. Another connection that
    /// wrote the file meanwhile ends that: its content is the file's.
    fn deferred(&self) -> bool {
        if self.pending.borrow().is_none() {
            return false;
        }
        if self.inner.size().is_ok_and(|n| n > 0) {
            *self.pending.borrow_mut() = None;
            return false;
        }
        true
    }

    /// Write the held image to the file and pass through from now on.
    fn materialize(&mut self) -> Result<()> {
        if let Some(image) = self.pending.borrow_mut().take()
            && !image.is_empty()
        {
            self.inner.write_all_at(&image, 0)?;
        }
        Ok(())
    }
}

/// The change counter of a page-1 image (bytes 24..28), if it has one.
fn change_counter(image: &[u8]) -> Option<u32> {
    image
        .get(24..28)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

impl File for DeferredFile {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        if self.deferred()
            && let Some(image) = &*self.pending.borrow()
        {
            let start = usize::try_from(offset).unwrap_or(usize::MAX);
            let Some(src) = start
                .checked_add(buf.len())
                .and_then(|end| image.get(start..end))
            else {
                return Err(crate::error::Error::Io("short read".into()));
            };
            buf.copy_from_slice(src);
            return Ok(());
        }
        self.inner.read_exact_at(buf, offset)
    }

    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> Result<()> {
        // A header with no schema yet (schema cookie 0): `newDatabase` leaves
        // the file format and text encoding meta values 0 — the first CREATE
        // sets them (graphitesql's header model always holds them).
        let patched;
        let buf = if offset == 0 && buf.get(40..44) == Some(&[0; 4]) && buf.len() >= 100 {
            let mut b = buf.to_vec();
            b[44..48].fill(0);
            b[56..60].fill(0);
            patched = b;
            &patched[..]
        } else {
            buf
        };
        if self.deferred() {
            let mut pending = self.pending.borrow_mut();
            let image = pending.as_mut().expect("deferred");
            let start = usize::try_from(offset).unwrap_or(usize::MAX);
            let end = start.saturating_add(buf.len());
            if image.len() < end {
                image.resize(end, 0);
            }
            image[start..end].copy_from_slice(buf);
            return Ok(());
        }
        self.inner.write_all_at(buf, offset)
    }

    fn truncate(&mut self, size: u64) -> Result<()> {
        if self.deferred() {
            let size = usize::try_from(size).unwrap_or(usize::MAX);
            self.pending
                .borrow_mut()
                .as_mut()
                .expect("deferred")
                .resize(size, 0);
            return Ok(());
        }
        self.inner.truncate(size)
    }

    fn sync(&mut self) -> Result<()> {
        if self.deferred() {
            // A commit that stamped a change counter of its own: the image
            // is a database a transaction wrote.
            let written = self
                .pending
                .borrow()
                .as_deref()
                .and_then(change_counter)
                .is_some_and(|c| c != 0);
            if !written {
                return Ok(());
            }
            self.materialize()?;
        }
        self.inner.sync()
    }

    fn size(&self) -> Result<u64> {
        if self.deferred()
            && let Some(image) = &*self.pending.borrow()
        {
            return Ok(image.len() as u64);
        }
        self.inner.size()
    }

    fn delete_self(&mut self) -> Result<bool> {
        self.inner.delete_self()
    }

    fn refresh_path(&self) -> Result<()> {
        self.inner.refresh_path()
    }

    fn hold_presence(&self) -> Result<()> {
        self.inner.hold_presence()
    }

    fn sole_opener(&self) -> Result<bool> {
        self.inner.sole_opener()
    }

    fn sole_handle_in_process(&self) -> bool {
        self.inner.sole_handle_in_process()
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        self.inner.lock(level)
    }

    fn lock_wait(&self, level: LockLevel) -> Result<()> {
        self.inner.lock_wait(level)
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        self.inner.unlock(level)
    }

    fn wait_for_lock(&self, level: LockLevel) -> bool {
        self.inner.wait_for_lock(level)
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        self.inner.check_reserved_lock()
    }

    fn foreign_epoch(&self) -> Option<u64> {
        self.inner.foreign_epoch()
    }

    fn wal_index(&self) -> Option<crate::pager::SharedWalIndex> {
        self.inner.wal_index()
    }
}

/// Commit the page 1 of a pager [`WritePager::create`] just made, with the
/// change counter 0 (`newDatabase` leaves it 0; the first commit of a
/// transaction makes it 1, as in a file sqlite3 creates).
/// [`PageSource::is_unwritten`](crate::pager::PageSource::is_unwritten)
/// knows such a database by that counter.
pub(super) fn fresh_pager(mut db: WritePager) -> Result<WritePager> {
    // (The commit advances the counter, wrapping to 0.)
    db.header_mut().change_counter = u32::MAX;
    db.commit()?;
    Ok(db)
}
