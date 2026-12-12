//! A finished compact execution log read back from disk: the file Bazel
//! writes for `--execution_log_compact_file`, one zstd stream of
//! length-delimited `ExecLogEntry` messages.
//!
//! Unlike [`super::feed`], which follows a log Bazel is still writing, this
//! reads one that is complete, so it ends at the end of the file. A log that
//! ends cleanly, at a message boundary and with its zstd frame closed, is
//! [`CompactLog::complete`]. One cut short (a build killed mid-write, a partial
//! download) or holding bytes that do not decode stops at the last whole
//! entry, with [`CompactLog::error`] saying why. zstd marks the end of a frame,
//! so a cut is caught wherever it lands, a block boundary included.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use axl_proto::tools::protos::ExecLogEntry;
use prost::Message;
use zstd::stream::raw::{Decoder, InBuffer, Operation, OutBuffer};

/// Leading bytes of every zstd frame, little-endian 0xFD2FB528.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Bytes of compressed input read at a time.
const READ_CHUNK: usize = 256 * 1024;

/// The decoded bytes kept ahead of the parser. Grows to hold one entry when
/// an entry is bigger.
const OUT_CHUNK: usize = 1024 * 1024;

/// The entries of a compact execution log, in the order Bazel wrote them.
pub struct CompactLog<R = File> {
    reader: R,
    decoder: Decoder<'static>,
    input: Vec<u8>,
    in_pos: usize,
    in_len: usize,
    input_ended: bool,
    out: Vec<u8>,
    out_pos: usize,
    /// Whether the last zstd call closed a frame: the stream may end here.
    frame_closed: bool,
    done: bool,
    error: Option<String>,
    entries: u64,
}

impl CompactLog {
    /// Open the compact log at `path`. A file that cannot be opened, is empty,
    /// or does not start with a zstd frame fails here, naming the problem, so
    /// a caller handed the wrong file hears about it before it iterates.
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let mut magic = [0u8; 4];
        let mut read = 0;
        while read < magic.len() {
            match file.read(&mut magic[read..])? {
                0 => break,
                n => read += n,
            }
        }
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the file is empty; a compact execution log is a zstd stream, and Bazel writes one even for a build that runs no actions",
            ));
        }
        if read < magic.len() || magic != ZSTD_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a compact execution log: it does not start with a zstd frame (write one with --execution_log_compact_file)",
            ));
        }
        let mut log = Self::new(file)?;
        log.input[..4].copy_from_slice(&magic);
        log.in_len = 4;
        Ok(log)
    }
}

impl<R: Read> CompactLog<R> {
    /// Read the compact log `reader` yields from its first byte.
    pub fn new(reader: R) -> io::Result<Self> {
        Ok(Self {
            reader,
            decoder: Decoder::new()?,
            input: vec![0; READ_CHUNK],
            in_pos: 0,
            in_len: 0,
            input_ended: false,
            out: Vec::with_capacity(OUT_CHUNK),
            out_pos: 0,
            frame_closed: false,
            done: false,
            error: None,
            entries: 0,
        })
    }

    /// Whether the log was read to its end without a problem: false until it
    /// has been, and for a log cut short or holding bytes that do not decode.
    pub fn complete(&self) -> bool {
        self.done && self.error.is_none()
    }

    /// Why reading stopped before the end of the log, if it did.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The entries read so far.
    pub fn entries(&self) -> u64 {
        self.entries
    }

    fn stop(&mut self, why: String) -> Option<ExecLogEntry> {
        self.done = true;
        self.error = Some(why);
        None
    }

