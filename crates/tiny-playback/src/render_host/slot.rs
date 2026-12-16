use std::{
    mem,
    ops::Deref,
    sync::{Arc, Mutex},
};

#[derive(Debug, Default)]
struct RetainedBuffers {
    buffers: Vec<Vec<u8>>,
    retained_bytes: usize,
}

#[derive(Clone, Default, Debug)]
pub struct FrameBufferPool {
    inner: Arc<Mutex<RetainedBuffers>>,
}

impl FrameBufferPool {
    const MAX_RETAINED_BUFFERS: usize = 12;
    // Keep a bounded cache of idle buffers. At 4K a handful of BGRA planes is
    // already hundreds of megabytes, so count retained capacity, not just the
    // number of buffers.
    const MAX_RETAINED_BYTES: usize = 64 * 1024 * 1024;

    pub fn rent(&self, min_capacity: usize) -> PooledBytes {
        let mut inner = self.inner.lock().expect("frame buffer pool poisoned");
        let index = inner
            .buffers
            .iter()
            .position(|buffer| buffer.capacity() >= min_capacity)
            .unwrap_or(inner.buffers.len());
        let mut bytes = if index < inner.buffers.len() {
            let bytes = inner.buffers.swap_remove(index);
            inner.retained_bytes = inner.retained_bytes.saturating_sub(bytes.capacity());
            bytes
        } else {
            Vec::with_capacity(min_capacity)
        };
        bytes.clear();
        PooledBytes {
            bytes,
            pool: Some(self.clone()),
        }
    }

    fn recycle(&self, mut bytes: Vec<u8>) {
        bytes.clear();
        let capacity = bytes.capacity();
        let mut inner = self.inner.lock().expect("frame buffer pool poisoned");
        if inner.buffers.len() < Self::MAX_RETAINED_BUFFERS
            && inner.retained_bytes.saturating_add(capacity) <= Self::MAX_RETAINED_BYTES
        {
            inner.retained_bytes = inner.retained_bytes.saturating_add(capacity);
            inner.buffers.push(bytes);
        }
    }
}

#[derive(Debug)]
pub struct PooledBytes {
    bytes: Vec<u8>,
    pool: Option<FrameBufferPool>,
}

impl PooledBytes {
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        Self { bytes, pool: None }
    }

    pub fn extend_from_slice(&mut self, data: &[u8]) {
        self.bytes.extend_from_slice(data);
    }

    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.bytes.as_mut_ptr()
    }

    pub fn resize(&mut self, len: usize, value: u8) {
        self.bytes.resize(len, value);
    }

    pub fn into_vec(mut self) -> Vec<u8> {
        self.pool = None;
        mem::take(&mut self.bytes)
    }

    pub fn capacity(&self) -> usize {
        self.bytes.capacity()
    }
}

impl Clone for PooledBytes {
    fn clone(&self) -> Self {
        Self::from_vec(self.bytes.clone())
    }
}

impl Deref for PooledBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.bytes
    }
}

impl Drop for PooledBytes {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.recycle(mem::take(&mut self.bytes));
        }
    }
}

impl From<Vec<u8>> for PooledBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self::from_vec(bytes)
    }
}

impl PartialEq for PooledBytes {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl Eq for PooledBytes {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pool_retains_only_its_byte_budget() {
        let pool = FrameBufferPool::default();
        let size = FrameBufferPool::MAX_RETAINED_BYTES / 2 + 1;
        let first = pool.rent(size);
        let second = pool.rent(size);
        let third = pool.rent(size);

        drop(first);
        drop(second);
        drop(third);

        let inner = pool.inner.lock().expect("frame buffer pool poisoned");
        assert_eq!(inner.buffers.len(), 1);
        assert!(inner.retained_bytes <= FrameBufferPool::MAX_RETAINED_BYTES);
        assert_eq!(inner.retained_bytes, size);
    }

    #[test]
    fn renting_removes_the_buffer_from_the_retained_byte_budget() {
        let pool = FrameBufferPool::default();
        let size = 4096;
        drop(pool.rent(size));
        assert_eq!(
            pool.inner
                .lock()
                .expect("frame buffer pool poisoned")
                .retained_bytes,
            size
        );

        let rented = pool.rent(size);
        {
            let inner = pool.inner.lock().expect("frame buffer pool poisoned");
            assert!(inner.buffers.is_empty());
            assert_eq!(inner.retained_bytes, 0);
        }
        drop(rented);
        assert_eq!(
            pool.inner
                .lock()
                .expect("frame buffer pool poisoned")
                .retained_bytes,
            size
        );
    }
}
