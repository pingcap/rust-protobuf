//! Cooperative codecs for selected TiKV messages. Each stream reports wire
//! bytes to a caller-supplied scheduling policy shared by nested messages.
//! Input is already buffered or in memory. A synchronous child is processed
//! as a unit. On cancellation or error discard the partial message and stream.
//!
//! ```ignore
//! use protobuf::async_codec::{AsyncCodedInputStream, AsyncMessage};
//!
//! let mut input = AsyncCodedInputStream::new(reader, checkpoint);
//! request.merge_from_async(&mut input).await?;
//! let bytes = response.write_to_bytes_async(checkpoint).await?;
//! ```

// Rust 2015 cannot parse async fn. Keep explicit Send bounds on the futures.
#![allow(clippy::manual_async_fn)]

use std::future::Future;
use std::io::BufRead;

use protobuf_async_macros::{async_move, await_future};

use error::WireError;
use stream::{DEFAULT_RECURSION_LIMIT, READ_RAW_BYTES_MAX_ALLOC};
use varint::encode_varint32;
use wire_format::{Tag, WireType, WireTypeLengthDelimited};
use {CodedInputStream, CodedOutputStream, Message, ProtobufError, ProtobufResult};

// Bound individual copies of large bytes fields independently of scheduling.
const CHUNK_SIZE: usize = 256 * 1024;

/// Scheduling policy for a stream. A closure returning a Send future works directly.
pub trait Checkpoint: Send {
    /// Report newly processed wire bytes, including tags and length prefixes.
    /// A report can cover a field, a nested message header, or a payload chunk.
    /// Return a ready future to continue without yielding.
    fn checkpoint(&mut self, bytes: usize) -> impl Future<Output = ()> + Send;
}

impl<C, F> Checkpoint for C
where
    C: FnMut(usize) -> F + Send,
    F: Future<Output = ()> + Send,
{
    #[inline]
    fn checkpoint(&mut self, bytes: usize) -> impl Future<Output = ()> + Send {
        self(bytes)
    }
}

/// Optional extension generated only for selected RPC messages. Sizing and
/// initialization checks use the same synchronous methods as `Message`.
pub trait AsyncMessage: Message {
    /// Append after computing sizes on the same unmodified message.
    fn write_to_with_cached_sizes_async<C: Checkpoint>(
        &self,
        os: &mut AsyncCodedOutputStream<C>,
    ) -> impl Future<Output = ProtobufResult<()>> + Send;

    /// Merge fields up to the current input boundary.
    fn merge_from_async<R: BufRead + Send, C: Checkpoint>(
        &mut self,
        is: &mut AsyncCodedInputStream<R, C>,
    ) -> impl Future<Output = ProtobufResult<()>> + Send;

    /// Check initialization, cache sizes and append to the given stream.
    fn write_to_async<C: Checkpoint>(
        &self,
        os: &mut AsyncCodedOutputStream<C>,
    ) -> impl Future<Output = ProtobufResult<()>> + Send {
        async_move! {
            self.check_initialized()?;
            let size = self.compute_size() as usize;
            os.buffer.reserve_exact(size);
            await_future!(self.write_to_with_cached_sizes_async(os))
        }
    }

    /// Serialize into a single, exactly sized buffer.
    fn write_to_bytes_async<C: Checkpoint>(
        &self,
        checkpoint: C,
    ) -> impl Future<Output = ProtobufResult<Vec<u8>>> + Send {
        async_move! {
            let mut os = AsyncCodedOutputStream::new(checkpoint);
            await_future!(self.write_to_async(&mut os))?;
            debug_assert_eq!(os.buffer.len(), self.get_cached_size() as usize);
            Ok(os.into_bytes())
        }
    }

    /// Merge a complete encoded body into this message.
    fn merge_from_bytes_async<C: Checkpoint>(
        &mut self,
        bytes: &[u8],
        checkpoint: C,
    ) -> impl Future<Output = ProtobufResult<()>> + Send {
        async_move! {
            let mut is = AsyncCodedInputStream::from_bytes(bytes, checkpoint);
            await_future!(self.merge_from_async(&mut is))
        }
    }
}

/// Output buffer and scheduling policy shared by all nested messages.
pub struct AsyncCodedOutputStream<C> {
    buffer: Vec<u8>,
    checkpoint: C,
}

impl<C: Checkpoint> AsyncCodedOutputStream<C> {
    /// Create an empty output stream.
    pub fn new(checkpoint: C) -> Self {
        Self::with_capacity(0, checkpoint)
    }

