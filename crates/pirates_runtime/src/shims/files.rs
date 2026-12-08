//! Contents of an open guest file. Large read-only files are memory-mapped so
//! that the ten 100 MB asset packs are paged in on demand.
use std::path::Path;
use std::sync::Arc;

#[cfg(unix)]
mod map {
    use std::ffi::c_void;
    use std::os::fd::AsRawFd;

    extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
    }

    pub struct Mapping {
        ptr: *mut c_void,
        len: usize,
    }
    // Read-only and private: safe to share.
    unsafe impl Send for Mapping {}
    unsafe impl Sync for Mapping {}

    impl Mapping {
        pub fn new(file: &std::fs::File, len: usize) -> Option<Self> {
            // PROT_READ, MAP_PRIVATE
            let ptr = unsafe { mmap(std::ptr::null_mut(), len, 1, 2, file.as_raw_fd(), 0) };
            (ptr as isize != -1).then_some(Self { ptr, len })
        }
        pub fn bytes(&self) -> &[u8] {
            unsafe { std::slice::from_raw_parts(self.ptr.cast(), self.len) }
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            unsafe { munmap(self.ptr, self.len) };
        }
    }
}

#[cfg(not(unix))]
mod map {
    pub struct Mapping(Vec<u8>);
    impl Mapping {
        pub fn new(mut file: &std::fs::File, len: usize) -> Option<Self> {
            let mut data = Vec::with_capacity(len);
            std::io::Read::read_to_end(&mut file, &mut data).ok()?;
            Some(Self(data))
        }
        pub fn bytes(&self) -> &[u8] {
            &self.0
        }
    }
}

#[derive(Clone)]
pub enum FileData {
    Owned(Vec<u8>),
    Mapped(Arc<map::Mapping>),
}

impl FileData {
    pub fn open(path: &Path, writable: bool) -> Option<Self> {
        let file = std::fs::File::open(path).ok()?;
        let len = file.metadata().ok()?.len() as usize;
        if !writable && len >= 1 << 20 {
            if let Some(m) = map::Mapping::new(&file, len) {
                return Some(Self::Mapped(Arc::new(m)));
            }
        }
        std::fs::read(path).ok().map(Self::Owned)
    }

    pub fn owned_mut(&mut self) -> &mut Vec<u8> {
        if let Self::Mapped(m) = self {
            *self = Self::Owned(m.bytes().to_vec());
        }
        match self {
            Self::Owned(v) => v,
            Self::Mapped(_) => unreachable!(),
        }
    }
}

impl From<Vec<u8>> for FileData {
    fn from(v: Vec<u8>) -> Self {
        Self::Owned(v)
    }
}

impl std::ops::Deref for FileData {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(v) => v,
            Self::Mapped(m) => m.bytes(),
        }
    }
}

impl AsRef<[u8]> for FileData {
    fn as_ref(&self) -> &[u8] {
        self
    }
}
