//! Checked, stack-owned scratch space for formatting UTF-8 text.

use crate::buffer::CapacityError;
use crate::number::{Integer, IntegerBuffer};
use std::mem::MaybeUninit;
use std::str::{self, Utf8Error};

/// Failure to append a complete piece of text to a fixed-capacity buffer.
#[derive(Debug, thiserror::Error)]
pub enum StackError {
    /// The append would exceed the buffer capacity.
    #[error(transparent)]
    Capacity(#[from] CapacityError),
    /// The appended bytes were not a complete UTF-8 string.
    #[error(transparent)]
    InvalidUtf8(#[from] Utf8Error),
    /// A signed integer was negative.
    #[error("cannot zero-pad a negative integer as unsigned text")]
    NegativeInteger,
}

/// An allocation-free UTF-8 formatting buffer with capacity `N` bytes.
/// Every failed append preserves the written prefix.
pub struct StackBuf<const N: usize> {
    bytes: [MaybeUninit<u8>; N],
    len: usize,
}

impl<const N: usize> Default for StackBuf<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> StackBuf<N> {
    /// Create an empty buffer with a fixed byte capacity.
    pub const fn new() -> Self {
        Self {
            bytes: [MaybeUninit::uninit(); N],
            len: 0,
        }
    }

    /// Return the current length in bytes.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Report whether no bytes have been written.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Borrow only the written prefix as bytes.
    #[cfg_attr(
        not(test),
        expect(
            unsafe_code,
            reason = "Expose only the initialized prefix of the stack buffer."
        )
    )]
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: Each append initializes its full destination before
        // increasing len. Failed appends leave len intact, and the backing
        // array remains borrowed for the lifetime of the returned slice.
        unsafe { self.bytes[..self.len].assume_init_ref() }
    }

    /// Borrow the written prefix as UTF-8 text.
    #[cfg_attr(
        not(test),
        expect(
            unsafe_code,
            reason = "The buffer accepts only complete UTF-8 strings."
        )
    )]
    pub fn as_str(&self) -> &str {
        // SAFETY: The prefix starts empty. Each append adds only complete UTF-8
        // text or ASCII digits, and the backing bytes are private.
        unsafe { str::from_utf8_unchecked(self.as_bytes()) }
    }

    /// Append one ASCII byte.
    ///
    /// # Errors
    /// Returns an error if the byte is not ASCII or there is no room.
    pub fn push_byte(&mut self, byte: u8) -> Result<(), StackError> {
        let end = self.end(1)?;
        if !byte.is_ascii() {
            return self.push_bytes(&[byte]);
        }
        self.bytes[self.len].write(byte);
        self.len = end;
        Ok(())
    }

    /// Append bytes that form a complete UTF-8 string.
    ///
    /// # Errors
    /// Returns an error if the bytes are invalid UTF-8 or exceed the remaining capacity.
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Result<(), StackError> {
        let end = self.end(bytes.len())?;
        self.append(str::from_utf8(bytes)?, end);
        Ok(())
    }

    /// Append valid UTF-8 text.
    ///
    /// # Errors
    /// Returns an error if the text exceeds the remaining capacity.
    pub fn push_str(&mut self, text: &str) -> Result<(), CapacityError> {
        let end = self.end(text.len())?;
        self.append(text, end);
        Ok(())
    }

    /// Append a nonnegative integer in decimal, padded with leading ASCII zeroes.
    /// The minimum width never truncates the integer's digits.
    ///
    /// # Errors
    /// Returns an error if the integer is negative or the result exceeds capacity.
    pub fn push_padded_uint<T: Integer>(
        &mut self,
        value: T,
        min_width: usize,
    ) -> Result<(), StackError> {
        let mut formatter = IntegerBuffer::new();
        let digits = formatter.format(value).as_bytes();
        if digits.starts_with(b"-") {
            return Err(StackError::NegativeInteger);
        }
        let end = self.end(min_width.max(digits.len()))?;
        let digit_start = end - digits.len();
        let padding = &mut self.bytes[self.len..digit_start];
        // Small zero prefixes need only a copy from constant storage.
        if let Some(zeros) = b"000000".get(..padding.len()) {
            padding.write_copy_of_slice(zeros);
        } else {
            padding.fill(MaybeUninit::new(b'0'));
        }
        self.bytes[digit_start..end].write_copy_of_slice(digits);
        self.len = end;
        Ok(())
    }

    fn end(&self, additional: usize) -> Result<usize, CapacityError> {
        match self.len.checked_add(additional) {
            Some(end) if end <= N => Ok(end),
            end => Err(CapacityError::Limit {
                required: end.unwrap_or(usize::MAX),
                limit: N,
            }),
        }
    }

    fn append(&mut self, text: &str, end: usize) {
        self.bytes[self.len..end].write_copy_of_slice(text.as_bytes());
        self.len = end;
    }
}
