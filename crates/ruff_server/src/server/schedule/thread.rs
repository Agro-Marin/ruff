#![allow(clippy::doc_markdown)]

use std::fmt;

mod pool;
mod priority;

pub(super) use pool::Pool;
pub(super) use priority::ThreadPriority;

pub(super) struct Builder {
    priority: ThreadPriority,
    inner: jod_thread::Builder,
}

impl Builder {
    pub(super) fn new(priority: ThreadPriority) -> Builder {
        Builder {
            priority,
            inner: jod_thread::Builder::new(),
        }
    }

    pub(super) fn name(self, name: String) -> Builder {
        Builder {
            inner: self.inner.name(name),
            ..self
        }
    }

    pub(super) fn stack_size(self, size: usize) -> Builder {
        Builder {
            inner: self.inner.stack_size(size),
            ..self
        }
    }

    pub(super) fn spawn<F, T>(self, f: F) -> std::io::Result<JoinHandle<T>>
    where
        F: FnOnce() -> T,
        F: Send + 'static,
        T: Send + 'static,
    {
        let inner_handle = self.inner.spawn(move || {
            self.priority.apply_to_current_thread();
            f()
        })?;

        Ok(JoinHandle {
            inner: Some(inner_handle),
            allow_leak: false,
        })
    }
}

pub(crate) struct JoinHandle<T = ()> {
    inner: Option<jod_thread::JoinHandle<T>>,
    allow_leak: bool,
}

impl<T> JoinHandle<T> {
    pub(crate) fn join(mut self) -> T {
        self.inner.take().unwrap().join()
    }
}

impl<T> Drop for JoinHandle<T> {
    fn drop(&mut self) {
        if !self.allow_leak {
            return;
        }

        if let Some(join_handle) = self.inner.take() {
            join_handle.detach();
        }
    }
}

impl<T> fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad("JoinHandle { .. }")
    }
}
