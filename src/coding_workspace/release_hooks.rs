//! One-shot test interruptions on the thread holding the owner locks.
use std::cell::Cell;
use std::io;

thread_local! {
    pub(crate) static BEFORE_DETACH: Cell<Option<Box<dyn FnOnce()>>> = Cell::new(None);
    pub(super) static BEFORE_FILE_REMOVE: Cell<Option<Box<dyn FnOnce()>>> = Cell::new(None);
    pub(super) static AFTER_FILE_MOVE: Cell<Option<Box<dyn FnOnce()>>> = Cell::new(None);
    pub(crate) static INTERRUPT_AFTER_UNLINK: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn before_detach() {
    if let Some(edit) = BEFORE_DETACH.take() {
        edit();
    }
}

pub(super) fn after_unlink() -> io::Result<()> {
    if INTERRUPT_AFTER_UNLINK.replace(false) {
        return Err(io::Error::other("interrupted after the first unlink"));
    }
    Ok(())
}
