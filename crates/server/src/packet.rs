//! MySQL packet framing: 3-byte length, 1-byte sequence id, payload.

use std::io::{self, Read, Write};

const MAX_FRAME: usize = 0xFF_FFFF;

/// The error inside the `io::Error` `read_packet` returns for a packet
/// larger than the cap (see `PacketIo::set_max_packet`).
#[derive(Debug)]
struct PacketTooBig;

impl std::fmt::Display for PacketTooBig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("packet bigger than the maximum allowed")
    }
}

impl std::error::Error for PacketTooBig {}

/// Whether `e` is `read_packet`'s error for a packet over the cap.
pub fn is_packet_too_big(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<PacketTooBig>())
}

/// Packet reader/writer over a byte stream, tracking the sequence id.
pub struct PacketIo<S> {
    stream: S,
    seq: u8,
    /// The largest payload `read_packet` accepts.
    max_packet: usize,
}

impl<S: Read + Write> PacketIo<S> {
    pub fn new(stream: S) -> PacketIo<S> {
        PacketIo {
            stream,
            seq: 0,
            max_packet: usize::MAX,
        }
    }

    /// Caps the payload size `read_packet` accepts (unlimited by default):
    /// a larger packet is an error `is_packet_too_big` recognises, raised
    /// before its body is read.
    pub fn set_max_packet(&mut self, max: usize) {
        self.max_packet = max;
    }

    /// The underlying stream.
    pub fn get_mut(&mut self) -> &mut S {
        &mut self.stream
    }

    /// Start of a new command: the next packet has sequence id 0.
    pub fn reset_seq(&mut self) {
        self.seq = 0;
    }

    /// Read one logical packet, joining 0xFFFFFF-byte frames. A packet over
    /// the cap is an error; the stream is then mid-packet and unusable.
    pub fn read_packet(&mut self) -> io::Result<Vec<u8>> {
        let mut payload = Vec::new();
        loop {
            let mut head = [0u8; 4];
            self.stream.read_exact(&mut head)?;
            let len = head[0] as usize | (head[1] as usize) << 8 | (head[2] as usize) << 16;
            if head[3] != self.seq {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "packet out of order: got {}, expected {}",
                        head[3], self.seq
                    ),
                ));
            }
            self.seq = self.seq.wrapping_add(1);
            let start = payload.len();
            if start + len > self.max_packet {
                return Err(io::Error::new(io::ErrorKind::InvalidData, PacketTooBig));
            }
            // Grow the buffer as the bytes arrive, not to the length the
            // client claims: a header alone must not cost 16 MiB.
            let got = (&mut self.stream)
                .take(len as u64)
                .read_to_end(&mut payload)?;
            if got < len {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed mid-packet",
                ));
            }
            if len < MAX_FRAME {
                return Ok(payload);
            }
        }
    }

    /// Write one logical packet, splitting at 0xFFFFFF bytes (an exact
    /// multiple gets a trailing empty frame).
    pub fn write_packet(&mut self, payload: &[u8]) -> io::Result<()> {
        let mut rest = payload;
        loop {
            let n = rest.len().min(MAX_FRAME);
            let head = [n as u8, (n >> 8) as u8, (n >> 16) as u8, self.seq];
            self.seq = self.seq.wrapping_add(1);
            self.stream.write_all(&head)?;
            self.stream.write_all(&rest[..n])?;
            rest = &rest[n..];
            if n < MAX_FRAME {
                return Ok(());
            }
        }
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn round_trip(payload: &[u8]) -> (Vec<u8>, u8) {
        let mut w = PacketIo::new(Cursor::new(Vec::new()));
        w.write_packet(payload).unwrap();
        let wire = w.get_mut().get_ref().clone();
        let frames_seq = w.seq;
        let mut r = PacketIo::new(Cursor::new(wire));
        let got = r.read_packet().unwrap();
        assert_eq!(r.seq, frames_seq);
        (got, frames_seq)
    }

    #[test]
    fn packet_round_trip_small_and_huge() {
        assert_eq!(round_trip(&[]), (vec![], 1));
        assert_eq!(round_trip(&[7; 10]), (vec![7; 10], 1));
        let exact = vec![1u8; MAX_FRAME];
        assert_eq!(round_trip(&exact), (exact, 2));
        let big = vec![2u8; MAX_FRAME + 5];
        assert_eq!(round_trip(&big), (big, 2));
    }

    #[test]
    fn packet_frames_carry_increasing_sequence_ids() {
        let mut w = PacketIo::new(Cursor::new(Vec::new()));
        w.write_packet(&vec![0u8; MAX_FRAME]).unwrap();
        let wire = w.get_mut().get_ref();
        assert_eq!(&wire[..4], &[0xFF, 0xFF, 0xFF, 0]);
        assert_eq!(&wire[4 + MAX_FRAME..], &[0, 0, 0, 1]);
    }

    #[test]
    fn packet_over_max_is_too_big() {
        let mut w = PacketIo::new(Cursor::new(Vec::new()));
        w.write_packet(&[9; 6]).unwrap();
        let wire = w.get_mut().get_ref().clone();

        let mut r = PacketIo::new(Cursor::new(wire.clone()));
        r.set_max_packet(6);
        assert_eq!(r.read_packet().unwrap(), vec![9; 6]);

        let mut r = PacketIo::new(Cursor::new(wire));
        r.set_max_packet(5);
        let e = r.read_packet().unwrap_err();
        assert!(is_packet_too_big(&e), "{e:?}");
        assert!(!is_packet_too_big(&io::Error::other("x")));
    }

    #[test]
    fn packet_over_max_across_frames_is_too_big() {
        // The second frame pushes the joined payload over the cap; its body
        // is never read (the wire has only its header).
        let mut wire = vec![0xFF, 0xFF, 0xFF, 0];
        wire.extend(std::iter::repeat_n(0u8, MAX_FRAME));
        wire.extend_from_slice(&[2, 0, 0, 1]);
        let mut r = PacketIo::new(Cursor::new(wire));
        r.set_max_packet(MAX_FRAME + 1);
        assert!(is_packet_too_big(&r.read_packet().unwrap_err()));
    }

    /// A stream that records the largest buffer `read` was handed: what the
    /// reader had allocated for the bytes still to come.
    struct Recording {
        inner: Cursor<Vec<u8>>,
        largest_buf: usize,
    }

    impl Read for Recording {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.largest_buf = self.largest_buf.max(buf.len());
            self.inner.read(buf)
        }
    }

    impl Write for Recording {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn packet_claiming_16mib_then_eof_is_error_without_presizing() {
        let mut wire = vec![0xFF, 0xFF, 0xFF, 0];
        wire.extend_from_slice(&[7; 10]);
        let mut r = PacketIo::new(Recording {
            inner: Cursor::new(wire),
            largest_buf: 0,
        });
        let e = r.read_packet().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof, "{e:?}");
        let largest = r.get_mut().largest_buf;
        assert!(
            largest <= 64 << 10,
            "read into a {largest}-byte buffer before the bytes arrived"
        );
    }

    #[test]
    fn packet_bad_sequence_is_invalid_data() {
        let mut r = PacketIo::new(Cursor::new(vec![1, 0, 0, 5, 42]));
        let e = r.read_packet().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }
}
