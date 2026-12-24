//! Fallback cleanup for paths created exclusively by a test.

/// Attempt cleanup on unwind and surface errors on the normal path.
pub struct Cleanup<F: FnOnce() -> std::io::Result<()>>(Option<F>);

impl<F: FnOnce() -> std::io::Result<()>> Cleanup<F> {
    /// Arm immediately after exclusive creation succeeds.
    pub fn new(remove: F) -> Self {
        Self(Some(remove))
    }

    /// Remove the resource now, before the path can be reused.
    pub fn remove(mut self) {
        let remove = self.0.take().unwrap();
        remove().unwrap();
    }
}

impl<F: FnOnce() -> std::io::Result<()>> Drop for Cleanup<F> {
    fn drop(&mut self) {
        if let Some(remove) = self.0.take() {
            let _ = remove();
        }
    }
}