    /// One whole entry from the decoded bytes, if they hold one: its length
    /// and where its body starts. `Err` for a length no entry could have.
    fn framed(&self) -> Result<Option<(usize, usize)>, String> {
        let buf = &self.out[self.out_pos..];
        let mut len: u64 = 0;
        for (i, byte) in buf.iter().take(10).enumerate() {
            len |= u64::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                let len = usize::try_from(len).unwrap_or(usize::MAX);
                if len > crate::delimited::MAX_FRAME {
                    return Err(format!(
                        "entry {} claims {len} bytes, more than any entry has: the log is damaged",
                        self.entries + 1
                    ));
                }
                let start = i + 1;
                return Ok((buf.len() - start >= len).then_some((len, start)));
            }
        }
        if buf.len() >= 10 {
            return Err(format!(
                "entry {} has a malformed length: the log is damaged",
                self.entries + 1
            ));
        }
        Ok(None)
    }

    /// Decode more bytes into `out`. False at the end of the input.
    fn fill(&mut self) -> Result<bool, String> {
        if self.out_pos > 0 {
            self.out.drain(..self.out_pos);
            self.out_pos = 0;
        }
        loop {
            if self.in_pos == self.in_len && !self.input_ended {
                self.in_pos = 0;
                self.in_len = 0;
                loop {
                    match self.reader.read(&mut self.input) {
                        Ok(0) => self.input_ended = true,
                        Ok(n) => self.in_len = n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(format!("reading the log failed: {e}")),
                    }
                    break;
                }
            }
            let exhausted = self.in_pos == self.in_len && self.input_ended;
            if exhausted && self.frame_closed {
                return Ok(false);
            }
            let before = self.out.len();
            self.out.reserve(OUT_CHUNK);
            let spare = self.out.capacity() - before;
            self.out.resize(before + spare, 0);
            let mut src = InBuffer::around(&self.input[self.in_pos..self.in_len]);
            let mut dst = OutBuffer::around(&mut self.out[before..]);
            let hint = self
                .decoder
                .run(&mut src, &mut dst)
                .map_err(|e| format!("the zstd stream does not decode: {e}"));
            let (consumed, produced) = (src.pos(), dst.pos());
            self.out.truncate(before + produced);
            let hint = hint?;
            self.in_pos += consumed;
            self.frame_closed = hint == 0;
            if produced > 0 {
                return Ok(true);
            }
            // With the input gone, a call that frees no buffered output
            // means there is none left.
            if exhausted {
                return Ok(false);
            }
        }
    }
}

impl<R: Read> Iterator for CompactLog<R> {
    type Item = ExecLogEntry;