    /// Preallocate the output buffer for an already sized message.
    pub fn with_capacity(capacity: usize, checkpoint: C) -> Self {
        Self {
            buffer: Vec::with_capacity(capacity),
            checkpoint,
        }
    }

    /// Take the written bytes without copying.
    pub fn into_bytes(self) -> Vec<u8> {
        self.buffer
    }

    // A tag and a length are two u32 varints. Write both without setting
    // up a synchronous output stream for every key.
    #[inline]
    fn write_header(&mut self, number: u32, len: u32) -> usize {
        let mut header = [0; 10];
        let tag = Tag::make(number, WireTypeLengthDelimited).value();
        let tag_len = encode_varint32(tag, &mut header);
        let size = tag_len + encode_varint32(len, &mut header[tag_len..]);
        self.buffer.extend_from_slice(&header[..size]);
        size
    }

    /// Write one bytes field, keeping a single tag and length across chunks.
    pub fn write_bytes_async<'a>(
        &'a mut self,
        number: u32,
        bytes: &'a [u8],
    ) -> impl Future<Output = ProtobufResult<()>> + Send + 'a {
        async_move! {
            let header = self.write_header(number, bytes.len() as u32);
            if bytes.len() <= CHUNK_SIZE {
                self.buffer.extend_from_slice(bytes);
                await_future!(self.checkpoint.checkpoint(header + bytes.len()));
                return Ok(());
            }
            await_future!(self.checkpoint.checkpoint(header));
            for chunk in bytes.chunks(CHUNK_SIZE) {
                self.buffer.extend_from_slice(chunk);
                await_future!(self.checkpoint.checkpoint(chunk.len()));
            }
            Ok(())
        }
    }

    /// Append a length-delimited child whose size is already cached.
    pub fn write_message_async<'a, M: AsyncMessage>(
        &'a mut self,
        number: u32,
        value: &'a M,
    ) -> impl Future<Output = ProtobufResult<()>> + Send + 'a {
        async_move! {
            let header = self.write_header(number, value.get_cached_size());
            await_future!(self.checkpoint.checkpoint(header));
            await_future!(value.write_to_with_cached_sizes_async(self))
        }
    }

    /// Run existing field writers without holding a non-Send coded stream
    /// across a checkpoint. Absent fields do not count towards the interval.
    #[doc(hidden)]
    #[inline]
    pub fn write_sync<'a>(
        &'a mut self,
        write: impl FnOnce(&mut CodedOutputStream) -> ProtobufResult<()> + Send + 'a,
    ) -> impl Future<Output = ProtobufResult<()>> + Send + 'a {
        async_move! {
            let start = self.buffer.len();
            CodedOutputStream::append_to_vec(&mut self.buffer, write)?;
            let written = self.buffer.len() - start;
            if written != 0 {
                await_future!(self.checkpoint.checkpoint(written));
            }
            Ok(())
        }
    }
}

/// Buffered input and scheduling policy shared by all nested messages.
pub struct AsyncCodedInputStream<R, C> {
    reader: R,
    checkpoint: C,
    remaining: Option<u64>,
    recursion_left: u32,
}

impl<'a, C: Checkpoint> AsyncCodedInputStream<&'a [u8], C> {
    /// Read an encoded slice without making an intermediate copy.
    pub fn from_bytes(bytes: &'a [u8], checkpoint: C) -> Self {
        // A slice provides an actual outer bound, even for nested length prefixes.
        Self {
            remaining: Some(bytes.len() as u64),
            ..Self::new(bytes, checkpoint)
        }
    }
}

impl<R: BufRead + Send, C: Checkpoint> AsyncCodedInputStream<R, C> {
    /// Read one RPC body through EOF without flattening its buffers.
    pub fn new(reader: R, checkpoint: C) -> Self {
        Self {
            reader,
            checkpoint,
            remaining: None,
            recursion_left: DEFAULT_RECURSION_LIMIT,
        }
    }

    /// Set the same message nesting limit as `CodedInputStream`.
    pub fn set_recursion_limit(&mut self, limit: u32) {
        self.recursion_left = limit;
    }

