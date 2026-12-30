//! Trait to read and write some bytes from a buffer

/// Error information
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum ErrorKind {
    /// Value is out of range.
    OutOfRange,
    /// Not enough space to store value.
    NotEnoughSpace,
    /// Integer operation overflow.
    Overflow,
    /// Invalid value.
    Invalid,
    /// Too many packets are waiting for an acknowledgement.
    MaxInflight,
    /// The packet is bigger than the maximum size.
    PacketTooBig,
    /// The connection is closed.
    Closed,
    /// The store of the packets failed.
    Store,
    #[cfg(feature = "std")]
    /// Std io error
    StdIo(#[cfg_attr(feature = "defmt", defmt(Debug2Format))] std::io::ErrorKind),
}

impl core::fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ErrorKind::OutOfRange => write!(f, "value is out of range"),
            ErrorKind::NotEnoughSpace => write!(f, "not enough space"),
            ErrorKind::Invalid => write!(f, "value is invalid"),
            ErrorKind::Overflow => write!(f, "overflowed"),
            ErrorKind::MaxInflight => write!(f, "too many packets in flight"),
            ErrorKind::PacketTooBig => write!(f, "packet is too big"),
            ErrorKind::Closed => write!(f, "closed"),
            ErrorKind::Store => write!(f, "store failed"),
            #[cfg(feature = "std")]
            ErrorKind::StdIo(kind) => write!(f, "{kind}"),
        }
    }
}

/// Error returned while encoding a packet.
#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub struct Error {
    kind: ErrorKind,
    // TODO: make available with format
    msg: &'static str,
}

impl Error {
    /// Creates an error with a message describing the context.
    pub const fn new(kind: ErrorKind, msg: &'static str) -> Self {
        Self { kind, msg }
    }

    /// Creates an error from an I/O one, with a message describing the context.
    #[cfg(feature = "std")]
    pub fn from_io(error: &std::io::Error, msg: &'static str) -> Self {
        Self::new(ErrorKind::StdIo(error.kind()), msg)
    }

    /// Returns the kind of the error
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Returns `true` if it's an I/O error.
    ///
    /// A packet is validated before it's written, so with any other error nothing was written.
    #[must_use]
    pub fn is_io(&self) -> bool {
        #[cfg(feature = "std")]
        let is_io = matches!(self.kind, ErrorKind::StdIo(_));
        #[cfg(not(feature = "std"))]
        let is_io = false;

        is_io
    }
}

impl core::error::Error for Error {}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} {}", self.kind, self.msg,)
    }
}

/// Destination of an encoded value.
///
/// With the `std` feature it's implemented by every [`std::io::Write`].
pub trait WriteBytes {
    /// Writes all the bytes, the context is the message of the error.
    ///
    /// # Errors
    ///
    /// If only some of the bytes, or none, could be written.
    fn write_bytes(&mut self, bytes: &[u8], context: &'static str) -> Result<(), Error>;
}

#[cfg(feature = "std")]
impl<W> WriteBytes for W
where
    W: std::io::Write + ?Sized,
{
    fn write_bytes(&mut self, bytes: &[u8], context: &'static str) -> Result<(), Error> {
        self.write_all(bytes)
            .map_err(|error| Error::from_io(&error, context))
    }
}

/// Discards the bytes, to only check that a value is valid.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sink;

impl WriteBytes for Sink {
    fn write_bytes(&mut self, _bytes: &[u8], _context: &'static str) -> Result<(), Error> {
        Ok(())
    }
}

/// Writes into a slice, without allocating.
#[derive(Debug, PartialEq, Eq)]
pub struct SliceWriter<'a> {
    buf: &'a mut [u8],
    written: usize,
}

impl<'a> SliceWriter<'a> {
    /// Writes from the start of the buffer.
    #[must_use]
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, written: 0 }
    }

    /// Returns how many bytes were written.
    #[must_use]
    pub fn written(&self) -> usize {
        self.written
    }
}

impl WriteBytes for SliceWriter<'_> {
    /// It's an error with [`ErrorKind::NotEnoughSpace`] if the bytes don't fit, and none is written.
    fn write_bytes(&mut self, bytes: &[u8], context: &'static str) -> Result<(), Error> {
        self.buf
            .get_mut(self.written..)
            .and_then(|buf| buf.get_mut(..bytes.len()))
            .ok_or(Error::new(ErrorKind::NotEnoughSpace, context))?
            .copy_from_slice(bytes);

        self.written += bytes.len();

        Ok(())
    }
}

/// Validates a value before encoding it
pub trait Input<V>
where
    V: ?Sized,
{
    /// Result of the validation.
    type Validated;

    /// Checks that the value can be encoded.
    fn validate_value(value: &V) -> Result<Self::Validated, Error>;
}

/// Validates a type parsed from bytes
pub trait Parsed {
    /// Checks that the parsed bytes are valid.
    fn validate(&self) -> Result<(), Error>;
}

/// Encodes a value
pub trait Encode<V>: Input<V>
where
    V: ?Sized,
{
    /// Calculates the encode length from the value.
    ///
    /// The value should not be validated inside this call.
    fn encode_len(value: &V) -> Result<usize, Error>;

    /// Writes the value into the buffer.
    ///
    /// It will return the number of bytes written.
    fn write_sync<W>(writer: &mut W, value: &V) -> Result<usize, Error>
    where
        W: WriteBytes;
}

/// Decodes a value from bytes
pub trait Decode<'a>: Parsed {
    /// Decoded value.
    type Out;

    /// Decodes a value from the start of the buffer, returning it with the remaining bytes.
    fn parse(buf: &'a [u8]) -> Result<(Self::Out, &'a [u8]), Error>;

    /// Decodes a value that must use the whole buffer.
    fn consume(buf: &'a [u8]) -> Result<Self::Out, Error> {
        let (this, rest) = Self::parse(buf)?;

        if !rest.is_empty() {
            return Err(Error::new(
                ErrorKind::Invalid,
                "remaining bytes in consumed packet",
            ));
        }

        Ok(this)
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn slice_writer_writes_only_what_fits() {
        let mut buf = [0; 4];
        let mut writer = SliceWriter::new(&mut buf);

        writer.write_bytes(&[1, 2, 3], "test").unwrap();
        let err = writer.write_bytes(&[4, 5], "test").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotEnoughSpace);
        assert_eq!(writer.written(), 3);

        writer.write_bytes(&[4], "test").unwrap();
        writer.write_bytes(&[], "test").unwrap();
        assert_eq!(writer.written(), 4);
        assert_eq!(buf, [1, 2, 3, 4]);
    }
}
