//! A photo's file, read before its decode takes a render worker. The background preparation renders on a few workers of
//! its own ([`crate::prep::render_pool`]): a file read there keeps a worker waiting for a network share instead of
//! decoding, and the share waits while the worker decodes. So the build's lanes read, and hand the bytes to the
//! decode on the worker.

use std::cell::RefCell;
use std::sync::atomic::AtomicBool;

use crate::memory::Permit;

/// The bytes of the photo at `path`, or why it could not be read.
pub(crate) struct ReadAhead {
    path: String,
    read: Result<Vec<u8>, String>,
    /// The file counts at the memory gate until its decode, which counts it itself, takes it.
    _permit: Permit<'static>,
}

thread_local! {
    static READY: RefCell<Option<ReadAhead>> = const { RefCell::new(None) };
}

impl ReadAhead {
    /// Read the photo at `path`, giving way to the reads somebody waits for. It waits until the file fits at the memory
    /// gate, so not for a render worker. `None` when `cancel` was set meanwhile.
    pub(crate) fn read(path: &str, cancel: &AtomicBool) -> Option<ReadAhead> {
        let len = std::fs::metadata(path).map_or(0, |m| usize::try_from(m.len()).unwrap_or(usize::MAX));
        let permit = crate::memory::work_gate().acquire_unless(len, cancel)?;
        let read = crate::read_turn::unhurried(|| crate::files::read_photo_file(path));
        Some(ReadAhead { path: path.to_string(), read, _permit: permit })
    }
}

/// Run `f`, whose first decode of the photo read ahead takes these bytes.
pub(crate) fn with<R>(ahead: Option<ReadAhead>, f: impl FnOnce() -> R) -> R {
    // (a worker waiting inside one photo's decode can take up another photo: each gets its own file, and the one before
    // is put back)
    struct Restore(Option<ReadAhead>);
    impl Drop for Restore {
        fn drop(&mut self) {
            READY.with(|r| r.replace(self.0.take()));
        }
    }
    let _restore = Restore(READY.with(|r| r.replace(ahead)));
    f()
}

/// The photo at `path` when this thread has it read ahead: once, as the bytes go to its decode.
pub(crate) fn take(path: &str) -> Option<Result<Vec<u8>, String>> {
    READY.with(|r| {
        let mut ready = r.borrow_mut();
        ready.as_ref().is_some_and(|a| a.path == path).then(|| ready.take().map(|a| a.read)).flatten()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, bytes: &[u8]) -> String {
        let path = std::env::temp_dir().join(format!("lc-read-ahead-{name}-{}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn each_photos_decode_takes_its_own_file_even_inside_anothers() {
        let (a, b) = (file("a", b"first"), file("b", b"second"));
        let go_on = AtomicBool::new(false);
        let (first, second) = (ReadAhead::read(&a, &go_on), ReadAhead::read(&b, &go_on));
        for path in [&a, &b] {
            std::fs::remove_file(path).unwrap();
        }
        with(first, || {
            // (as a worker that takes up another photo while it waits)
            with(second, || {
                assert!(take(&a).is_none(), "the other photo's file");
                assert_eq!(take(&b), Some(Ok(b"second".to_vec())));
            });
            assert_eq!(take(&a), Some(Ok(b"first".to_vec())), "still there after the photo inside");
            assert!(take(&a).is_none(), "the bytes went to the first decode");
        });
        assert!(take(&a).is_none(), "nothing stays behind on the worker");
    }

    #[test]
    fn a_photo_that_cannot_be_read_says_so_and_a_stop_reads_nothing() {
        let gone = file("gone", b"");
        std::fs::remove_file(&gone).unwrap();
        let read = with(ReadAhead::read(&gone, &AtomicBool::new(false)), || take(&gone));
        assert!(matches!(read, Some(Err(e)) if e.contains(&gone)));
        assert!(ReadAhead::read(&gone, &AtomicBool::new(true)).is_none());
    }
}