    fn next(&mut self) -> Option<ExecLogEntry> {
        if self.done {
            return None;
        }
        loop {
            match self.framed() {
                Err(why) => return self.stop(why),
                Ok(Some((len, start))) => {
                    let body = self.out_pos + start;
                    let entry = ExecLogEntry::decode(&self.out[body..body + len]);
                    self.out_pos = body + len;
                    return match entry {
                        Ok(entry) => {
                            self.entries += 1;
                            Some(entry)
                        }
                        Err(e) => {
                            let n = self.entries + 1;
                            self.stop(format!("entry {n} does not decode: {e}"))
                        }
                    };
                }
                Ok(None) => {}
            }
            match self.fill() {
                Err(why) => return self.stop(why),
                Ok(true) => {}
                Ok(false) => {
                    let n = self.entries;
                    return if self.out_pos < self.out.len() {
                        self.stop(format!(
                            "the log ends partway through entry {}: it was cut short",
                            n + 1
                        ))
                    } else if !self.frame_closed {
                        self.stop(format!(
                            "the log ends after entry {n} without closing its zstd frame: it was cut short"
                        ))
                    } else {
                        self.done = true;
                        None
                    };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axl_proto::tools::protos::exec_log_entry;
    use std::io::Cursor;

    fn file_entry(id: u32, path: &str) -> ExecLogEntry {
        ExecLogEntry {
            id,
            r#type: Some(exec_log_entry::Type::File(exec_log_entry::File {
                path: path.to_string(),
                digest: None,
            })),
        }
    }

    /// A compact log of `n` file entries, as Bazel writes one.
    fn log_bytes(n: u32) -> Vec<u8> {
        let mut raw = Vec::new();
        for id in 1..=n {
            file_entry(id, &format!("pkg/file_{id}.txt"))
                .encode_length_delimited(&mut raw)
                .unwrap();
        }
        zstd::encode_all(&raw[..], 3).unwrap()
    }

    fn read_all(bytes: Vec<u8>) -> (Vec<ExecLogEntry>, CompactLog<Cursor<Vec<u8>>>) {
        let mut log = CompactLog::new(Cursor::new(bytes)).unwrap();
        let entries: Vec<_> = log.by_ref().collect();
        (entries, log)
    }

    #[test]
    fn a_whole_log_yields_every_entry_and_is_complete() {
        let (entries, log) = read_all(log_bytes(5000));
        assert_eq!(entries.len(), 5000);
        assert_eq!(entries[4999].id, 5000);
        assert!(log.complete(), "{:?}", log.error());
        assert_eq!(log.entries(), 5000);
    }

    #[test]
    fn a_log_with_no_entries_is_complete() {
        let (entries, log) = read_all(zstd::encode_all(&[][..], 3).unwrap());
        assert!(entries.is_empty());
        assert!(log.complete());
    }

    #[test]
    fn a_cut_anywhere_is_reported_rather_than_read_as_a_shorter_log() {
        let bytes = log_bytes(3000);
        for percent in [1, 10, 25, 40, 50, 75, 90, 99] {
            let cut = bytes.len() * percent / 100;
            let (entries, log) = read_all(bytes[..cut].to_vec());
            assert!(!log.complete(), "a cut at {percent}% read as complete");
            assert!(
                log.error().unwrap().contains("cut short"),
                "{percent}%: {:?}",
                log.error()
            );
            assert!(entries.len() < 3000);
        }
    }

    #[test]
    fn a_cut_one_byte_before_the_end_is_reported() {
        let bytes = log_bytes(100);
        let (_, log) = read_all(bytes[..bytes.len() - 1].to_vec());
        assert!(!log.complete());
    }

    #[test]
    fn a_damaged_frame_stops_with_an_error() {
        let mut bytes = log_bytes(2000);
        let mid = bytes.len() / 2;
        for b in &mut bytes[mid..mid + 64] {
            *b = !*b;
        }
        let (_, log) = read_all(bytes);
        assert!(!log.complete());
        assert!(log.error().is_some());
    }

    #[test]
    fn an_entry_that_does_not_decode_names_its_position() {
        let mut raw = Vec::new();
        file_entry(1, "a")
            .encode_length_delimited(&mut raw)
            .unwrap();
        // A length-delimited frame whose body is an invalid protobuf.
        raw.extend_from_slice(&[3, 0xff, 0xff, 0xff]);
        let (entries, log) = read_all(zstd::encode_all(&raw[..], 3).unwrap());
        assert_eq!(entries.len(), 1);
        assert!(log.error().unwrap().starts_with("entry 2 does not decode"));
    }

    #[test]
    fn open_refuses_a_file_that_is_not_a_zstd_stream() {
        let dir = std::env::temp_dir().join(format!("compact-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain.log");
        std::fs::write(&plain, b"not zstd at all").unwrap();
        let err = CompactLog::open(&plain).err().unwrap();
        assert!(err.to_string().contains("does not start with a zstd frame"));
        let empty = dir.join("empty.log");
        std::fs::write(&empty, b"").unwrap();
        assert!(
            CompactLog::open(&empty)
                .err()
                .unwrap()
                .to_string()
                .contains("empty")
        );
        assert_eq!(
            CompactLog::open(&dir.join("missing")).err().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        let good = dir.join("good.log");
        std::fs::write(&good, log_bytes(10)).unwrap();
        let mut log = CompactLog::open(&good).unwrap();
        assert_eq!(log.by_ref().count(), 10);
        assert!(log.complete());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_entry_bigger_than_the_buffer_is_read_whole() {
        let mut raw = Vec::new();
        let big = "x".repeat(3 * OUT_CHUNK);
        file_entry(1, &big)
            .encode_length_delimited(&mut raw)
            .unwrap();
        file_entry(2, "b")
            .encode_length_delimited(&mut raw)
            .unwrap();
        let (entries, log) = read_all(zstd::encode_all(&raw[..], 3).unwrap());
        assert_eq!(entries.len(), 2);
        assert!(log.complete());
    }
}
