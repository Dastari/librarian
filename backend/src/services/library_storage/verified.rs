//! A copy is checked before it is published (issue #68).
//!
//! Bytes on their way into a library go to a temporary name and are renamed or linked into place
//! only once complete. "Complete" used to mean "the reader said end of file", which is also what a
//! source cut short says: a share that dropped mid-read, a file still being written, a truncated
//! download. [`LengthChecked`] makes the end of the stream a check against the size the source
//! reported when it was opened, so a short (or growing) source fails the copy, the temporary file
//! is removed, and nothing partial ever gets the real name.

use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, ReadBuf};

/// Wraps a reader that must yield exactly `expected` bytes.
pub struct LengthChecked<R> {
    inner: R,
    expected: u64,
    seen: u64,
}

impl<R> LengthChecked<R> {
    pub fn new(inner: R, expected: u64) -> Self {
        Self {
            inner,
            expected,
            seen: 0,
        }
    }
}

/// The error a copy fails with when its source ended early or ran long.
pub fn length_mismatch(expected: u64, seen: u64) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        format!(
            "the source changed size during the copy: expected {expected} bytes, read {seen}; nothing was placed"
        ),
    )
}

impl<R: AsyncRead + Unpin> AsyncRead for LengthChecked<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let read = (buf.filled().len() - before) as u64;
                this.seen = this.seen.saturating_add(read);
                if this.seen > this.expected || (read == 0 && this.seen != this.expected) {
                    // A failed read must leave the buffer as it found it.
                    buf.set_filled(before);
                    return Poll::Ready(Err(length_mismatch(this.expected, this.seen)));
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn the_exact_length_reads_through() {
        let mut reader = LengthChecked::new(&b"0123456789"[..], 10);
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, b"0123456789");
    }

    #[tokio::test]
    async fn a_source_cut_short_fails_at_its_end() {
        let mut reader = LengthChecked::new(&b"01234"[..], 10);
        let mut out = Vec::new();
        let error = reader.read_to_end(&mut out).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
        assert!(error.to_string().contains("expected 10 bytes, read 5"));
    }

    #[tokio::test]
    async fn a_source_that_grew_fails_too() {
        let mut reader = LengthChecked::new(&b"0123456789AB"[..], 10);
        let mut out = Vec::new();
        assert!(reader.read_to_end(&mut out).await.is_err());
    }
}