    /// Merge a length-delimited child using the same reader and checkpoint.
    pub fn merge_message_async<'a, M: AsyncMessage>(
        &'a mut self,
        len: u32,
        message: &'a mut M,
    ) -> impl Future<Output = ProtobufResult<()>> + Send + 'a {
        async_move! {
            if self.recursion_left == 0 {
                return Err(ProtobufError::WireError(WireError::OverRecursionLimit));
            }
            self.consume(len as u64)?;
            let parent = self.remaining.replace(len as u64);
            self.recursion_left -= 1;
            let result = await_future!(message.merge_from_async(self));
            self.recursion_left += 1;
            self.remaining = parent;
            result
        }
    }

    fn consume(&mut self, len: u64) -> ProtobufResult<()> {
        if let Some(ref mut remaining) = self.remaining {
            *remaining = remaining
                .checked_sub(len)
                .ok_or(ProtobufError::WireError(WireError::TruncatedMessage))?;
        }
        Ok(())
    }

    /// Decode ordinary fields inline. Return a deferred field's number and
    /// length after consuming its header, or None at the message boundary.
    #[doc(hidden)]
    pub fn read_fields<'a>(
        &'a mut self,
        mut read_field: impl FnMut(&mut CodedInputStream, u32, WireType) -> ProtobufResult<Option<u64>>
            + Send
            + 'a,
    ) -> impl Future<Output = ProtobufResult<Option<(u32, u32)>>> + Send + 'a {
        async_move! {
            // Keep the same Send decoder across checkpoints. Only a deferred
            // payload needs direct access to the reader again.
            let mut stream = CodedInputStream::from_buffered_reader(&mut self.reader);
            stream.set_recursion_limit(self.recursion_left);
            if let Some(len) = self.remaining {
                stream.push_limit(len)?;
            }
            while !stream.eof()? {
                let start = stream.pos();
                let (number, wire_type) = stream.read_tag_unpack()?;
                let len = read_field(&mut stream, number, wire_type)?;
                let used = stream.pos();
                await_future!(self.checkpoint.checkpoint((used - start) as usize));
                if let Some(len) = len {
                    if len > u32::MAX as u64 || len > stream.bytes_until_limit() {
                        return Err(ProtobufError::WireError(WireError::TruncatedMessage));
                    }
                    drop(stream);
                    self.consume(used)?;
                    return Ok(Some((number, len as u32)));
                }
            }
            let used = stream.pos();
            drop(stream);
            self.consume(used)?;
            if self.remaining.unwrap_or(0) != 0 {
                return Err(ProtobufError::WireError(WireError::TruncatedMessage));
            }
            Ok(None)
        }
    }

    /// Read a bytes field after consuming its length prefix.
    pub fn read_bytes_into_async<'a>(
        &'a mut self,
        len: u32,
        dst: &'a mut Vec<u8>,
    ) -> impl Future<Output = ProtobufResult<()>> + Send + 'a {
        async_move! {
            self.consume(len as u64)?;
            let mut left = len as usize;
            dst.clear();
            // A length prefix alone cannot justify a large allocation. A buffered
            // fragment can, even if the rest of the field arrives in later reads.
            if left > READ_RAW_BYTES_MAX_ALLOC {
                let buffered = self.reader.fill_buf()?.len();
                dst.reserve_exact(left.min(buffered.max(READ_RAW_BYTES_MAX_ALLOC)));
            } else {
                dst.reserve(left);
            }
            while left > 0 {
                let n = left.min(CHUNK_SIZE);
                self.read_chunk(dst, n)?;
                left -= n;
                await_future!(self.checkpoint.checkpoint(n));
            }
            Ok(())
        }
    }

    fn read_chunk(&mut self, dst: &mut Vec<u8>, mut left: usize) -> ProtobufResult<()> {
        while left > 0 {
            let buf = self.reader.fill_buf()?;
            if buf.is_empty() {
                return Err(ProtobufError::WireError(WireError::TruncatedMessage));
            }
            let n = left.min(buf.len());
            dst.extend_from_slice(&buf[..n]);
            self.reader.consume(n);
            left -= n;
        }
        Ok(())
    }
}

/// Keep short byte strings in the synchronous read loop. Defer larger ones
/// before mutating the destination, including before pushing a repeated key.
#[doc(hidden)]
pub fn read_bytes_or_defer<'a>(
    is: &mut CodedInputStream,
    target: impl FnOnce() -> &'a mut Vec<u8>,
) -> ProtobufResult<Option<u64>> {
    let len = is.read_raw_varint64()?;
    if len > CHUNK_SIZE as u64 {
        return Ok(Some(len));
    }
    is.read_raw_bytes_into(len as u32, target())?;
    Ok(None)
}
